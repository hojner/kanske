//! Control socket for `kanskectl status` / `kanskectl switch <profile>`.
//!
//! One request/response per connection: accept, read a single line, handle it, write a
//! single line back, and let the stream close. See `kanske_lib::ipc` for the wire format.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{Interest, LoopHandle, Mode, PostAction};
use tracing::warn;

use kanske_lib::{
    AppResult,
    applier::apply_named_profile,
    error::KanskeError,
    ipc::{Request, Response},
    paths::socket_path,
};

use crate::state::KanskeState;

/// Timeout for reading a request from / writing a response to a connected client, so a
/// stalled or misbehaving client can't block the event loop indefinitely.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a `switch` client waits for the compositor's answer before getting an error.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// A connected `kanskectl` that is owed exactly one response.
pub struct Client(UnixStream);

impl Client {
    pub fn reply(mut self, response: &Response) {
        if let Err(e) = writeln!(self.0, "{}", response.to_line()) {
            warn!("Failed to write IPC response: {}", e);
        }
    }
}

/// Removes the control socket file on drop, mirroring the PID-file cleanup pattern in
/// `main.rs`.
pub struct SocketFailGuard(PathBuf);

impl Drop for SocketFailGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Binds the control socket in non-blocking mode, removing any stale socket file left
/// behind by an unclean previous shutdown.
pub fn create_socket() -> AppResult<(UnixListener, SocketFailGuard)> {
    let path = socket_path()?;
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    Ok((listener, SocketFailGuard(path)))
}

/// Registers the control socket with the event loop. On readiness, accepts every pending
/// connection and reads its request before yielding. `switch` requests are answered later,
/// when the compositor's result arrives.
pub fn register<'l>(
    loop_handle: &LoopHandle<'l, KanskeState>,
    listener: UnixListener,
) -> AppResult<()> {
    let handle = loop_handle.clone();
    loop_handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_readiness, listener, state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _addr)) => handle_connection(stream, state, &handle),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            warn!("Failed to accept IPC connection: {}", e);
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| KanskeError::CalloopError(e.to_string()))?;
    Ok(())
}

fn handle_connection(
    stream: UnixStream,
    state: &mut KanskeState,
    loop_handle: &LoopHandle<'_, KanskeState>,
) {
    if let Err(e) = stream.set_read_timeout(Some(REQUEST_TIMEOUT)) {
        warn!("Failed to set IPC read timeout: {}", e);
    }
    if let Err(e) = stream.set_write_timeout(Some(REQUEST_TIMEOUT)) {
        warn!("Failed to set IPC write timeout: {}", e);
    }

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        match reader.read_line(&mut line) {
            Ok(0) => return, // client disconnected without sending anything
            Ok(_) => {}
            Err(e) => {
                warn!("Failed to read IPC request: {}", e);
                return;
            }
        }
    }

    let client = Client(stream);
    match Request::from_line(&line) {
        Ok(Request::Status) => client.reply(&handle_status(state)),
        Ok(Request::Switch(name)) => handle_switch(state, &name, client, loop_handle),
        Err(e) => client.reply(&Response::Err(e.to_string())),
    }
}

fn handle_status(state: &KanskeState) -> Response {
    let profile = state.current_profile.as_deref().unwrap_or("none");
    Response::Ok(format!(
        "profile={} heads={}",
        profile,
        state.wayland.heads.len()
    ))
}

/// Sends the named profile to the compositor. `client` is answered when the result arrives,
/// or after `SWITCH_TIMEOUT`.
fn handle_switch(
    state: &mut KanskeState,
    name: &str,
    client: Client,
    loop_handle: &LoopHandle<'_, KanskeState>,
) {
    // A second configuration built from the same serial would be cancelled anyway.
    if state.apply.as_ref().is_some_and(|apply| apply.in_flight()) {
        client.reply(&Response::Err(
            "Another profile is being applied, try again".to_string(),
        ));
        return;
    }

    let (profile, configuration) =
        match apply_named_profile(&mut state.wayland, &state.queue_handle, &state.config, name) {
            Ok((Some(profile), Some(configuration))) => (profile, configuration),
            Ok(_) => {
                client.reply(&Response::Err(format!(
                    "Profile '{}' was not applied",
                    name
                )));
                return;
            }
            Err(e) => {
                client.reply(&Response::Err(e.to_string()));
                return;
            }
        };
    if let Err(e) = state.connection.flush() {
        warn!("Failed to flush switch request: {}", e);
    }
    state.track_apply(configuration.clone(), profile, Some(client));

    let timeout = loop_handle.insert_source(
        Timer::from_duration(SWITCH_TIMEOUT),
        move |_deadline, _, state| {
            // Does nothing if the client has already been answered.
            if let Some(apply) = state
                .apply
                .as_mut()
                .filter(|apply| apply.configuration == configuration)
            {
                apply.reply(Response::Err(
                    "The compositor has not answered the switch request".to_string(),
                ));
            }
            TimeoutAction::Drop
        },
    );
    if let Err(e) = timeout {
        warn!("Failed to set a timeout for the switch request: {}", e);
    }
}
