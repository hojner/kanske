//! Tracks a profile from the moment it is sent to the compositor until its result arrives.
//!
//! Applying is asynchronous: nothing has happened to the outputs until the compositor answers
//! `Succeeded`, so the current profile, exec commands and the reply to `kanskectl` all wait
//! for that answer.

use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_configuration_v1::ZwlrOutputConfigurationV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_head_v1::ZwlrOutputHeadV1;

use kanske_lib::{
    AppResult,
    applier::{AppliedProfile, find_and_apply_profile},
    error::KanskeError,
    ipc::Response,
};

use crate::exec::run_exec_commands;
use crate::ipc_server::Client;
use crate::state::KanskeState;

/// How long after a result a serial change is still attributed to that apply. The compositor
/// may send the new serial before or after the result, or not at all if nothing changed.
const SETTLE_TIME: Duration = Duration::from_secs(2);

/// The latest profile sent to the compositor.
pub struct Apply {
    pub configuration: ZwlrOutputConfigurationV1,
    /// The serial the configuration was created from.
    serial: Option<u32>,
    /// The heads connected when the profile was sent. A replugged monitor gets a new head
    /// object, so any hotplug makes this differ from the live heads.
    heads: Vec<ZwlrOutputHeadV1>,
    profile: AppliedProfile,
    /// The `kanskectl switch` client waiting for the result. `None` for automatic applies,
    /// and once the client has been answered.
    client: Option<Client>,
    manual: bool,
    /// When the result arrived. `None` while the compositor hasn't answered.
    finished_at: Option<Instant>,
}

impl Apply {
    pub fn in_flight(&self) -> bool {
        self.finished_at.is_none()
    }

    fn settling(&self) -> bool {
        self.finished_at.is_none_or(|t| t.elapsed() < SETTLE_TIME)
    }

    pub fn reply(&mut self, response: Response) {
        if let Some(client) = self.client.take() {
            client.reply(&response);
        }
    }

    fn name(&self) -> &str {
        self.profile.name.as_deref().unwrap_or("<unnamed>")
    }
}

/// The compositor's final answer to a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed,
    /// The outputs changed before the configuration could be applied.
    Cancelled,
}

/// Why the compositor's configuration serial differs from the last one handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SerialChange {
    /// Caused by our own latest apply. Re-matching here would revert a manual switch to
    /// whatever profile matches the (unchanged) physical heads.
    OwnApply,
    Reload,
    Hotplug,
}

impl SerialChange {
    /// `applied_heads` are the heads recorded by our latest apply, if it may still be causing
    /// serial changes.
    fn classify<H: PartialEq>(
        reload_pending: bool,
        applied_heads: Option<&[H]>,
        current_heads: &[H],
    ) -> Self {
        if reload_pending {
            Self::Reload
        } else if applied_heads == Some(current_heads) {
            Self::OwnApply
        } else {
            Self::Hotplug
        }
    }
}

impl KanskeState {
    fn current_heads(&self) -> Vec<ZwlrOutputHeadV1> {
        self.wayland.heads.iter().map(|h| h.head.clone()).collect()
    }

    /// Starts waiting for the result of a configuration that was just sent.
    pub fn track_apply(
        &mut self,
        configuration: ZwlrOutputConfigurationV1,
        profile: AppliedProfile,
        client: Option<Client>,
    ) {
        self.abandon_apply();
        self.apply = Some(Apply {
            configuration,
            serial: self.wayland.serial,
            heads: self.current_heads(),
            profile,
            manual: client.is_some(),
            client,
            finished_at: None,
        });
    }

    /// Stops tracking the latest apply. Its result, if still to come, is ignored.
    fn abandon_apply(&mut self) {
        if let Some(mut apply) = self.apply.take() {
            if apply.in_flight() {
                debug!(profile = %apply.name(), "Abandoning apply before its result arrived");
            }
            apply.reply(Response::Err(format!(
                "Switch to profile '{}' was interrupted by an output or config change",
                apply.name()
            )));
        }
    }

    /// Acts on the compositor's answer to `configuration`.
    pub fn finish_apply(&mut self, configuration: &ZwlrOutputConfigurationV1, outcome: Outcome) {
        let Some(apply) = self
            .apply
            .as_mut()
            .filter(|apply| &apply.configuration == configuration)
        else {
            debug!(?outcome, "Ignoring result of a superseded configuration");
            return;
        };
        apply.finished_at = Some(Instant::now());
        let name = apply.name().to_string();

        match outcome {
            Outcome::Succeeded => {
                info!(profile = %name, "Profile applied");
                self.current_profile = apply.profile.name.clone();
                run_exec_commands(&apply.profile.execs);
                apply.reply(Response::Ok(format!("Switched to profile '{}'", name)));
            }
            Outcome::Failed => {
                warn!(profile = %name, "Compositor rejected the profile");
                apply.reply(Response::Err(format!(
                    "Compositor rejected profile '{}'",
                    name
                )));
            }
            Outcome::Cancelled => {
                apply.reply(Response::Err(format!(
                    "Outputs changed while switching to profile '{}', try again",
                    name
                )));
                // If the serial that outdated the configuration has already been handled,
                // forget it so that `apply_if_changed` retries. Otherwise it is still to
                // come and triggers the retry itself, now that the apply is dropped.
                if !apply.manual && apply.serial != self.wayland.serial {
                    self.last_serial = None;
                }
                info!(profile = %name, "Outputs changed while applying the profile");
                self.apply = None;
            }
        }
    }

    /// Sends the profile matching the connected heads, if any, to the compositor.
    pub fn apply_matching_profile(&mut self) -> AppResult<()> {
        self.abandon_apply();
        let result = find_and_apply_profile(&mut self.wayland, &self.queue_handle, &self.config);
        if let Err(e @ (KanskeError::ManagerNotAvailable | KanskeError::NoSerial)) = result {
            return Err(e);
        }
        self.last_serial = self.wayland.serial;
        match result {
            Ok((Some(profile), Some(configuration))) => {
                self.track_apply(configuration, profile, None);
            }
            Ok(_) => {
                info!("No profile matches the connected outputs");
                self.current_profile = None;
            }
            Err(e) => warn!("Profile apply failed: {}", e),
        }
        Ok(())
    }

    /// Re-matches a profile if the compositor's serial changed for a reason other than our
    /// own latest apply.
    pub fn apply_if_changed(&mut self) -> AppResult<()> {
        if self.wayland.serial == self.last_serial || self.wayland.serial.is_none() {
            return Ok(());
        }
        let reload_pending = std::mem::take(&mut self.reload_pending);
        let change = SerialChange::classify(
            reload_pending,
            self.apply
                .as_ref()
                .filter(|apply| apply.settling())
                .map(|apply| apply.heads.as_slice()),
            &self.current_heads(),
        );
        debug!(?change, previous_serial = ?self.last_serial, new_serial = ?self.wayland.serial, heads = self.wayland.heads.len());
        match change {
            SerialChange::OwnApply => {
                self.last_serial = self.wayland.serial;
                return Ok(());
            }
            SerialChange::Reload => info!("Config reloaded"),
            SerialChange::Hotplug => info!("Display change detected"),
        }
        self.apply_matching_profile()
    }
}

#[cfg(test)]
mod tests {
    use super::SerialChange;

    #[test]
    fn same_heads_after_apply_is_our_own_change() {
        assert_eq!(
            SerialChange::classify(false, Some(&[1, 2]), &[1, 2]),
            SerialChange::OwnApply
        );
    }

    #[test]
    fn hotplug_is_not_swallowed_by_a_recent_apply() {
        // Plugged in, unplugged, and replugged (same count, new head object).
        for current in [&[1, 2, 3][..], &[1], &[1, 3]] {
            assert_eq!(
                SerialChange::classify(false, Some(&[1, 2]), current),
                SerialChange::Hotplug
            );
        }
    }

    #[test]
    fn change_without_a_recent_apply_is_a_hotplug() {
        assert_eq!(
            SerialChange::classify(false, None, &[1, 2]),
            SerialChange::Hotplug
        );
    }

    #[test]
    fn reload_takes_precedence_over_a_recent_apply() {
        assert_eq!(
            SerialChange::classify(true, Some(&[1, 2]), &[1, 2]),
            SerialChange::Reload
        );
    }
}
