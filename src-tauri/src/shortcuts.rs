//! The single owner of Spark's shortcut dispatch semantics.
//!
//! One reducer and one recording-owner flag serve every shortcut path
//! (native Hyprland bind, XDG portal, and the in-app mic button), so a hold
//! that is stopped by another action can never leave a stale owner behind.
//!
//! Each action has a fixed behaviour:
//!
//! | action | press | release |
//! |---|---|---|
//! | `quick-capture` | open Quick Capture | — |
//! | `dictation-hold` | start recording | stop + transcribe |
//! | `dictation-toggle` | start, or stop if recording | — |

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use crate::commands::AppState;

/// The shortcut actions Spark understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShortcutAction {
    QuickCapture,
    DictationHold,
    DictationToggle,
}

impl ShortcutAction {
    /// Every action Spark understands, in Settings order.
    pub const ALL: &'static [Self] = &[
        Self::QuickCapture,
        Self::DictationHold,
        Self::DictationToggle,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::QuickCapture => "quick-capture",
            Self::DictationHold => "dictation-hold",
            Self::DictationToggle => "dictation-toggle",
        }
    }

    pub fn parse(id: &str) -> Result<Self, String> {
        Self::ALL
            .iter()
            .copied()
            .find(|a| a.id() == id)
            .ok_or_else(|| format!("unknown shortcut action: {id}"))
    }

    /// User-readable description, shown by the desktop portal.
    pub fn description(self) -> &'static str {
        match self {
            Self::QuickCapture => "Open Spark quick capture",
            Self::DictationHold => "Spark dictation — hold to talk, release to transcribe",
            Self::DictationToggle => "Spark dictation — press to start, press again to stop",
        }
    }

    /// Fixed behaviour per action. There is no global hold/toggle setting:
    /// the action the operator bound *is* the behaviour.
    fn mode(self) -> Mode {
        match self {
            Self::DictationHold => Mode::Hold,
            Self::DictationToggle => Mode::Toggle,
            Self::QuickCapture => Mode::None,
        }
    }
}

/// Which half of a chord fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Press,
    Release,
    /// A toggle action fires once per press; the release is ignored.
    Toggle,
}

/// The behavioural mode of a dictation action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Hold,
    Toggle,
}

/// What a shortcut edge should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// Do nothing.
    None,
    /// Open Quick Capture.
    OpenCapture,
    /// Begin recording.
    StartRecording,
    /// Stop recording and transcribe.
    StopRecording,
}

/// The reducer: turns shortcut edges into intents and tracks who owns the
/// current recording.
#[derive(Default)]
pub struct ShortcutState {
    /// Which actions currently have their chord held down. This is per action
    /// on purpose: the operator can hold the hold-to-talk chord while also
    /// pressing the toggle chord, and each must stay independently responsive.
    pressed: BTreeSet<ShortcutAction>,
    /// True when the current recording was started by a hold shortcut and is
    /// therefore the hold shortcut's to stop.
    hold_owns_recording: bool,
    /// A hold release that arrived with no press before it. Hyprland starts a
    /// separate process for each edge, so on a very quick tap the release can
    /// reach Spark first; the press that follows belongs to that tap.
    early_release: BTreeMap<ShortcutAction, Instant>,
}

/// How long an early release cancels the press that follows it.
const EARLY_RELEASE_WINDOW: Duration = Duration::from_millis(750);

impl ShortcutState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one shortcut edge into an intent.
    ///
    /// `recording` is the live truth from the app state; this reducer only
    /// decides who is allowed to stop it.
    pub fn fold(&mut self, action: ShortcutAction, edge: Edge, recording: bool) -> Intent {
        match action.mode() {
            Mode::None => match edge {
                Edge::Press | Edge::Toggle => Intent::OpenCapture,
                Edge::Release => Intent::None,
            },
            Mode::Hold => match edge {
                Edge::Press => {
                    if let Some(at) = self.early_release.remove(&action) {
                        if at.elapsed() < EARLY_RELEASE_WINDOW {
                            // The key is already up again: a tap, not a hold.
                            return Intent::None;
                        }
                    }
                    if !self.pressed.insert(action) {
                        // The chord is already down (auto-repeat); ignore it.
                        return Intent::None;
                    }
                    if recording {
                        // Someone else is already recording; do not steal it.
                        Intent::None
                    } else {
                        Intent::StartRecording
                    }
                }
                Edge::Release => {
                    if !self.pressed.remove(&action) {
                        self.early_release.insert(action, Instant::now());
                        return Intent::None;
                    }
                    if self.hold_owns_recording {
                        self.hold_owns_recording = false;
                        Intent::StopRecording
                    } else {
                        Intent::None
                    }
                }
                // A toggle edge on a hold action is not a valid hold edge.
                Edge::Toggle => Intent::None,
            },
            Mode::Toggle => match edge {
                Edge::Press | Edge::Toggle => {
                    // A toggle chord is a discrete event: every press toggles.
                    // Hyprland's `o.bind` fires on press only, and the key may
                    // still be held when the operator presses it again, so the
                    // pressed-set must not suppress a second toggle.
                    self.pressed.remove(&action);
                    if recording {
                        // A toggle stops whatever is recording, whoever started it.
                        self.hold_owns_recording = false;
                        Intent::StopRecording
                    } else {
                        Intent::StartRecording
                    }
                }
                Edge::Release => {
                    self.pressed.remove(&action);
                    Intent::None
                }
            },
        }
    }

    /// Record whether a hold shortcut successfully started the recording.
    pub fn set_recording_started(&mut self, action: ShortcutAction, success: bool) {
        self.hold_owns_recording = success && action == ShortcutAction::DictationHold;
    }

    /// True while a hold shortcut owns the recording.
    pub fn hold_owns_recording(&self) -> bool {
        self.hold_owns_recording
    }

    /// Forget a completed hold so a later release cannot stop a new recording.
    pub fn clear_hold_ownership(&mut self) {
        self.hold_owns_recording = false;
    }
}

/// Serialises shortcut edges from deciding what to do until a start has
/// finished. Each Hyprland edge arrives on its own socket connection and
/// thread; without this, a release (or a second toggle press) handled while
/// the start is still opening the microphone sees "not recording" and is
/// dropped, which leaves the microphone recording.
static EDGE_GATE: Mutex<()> = Mutex::new(());

/// Shared reducer state for the whole app.
#[derive(Clone, Default)]
pub struct ShortcutManager(Arc<Mutex<ShortcutState>>);

impl ShortcutManager {
    /// Read-only view of the shortcut state.
    pub fn state(&self) -> ShortcutStateSnapshot {
        let state = self.0.lock().map(|s| s.hold_owns_recording);
        ShortcutStateSnapshot {
            hold_owns_recording: state.unwrap_or(false),
        }
    }
}

/// Read-only view of the shortcut state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ShortcutStateSnapshot {
    pub hold_owns_recording: bool,
}

/// The window that should receive dictation events.
fn focused_window_label(app: &AppHandle) -> String {
    for label in ["capture", "main"] {
        if let Some(window) = app.get_webview_window(label) {
            if window.is_focused().unwrap_or(false) {
                return label.to_string();
            }
        }
    }
    // When Spark is in the background, dictate into the main editor's current idea.
    "main".to_string()
}

/// Apply a shortcut edge.
///
/// This is the only place where a shortcut turns into an action, so the
/// hold/toggle rules cannot drift between the native and portal paths.
pub async fn apply(
    app: &AppHandle,
    manager: &ShortcutManager,
    action: ShortcutAction,
    edge: Edge,
) -> Result<String, String> {
    let Some(state) = app.try_state::<AppState>() else {
        return Err("Spark is not ready".into());
    };
    // Decide, and for a start actually start, under one gate so the next edge
    // sees the result. No await happens while the gate is held.
    let (intent, started) = {
        let _gate = EDGE_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let recording = state.recording.lock().map(|g| g.is_some()).unwrap_or(false);
        let intent = {
            let mut reducer = manager.0.lock().map_err(|_| "shortcut state unavailable")?;
            reducer.fold(action, edge, recording)
        };
        let started = if intent == Intent::StartRecording {
            let result = crate::commands::start_dictation_inner(&state).map(|_| ());
            if let Ok(mut reducer) = manager.0.lock() {
                reducer.set_recording_started(action, result.is_ok());
            }
            Some(result)
        } else {
            None
        };
        (intent, started)
    };

    match intent {
        Intent::None => Ok("ignored".into()),
        Intent::OpenCapture => {
            if let Some(window) = app.get_webview_window("capture") {
                let _ = window.show();
                let _ = window.center();
                let _ = window.set_focus();
            }
            let _ = app.emit_to("capture", "spark://global-capture-opened", ());
            Ok("quick capture opened".into())
        }
        Intent::StartRecording => {
            let target = focused_window_label(app);
            match started.unwrap_or_else(|| Err("dictation did not start".into())) {
                Ok(()) => {
                    let _ = app.emit_to(target.as_str(), "spark://dictation-hotkey-started", ());
                    Ok("recording started".into())
                }
                Err(error) => {
                    let _ = app.emit_to(
                        target.as_str(),
                        "spark://dictation-hotkey-error",
                        error.clone(),
                    );
                    Err(error)
                }
            }
        }
        Intent::StopRecording => {
            let target = focused_window_label(app);
            let still_recording = state.recording.lock().map(|g| g.is_some()).unwrap_or(false);
            if !still_recording {
                return Ok("not recording".into());
            }
            let _ = app.emit_to(target.as_str(), "spark://dictation-hotkey-transcribing", ());
            match crate::commands::stop_dictation_inner(&state).await {
                Ok(payload) => {
                    if let Ok(mut reducer) = manager.0.lock() {
                        reducer.clear_hold_ownership();
                    }
                    let _ =
                        app.emit_to(target.as_str(), "spark://dictation-hotkey-stopped", payload);
                    Ok("transcribing".into())
                }
                Err(error) if error == "not recording" => {
                    if let Ok(mut reducer) = manager.0.lock() {
                        reducer.clear_hold_ownership();
                    }
                    Ok("not recording".into())
                }
                Err(error) => {
                    let _ = app.emit_to(
                        target.as_str(),
                        "spark://dictation-hotkey-error",
                        error.clone(),
                    );
                    Err(error)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_starts_on_press_and_stops_on_release() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
        s.set_recording_started(ShortcutAction::DictationHold, true);
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, true),
            Intent::StopRecording
        );
        assert!(!s.hold_owns_recording());
    }

    #[test]
    fn toggle_starts_then_stops_on_second_press() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Press, false),
            Intent::StartRecording
        );
        s.set_recording_started(ShortcutAction::DictationToggle, true);
        // The toggle must see its own press as consumed; the release is ignored.
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Release, true),
            Intent::None
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Press, true),
            Intent::StopRecording
        );
    }

    #[test]
    fn a_toggle_press_toggles_even_without_a_release() {
        // Hyprland's `o.bind` fires on press only. The operator may press the
        // same key again while it is still physically held, so a second press
        // must still toggle rather than be swallowed as a repeat.
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Toggle, false),
            Intent::StartRecording
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Toggle, true),
            Intent::StopRecording
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Toggle, false),
            Intent::StartRecording
        );
    }

    #[test]
    fn toggle_stops_a_recording_started_elsewhere() {
        let mut s = ShortcutState::new();
        // A manual mic recording is already in progress.
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Press, true),
            Intent::StopRecording
        );
    }

    #[test]
    fn hold_does_not_steal_an_existing_recording() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, true),
            Intent::None
        );
        // And its release must not stop the other owner's recording.
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, true),
            Intent::None
        );
    }

    #[test]
    fn a_failed_hold_start_does_not_stop_on_release() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
        s.set_recording_started(ShortcutAction::DictationHold, false);
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, false),
            Intent::None
        );
    }

    #[test]
    fn a_toggle_stop_does_not_leave_the_hold_owning_the_recording() {
        let mut s = ShortcutState::new();
        // A hold starts the recording and owns it.
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
        s.set_recording_started(ShortcutAction::DictationHold, true);
        // A toggle stops it; the hold must forget its ownership.
        assert_eq!(
            s.fold(ShortcutAction::DictationToggle, Edge::Press, true),
            Intent::StopRecording
        );
        assert!(!s.hold_owns_recording());
        // The hold's later release must not stop a new recording.
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, true),
            Intent::None
        );
    }

    #[test]
    fn quick_capture_opens_on_press_only() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::QuickCapture, Edge::Press, false),
            Intent::OpenCapture
        );
        assert_eq!(
            s.fold(ShortcutAction::QuickCapture, Edge::Release, false),
            Intent::None
        );
    }

    #[test]
    fn repeated_press_is_idempotent() {
        let mut s = ShortcutState::new();
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::None
        );
    }

    #[test]
    fn a_release_that_beats_its_press_cancels_that_press() {
        let mut s = ShortcutState::new();
        // Quick tap: the release edge is handled before the press edge.
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, false),
            Intent::None
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::None
        );
        // The next real hold works normally.
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
        s.set_recording_started(ShortcutAction::DictationHold, true);
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Release, true),
            Intent::StopRecording
        );
    }

    #[test]
    fn an_old_stray_release_does_not_swallow_a_later_press() {
        let mut s = ShortcutState::new();
        s.early_release.insert(
            ShortcutAction::DictationHold,
            Instant::now() - EARLY_RELEASE_WINDOW - Duration::from_millis(10),
        );
        assert_eq!(
            s.fold(ShortcutAction::DictationHold, Edge::Press, false),
            Intent::StartRecording
        );
    }

    #[test]
    fn action_ids_round_trip() {
        for action in [
            ShortcutAction::QuickCapture,
            ShortcutAction::DictationHold,
            ShortcutAction::DictationToggle,
        ] {
            assert_eq!(ShortcutAction::parse(action.id()), Ok(action));
        }
        assert!(ShortcutAction::parse("dictation").is_err());
        assert!(ShortcutAction::parse("").is_err());
    }
}
