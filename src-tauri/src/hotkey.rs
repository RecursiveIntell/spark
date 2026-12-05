//! Opt-in, desktop-managed global dictation shortcut via XDG GlobalShortcuts.
//! No compositor configuration is edited. A portal session exists only while Spark runs.
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

const SHORTCUT_ID: &str = "dictation";
const EVENT_STARTED: &str = "spark://dictation-hotkey-started";
const EVENT_TRANSCRIBING: &str = "spark://dictation-hotkey-transcribing";
const EVENT_STOPPED: &str = "spark://dictation-hotkey-stopped";
const EVENT_ERROR: &str = "spark://dictation-hotkey-error";

#[derive(Clone, Default)]
pub struct HotkeyManager(Arc<Mutex<ManagerState>>);

#[derive(Default)]
struct ManagerState {
    starting: bool,
    configure_tx: Option<mpsc::UnboundedSender<()>>,
    trigger_description: Option<String>,
    portal_version: u32,
}

impl HotkeyManager {
    pub fn status(&self) -> Option<String> {
        let mut state = self.0.lock().ok()?;
        if state.configure_tx.as_ref().is_some_and(|tx| tx.is_closed()) {
            state.configure_tx = None;
            state.trigger_description = None;
        }
        state.trigger_description.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode { Hold, Toggle }

impl Mode {
    pub fn parse(value: &str) -> Self {
        if value == "toggle" { Self::Toggle } else { Self::Hold }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge { Activated, Deactivated }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action { None, Start, Stop }

#[derive(Default)]
pub struct Reducer {
    pressed: bool,
    pressed_mode: Option<Mode>,
    owns_recording: bool,
}

impl Reducer {
    pub fn owns_recording(&self) -> bool {
        self.owns_recording
    }

    pub fn edge(&mut self, mode: Mode, edge: Edge, recording: bool) -> Action {
        match edge {
            Edge::Activated => {
                if self.pressed { return Action::None; }
                self.pressed = true;
                self.pressed_mode = Some(mode);
                match mode {
                    Mode::Hold if !recording => Action::Start,
                    Mode::Hold => Action::None,
                    Mode::Toggle if recording => { self.owns_recording = false; Action::Stop }
                    Mode::Toggle => Action::Start,
                }
            }
            Edge::Deactivated => {
                if !self.pressed { return Action::None; }
                self.pressed = false;
                let mode = self.pressed_mode.take().unwrap_or(mode);
                if mode == Mode::Hold && self.owns_recording {
                    self.owns_recording = false;
                    Action::Stop
                } else {
                    Action::None
                }
            }
        }
    }
    pub fn start_result(&mut self, success: bool) { self.owns_recording = success; }
}

pub async fn configure(app: AppHandle, manager: HotkeyManager) -> Result<String, String> {
    {
        let mut state = manager.0.lock().map_err(|_| "hotkey manager lock poisoned")?;
        if let Some(tx) = state.configure_tx.as_ref() {
            if state.portal_version < 2 {
                return Err("This desktop portal cannot reconfigure an active shortcut. Restart Spark, then choose a new key.".into());
            }
            if tx.send(()).is_ok() {
                return Ok(format!("Configuration opened for {}", state.trigger_description.as_deref().unwrap_or("dictation shortcut")));
            }
            state.configure_tx = None;
            state.trigger_description = None;
        }
        if state.starting { return Err("shortcut setup is already in progress".into()); }
        state.starting = true;
    }

    match configure_inner(app, manager.clone()).await {
        Ok(label) => Ok(label),
        Err(error) => {
            if let Ok(mut state) = manager.0.lock() { state.starting = false; }
            Err(error)
        }
    }
}

async fn configure_inner(app: AppHandle, manager: HotkeyManager) -> Result<String, String> {
    use ashpd::desktop::global_shortcuts::{
        BindShortcutsOptions, GlobalShortcuts, NewShortcut,
    };
    use ashpd::desktop::CreateSessionOptions;

    let portal = GlobalShortcuts::new().await.map_err(|e| format!("XDG GlobalShortcuts portal unavailable: {e}"))?;
    let portal_version = portal.version();
    if portal_version < 1 { return Err("desktop portal does not support global shortcuts".into()); }
    let session = portal.create_session(CreateSessionOptions::default()).await
        .map_err(|e| format!("could not create global shortcut session: {e}"))?;
    // Subscribe before binding so a quick press immediately after the portal
    // confirmation cannot be lost.
    let activated = portal.receive_activated().await.map_err(|e| format!("could not listen for shortcut activation: {e}"))?;
    let deactivated = portal.receive_deactivated().await.map_err(|e| format!("could not listen for shortcut release: {e}"))?;
    let request = portal.bind_shortcuts(
        &session,
        &[NewShortcut::new(SHORTCUT_ID, "Start/stop Spark dictation")],
        None,
        BindShortcutsOptions::default(),
    ).await.map_err(|e| format!("shortcut binding request failed: {e}"))?;
    let response = request.response().map_err(|e| format!("shortcut binding was not accepted: {e}"))?;
    let Some(shortcut) = response.shortcuts().iter().find(|s| s.id() == SHORTCUT_ID) else {
        return Err("the desktop did not bind a dictation shortcut; no shortcut is active".into());
    };
    let trigger = shortcut.trigger_description().to_string();

    let (tx, mut configure_rx) = mpsc::unbounded_channel::<()>();
    {
        let mut state = manager.0.lock().map_err(|_| "hotkey manager lock poisoned")?;
        state.starting = false;
        state.configure_tx = Some(tx);
        state.trigger_description = Some(trigger.clone());
        state.portal_version = portal_version;
    }

    tauri::async_runtime::spawn(async move {
        use futures_util::stream::{select, StreamExt};
        use ashpd::desktop::global_shortcuts::{
            Activated, ConfigureShortcutsOptions, Deactivated,
        };

        enum PortalEvent { Activated(Activated), Deactivated(Deactivated) }
        let events = select(
            activated.map(PortalEvent::Activated),
            deactivated.map(PortalEvent::Deactivated),
        );
        tokio::pin!(events);
        let mut reducer = Reducer::default();
        let mut recording_target = String::from("main");

        loop {
            tokio::select! {
                event = events.next() => {
                    let Some(event) = event else { break; };
                    let (id, edge) = match event {
                        PortalEvent::Activated(ev) => (ev.shortcut_id().to_owned(), Edge::Activated),
                        PortalEvent::Deactivated(ev) => (ev.shortcut_id().to_owned(), Edge::Deactivated),
                    };
                    if id != SHORTCUT_ID { continue; }

                    let Some(state) = app.try_state::<crate::commands::AppState>() else { continue; };
                    let mode = state.db.get_settings().map(|s| Mode::parse(&s.dictation_hotkey_mode)).unwrap_or(Mode::Hold);
                    let recording = state.recording.lock().map(|guard| guard.is_some()).unwrap_or(false);
                    let was_portal_owned = reducer.owns_recording();
                    let action = reducer.edge(mode, edge, recording);

                    if action == Action::Start {
                        if edge == Edge::Activated {
                            recording_target = focused_window_label(&app);
                        }
                        match crate::commands::start_dictation_inner(&state) {
                            Ok(_) => {
                                reducer.start_result(true);
                                let _ = app.emit_to(recording_target.as_str(), EVENT_STARTED, ());
                            }
                            Err(error) => {
                                reducer.start_result(false);
                                emit_error(&app, &recording_target, &error);
                            }
                        }
                    } else if action == Action::Stop {
                        if !was_portal_owned {
                            // Toggle mode may stop a manual recording; target the
                            // Spark window currently receiving the shortcut.
                            recording_target = focused_window_label(&app);
                        }
                        // A user may have stopped or cancelled manually while
                        // the key remained down; don't turn that into an error.
                        let still_recording = state.recording.lock().map(|guard| guard.is_some()).unwrap_or(false);
                        if still_recording {
                            let _ = app.emit_to(recording_target.as_str(), EVENT_TRANSCRIBING, ());
                            match crate::commands::stop_dictation_inner(&state).await {
                                Ok(payload) => { let _ = app.emit_to(recording_target.as_str(), EVENT_STOPPED, payload); }
                                Err(error) if error == "not recording" => {}
                                Err(error) => emit_error(&app, &recording_target, &error),
                            }
                        }
                    }
                }
                request = configure_rx.recv() => {
                    if request.is_none() { break; }
                    if let Err(error) = portal.configure_shortcuts(&session, None, ConfigureShortcutsOptions::default()).await {
                        emit_error(&app, "main", &format!("could not open shortcut settings: {error}"));
                    }
                }
            }
        }

        if reducer.owns_recording() {
            if let Some(state) = app.try_state::<crate::commands::AppState>() {
                if let Ok(mut guard) = state.recording.lock() {
                    if let Some(recording) = guard.take() {
                        state.wake_word.release_mic(crate::wake_word::MIC_DICTATION);
                        state.wake_word.set_yield_mic(false);
                        recording.discard();
                    }
                }
                emit_error(&app, &recording_target, "shortcut listener stopped; recording discarded for safety");
            }
        }
        if let Ok(mut state) = manager.0.lock() {
            state.configure_tx = None;
            state.trigger_description = None;
            state.starting = false;
        }
    });

    Ok(format!("Bound dictation shortcut: {trigger} (active until Spark exits)"))
}

pub fn focused_window_label(app: &AppHandle) -> String {
    for label in ["capture", "main"] {
        if let Some(window) = app.get_webview_window(label) {
            if window.is_focused().unwrap_or(false) { return label.to_string(); }
        }
    }
    // When Spark is in the background, dictate into the main editor's current idea.
    "main".to_string()
}

fn emit_error(app: &AppHandle, window: &str, message: &str) {
    let _ = app.emit_to(window, EVENT_ERROR, message.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_starts_on_press_and_stops_on_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(true);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, true), Action::Stop);
        assert!(!r.owns_recording());
    }

    #[test]
    fn repeated_press_is_idempotent_and_manual_recording_is_not_owned() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, true), Action::None);
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, true), Action::None);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, true), Action::None);
    }

    #[test]
    fn failed_hold_start_does_not_stop_on_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(false);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, false), Action::None);
    }

    #[test]
    fn toggle_fires_once_on_press_and_ignores_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, false), Action::Start);
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, false), Action::None);
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, true), Action::None);
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, true), Action::Stop);
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, false), Action::None);
    }

    #[test]
    fn mode_is_captured_at_press_for_matching_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(true);
        // The preference can change before release; the matching hold still stops.
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, true), Action::Stop);
    }
}