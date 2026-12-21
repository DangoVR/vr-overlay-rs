//! SteamVR digital input and application auto-launch for Windows and Linux.
//!
//! Connect one [`ActionSession`] on the input thread. Call [`ActionSession::service_requests`]
//! regularly to handle auto-launch changes from other threads, then [`ActionSession::poll_actions`]
//! to dispatch presses. Drop the session on quit to release the process OpenVR client.
#![cfg(any(target_os = "linux", windows))]

mod runtime;
#[cfg(test)]
mod tests;

use std::path::Path;

pub use runtime::{ActionSession, configure_application_autolaunch};

const MAX_EVENTS_PER_STEP: usize = 64;

/// Files and paths for one action set. `A` is the caller's action identifier.
#[derive(Debug)]
pub struct ActionManifest<'a, A, const N: usize> {
    /// Absolute path to the temporary application `.vrmanifest`.
    pub application_manifest: &'a Path,
    /// Application key declared in `application_manifest`.
    pub app_key: &'a str,
    /// Absolute path to the SteamVR Input JSON manifest.
    pub action_manifest: &'a Path,
    /// Action set path, for example `/actions/main`.
    pub action_set: &'a str,
    /// Identifiers paired with digital input paths, in dispatch order.
    pub actions: [(A, &'a str); N],
}

/// Digital action sample returned by OpenVR's `GetDigitalActionData`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DigitalActionState {
    active: bool,
    changed: bool,
    state: bool,
}

impl DigitalActionState {
    /// True only on an active rising edge (`bActive && bChanged && bState`).
    #[must_use]
    const fn is_rising_edge(self) -> bool {
        self.active && self.changed && self.state
    }
}

/// OpenVR events that affect the input session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VrEvent {
    Quit,
    Other,
}

trait OpenVrBackend {
    type Action: Copy;

    fn actions(&self) -> &[Self::Action];
    fn poll_event(&mut self) -> Option<VrEvent>;
    fn update_action_state(&mut self) -> Result<(), String>;
    fn digital_action_state(&mut self, index: usize) -> Result<DigitalActionState, String>;
}

/// Outcome of a single polling tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// The session can poll again.
    Continue,
    /// SteamVR requested shutdown and the client acknowledged it.
    Quit,
}

fn poll_actions<B: OpenVrBackend>(
    backend: &mut B,
    mut dispatch: impl FnMut(B::Action),
) -> Result<StepOutcome, String> {
    for _ in 0..MAX_EVENTS_PER_STEP {
        match backend.poll_event() {
            Some(VrEvent::Quit) => return Ok(StepOutcome::Quit),
            Some(VrEvent::Other) => {}
            None => break,
        }
    }

    backend.update_action_state()?;
    for index in 0..backend.actions().len() {
        if backend.digital_action_state(index)?.is_rising_edge() {
            dispatch(backend.actions()[index]);
        }
    }
    Ok(StepOutcome::Continue)
}
