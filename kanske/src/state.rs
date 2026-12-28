use kanske_lib::WaylandState;
use kanske_lib::parser::ast::Config;
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_configuration_v1::ZwlrOutputConfigurationV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_head_v1::ZwlrOutputHeadV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_manager_v1::ZwlrOutputManagerV1;
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1, zwlr_output_configuration_v1, zwlr_output_head_v1,
    zwlr_output_manager_v1, zwlr_output_mode_v1,
};

/// A profile switch requested via `kanskectl switch`, kept until a serial change consumes it
/// or the compositor rejects it.
pub struct PendingSwitch {
    /// Identifies which configuration result belongs to this switch.
    pub configuration: ZwlrOutputConfigurationV1,
    /// The heads that were connected when the switch was requested. A replugged monitor gets
    /// a new head object, so any hotplug makes this differ from the live heads.
    pub heads: Vec<ZwlrOutputHeadV1>,
}

/// Why the compositor's configuration serial differs from the last one handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialChange {
    /// The acknowledgement of a manual switch. Re-matching here would revert the switch to
    /// whatever profile matches the (unchanged) physical heads.
    ManualSwitch,
    Reload,
    Hotplug,
}

impl SerialChange {
    /// `switch_heads` are the heads recorded by a pending manual switch, if there is one.
    pub fn classify<H: PartialEq>(
        reload_pending: bool,
        switch_heads: Option<&[H]>,
        current_heads: &[H],
    ) -> Self {
        if reload_pending {
            Self::Reload
        } else if switch_heads == Some(current_heads) {
            Self::ManualSwitch
        } else {
            Self::Hotplug
        }
    }
}

pub struct KanskeState {
    pub wayland: WaylandState,
    pub config: Config,
    pub queue_handle: QueueHandle<KanskeState>,
    pub connection: Connection,
    pub last_serial: Option<u32>,
    pub reload_pending: bool,
    pub current_profile: Option<String>,
    /// The latest manual switch, if no serial change has been handled since.
    pub pending_switch: Option<PendingSwitch>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for KanskeState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: <wl_registry::WlRegistry as wayland_client::Proxy>::Event,
        _: &(),
        _: &wayland_client::Connection,
        qh: &QueueHandle<Self>,
    ) {
        state.wayland.handle_registry_event(registry, event, qh);
    }
}

impl Dispatch<zwlr_output_manager_v1::ZwlrOutputManagerV1, ()> for KanskeState {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &wayland_client::Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.wayland.handle_manager_event(event);
    }

    wayland_client::event_created_child!(KanskeState, zwlr_output_manager_v1::ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (zwlr_output_head_v1::ZwlrOutputHeadV1, ())
    ]);
}

impl Dispatch<zwlr_output_head_v1::ZwlrOutputHeadV1, ()> for KanskeState {
    fn event(
        state: &mut Self,
        head: &zwlr_output_head_v1::ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.wayland.handle_head_event(head, event);
    }

    wayland_client::event_created_child!(KanskeState, zwlr_output_head_v1::ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (zwlr_output_mode_v1::ZwlrOutputModeV1, ())
    ]);
}

impl Dispatch<zwlr_output_mode_v1::ZwlrOutputModeV1, ()> for KanskeState {
    fn event(
        state: &mut Self,
        mode_obj: &zwlr_output_mode_v1::ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.wayland.handle_mode_event(mode_obj, event);
    }
}

impl Dispatch<zwlr_output_configuration_v1::ZwlrOutputConfigurationV1, ()> for KanskeState {
    fn event(
        state: &mut Self,
        configuration: &zwlr_output_configuration_v1::ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // On success the switch stays pending: its serial change may not have arrived yet.
        let rejected = matches!(
            event,
            zwlr_output_configuration_v1::Event::Failed
                | zwlr_output_configuration_v1::Event::Cancelled
        );
        state.wayland.handle_configuration_event(event);

        if rejected
            && state
                .pending_switch
                .as_ref()
                .is_some_and(|pending| &pending.configuration == configuration)
        {
            state.pending_switch = None;
        }

        // Every event on this object is a final result, so it is no longer needed.
        configuration.destroy();
    }
}

impl Dispatch<zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1, ()>
    for KanskeState
{
    fn event(
        _: &mut Self,
        _: &zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
        _: zwlr_output_configuration_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for KanskeState {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: <wl_callback::WlCallback as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::SerialChange;

    #[test]
    fn same_heads_after_switch_is_the_acknowledgement() {
        assert_eq!(
            SerialChange::classify(false, Some(&[1, 2]), &[1, 2]),
            SerialChange::ManualSwitch
        );
    }

    #[test]
    fn hotplug_is_not_swallowed_by_a_pending_switch() {
        // Plugged in, unplugged, and replugged (same count, new head object).
        for current in [&[1, 2, 3][..], &[1], &[1, 3]] {
            assert_eq!(
                SerialChange::classify(false, Some(&[1, 2]), current),
                SerialChange::Hotplug
            );
        }
    }

    #[test]
    fn change_without_a_pending_switch_is_a_hotplug() {
        assert_eq!(
            SerialChange::classify(false, None, &[1, 2]),
            SerialChange::Hotplug
        );
    }

    #[test]
    fn reload_takes_precedence_over_a_pending_switch() {
        assert_eq!(
            SerialChange::classify(true, Some(&[1, 2]), &[1, 2]),
            SerialChange::Reload
        );
    }
}
