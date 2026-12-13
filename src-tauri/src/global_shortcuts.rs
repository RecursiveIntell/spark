//! Unified global shortcuts via the XDG GlobalShortcuts portal.
//!
//! One manager for every global action (quick capture + dictation). Each
//! action binds its own portal session on demand; the session lives inside
//! its spawned task (ashpd's Session type is private, so it must never be
//! named in a field or signature — type inference carries it, exactly like
//! hotkey.rs). The portal remembers the user's chosen key across restarts.
//! No compositor configuration is ever edited.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use futures_util::StreamExt;

use crate::hotkey::{Action, Edge, Mode, Reducer};

// ---------------------------------------------------------------------------
// Action registry — single source of truth for ids, labels, preferred keys
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    QuickCapture,
    DictationHold,
    DictationToggle,
}

impl ShortcutAction {
    pub const fn id(self) -> &'static str {
        match self {
            Self::QuickCapture => "quick-capture",
            Self::DictationHold => "dictation-hold",
            Self::DictationToggle => "dictation-toggle",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::QuickCapture => "Open Spark quick capture",
            Self::DictationHold => "Spark dictation — hold to talk, release to transcribe",
            Self::DictationToggle => "Spark dictation — press to start, press again to stop",
        }
    }

    pub const fn preferred_trigger(self) -> &'static str {
        match self {
            Self::QuickCapture => "SUPER+ALT+I",
            Self::DictationHold => "SUPER+SHIFT+D",
            Self::DictationToggle => "SUPER+ALT+D",
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::QuickCapture, Self::DictationHold, Self::DictationToggle]
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::all().iter().copied().find(|a| a.id() == id)
    }

    /// Dictation actions carry a fixed behavior; quick capture has none.
    fn dictation_mode(self) -> Option<Mode> {
        match self {
            Self::DictationHold => Some(Mode::Hold),
            Self::DictationToggle => Some(Mode::Toggle),
            Self::QuickCapture => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct GlobalShortcuts(Arc<Mutex<ManagerState>>);

#[derive(Default)]
struct ManagerState {
    bound: HashMap<ShortcutAction, BoundShortcut>,
}

struct BoundShortcut {
    /// Current trigger description (updated via ShortcutsChanged signal).
    trigger: String,
    /// Sends a "open the portal config dialog" request to the owning task.
    configure_tx: mpsc::UnboundedSender<()>,
    portal_version: u32,
}

impl GlobalShortcuts {
    /// Bind (or reconfigure) one action. Safe to call repeatedly.
    pub async fn configure(app: AppHandle, manager: GlobalShortcuts, action: ShortcutAction) -> Result<String, String> {
        {
            let mut state = manager.0.lock().map_err(|_| "shortcut manager lock poisoned")?;
            if let Some(bound) = state.bound.get(&action) {
                if bound.configure_tx.is_closed() {
                    state.bound.remove(&action);
                } else if bound.portal_version < 2 {
                    return Err("This desktop portal cannot reconfigure an active shortcut. Restart Spark, then choose a new key.".into());
                } else {
                    let tx = bound.configure_tx.clone();
                    let trigger = bound.trigger.clone();
                    drop(state);
                    return tx.send(())
                        .map(|_| format!("Configuration opened for {trigger}"))
                        .map_err(|_| "shortcut listener stopped; press again to rebind".to_string());
                }
            }
        }
        Self::bind(app, manager, action).await
    }

    async fn bind(app: AppHandle, manager: GlobalShortcuts, action: ShortcutAction) -> Result<String, String> {
        use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts as Portal, NewShortcut};
        use ashpd::desktop::CreateSessionOptions;

        let portal = Portal::new().await.map_err(|e| format!("XDG GlobalShortcuts portal unavailable: {e}"))?;
        let portal_version = portal.version();
        if portal_version < 1 {
            return Err("desktop portal does not support global shortcuts".into());
        }
        let session = portal.create_session(CreateSessionOptions::default()).await
            .map_err(|e| format!("could not create shortcut session: {e}"))?;
        // Subscribe before binding so a press right after confirmation is not lost.
        let activated = portal.receive_activated().await.map_err(|e| format!("could not listen for shortcut activation: {e}"))?;
        let deactivated = portal.receive_deactivated().await.map_err(|e| format!("could not listen for shortcut release: {e}"))?;
        let request = portal.bind_shortcuts(
            &session,
            &[NewShortcut::new(action.id(), action.description()).preferred_trigger(action.preferred_trigger())],
            None,
            BindShortcutsOptions::default(),
        ).await.map_err(|e| format!("shortcut binding request failed: {e}"))?;
        let response = request.response().map_err(|e| format!("shortcut binding was not accepted: {e}"))?;
        let Some(shortcut) = response.shortcuts().iter().find(|s| s.id() == action.id()) else {
            return Err(format!("the desktop did not bind {}; no shortcut is active", action.id()));
        };
        let trigger = shortcut.trigger_description().to_string();

        let (configure_tx, mut configure_rx) = mpsc::unbounded_channel::<()>();
        {
            let mut state = manager.0.lock().map_err(|_| "shortcut manager lock poisoned")?;
            state.bound.insert(action, BoundShortcut {
                trigger: trigger.clone(),
                configure_tx,
                portal_version,
            });
        }

        // Listen for ShortcutsChanged to update trigger when user reconfigures
        let _action_for_changed = action;
        let changed_stream = portal.receive_shortcuts_changed().await
            .map_err(|e| format!("could not listen for shortcuts changed: {e}"))?;
        let manager_clone = manager.clone();
        let action_for_changed_clone = action;
        tauri::async_runtime::spawn(async move {
            let mut stream = std::pin::pin!(changed_stream);
            while let Some(changed) = stream.next().await {
                let new_trigger = changed.shortcuts()
                    .iter()
                    .find(|s| s.id() == action_for_changed_clone.id())
                    .map(|s| s.trigger_description().to_string());
                if let Some(t) = new_trigger {
                    let mut state = manager_clone.0.lock().ok();
                    if let Some(state) = state.as_mut() {
                        if let Some(bound) = state.bound.get_mut(&action_for_changed_clone) {
                            bound.trigger = t;
                        }
                    }
                }
            }
        });

        // The session (private type) moves into this task and lives as long
        // as the shortcut is bound. One task per action; events are filtered
        // by shortcut id so cross-session broadcasts are ignored.
        let _mgr = manager.clone();
        tauri::async_runtime::spawn(async move {
            use futures_util::stream::{select, StreamExt};
            use ashpd::desktop::global_shortcuts::{Activated, ConfigureShortcutsOptions, Deactivated};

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
                        if id != action.id() { continue; }
                        let Some(state) = app.try_state::<crate::commands::AppState>() else { continue; };

                        match action {
                            ShortcutAction::QuickCapture => {
                                if edge == Edge::Activated {
                                    if let Some(w) = app.get_webview_window("capture") {
                                        let _ = w.show();
                                        let _ = w.center();
                                        let _ = w.set_focus();
                                    }
                                    let _ = app.emit_to("capture", "spark://global-capture-opened", ());
                                }
                            }
                            ShortcutAction::DictationHold | ShortcutAction::DictationToggle => {
                                let mode = action.dictation_mode().unwrap_or(Mode::Hold);
                                let recording = state.recording.lock().map(|g| g.is_some()).unwrap_or(false);
                                let was_portal_owned = reducer.owns_recording();
                                let act = reducer.edge(mode, edge, recording);
                                if act == Action::Start {
                                    if edge == Edge::Activated {
                                        recording_target = crate::hotkey::focused_window_label(&app);
                                    }
                                    match crate::commands::start_dictation_inner(&state) {
                                        Ok(_) => {
                                            reducer.start_result(true);
                                            let _ = app.emit_to(recording_target.as_str(), "spark://dictation-hotkey-started", ());
                                        }
                                        Err(error) => {
                                            reducer.start_result(false);
                                            let _ = app.emit_to(recording_target.as_str(), "spark://dictation-hotkey-error", error);
                                        }
                                    }
                                } else if act == Action::Stop {
                                    if !was_portal_owned {
                                        recording_target = crate::hotkey::focused_window_label(&app);
                                    }
                                    let still_recording = state.recording.lock().map(|g| g.is_some()).unwrap_or(false);
                                    if still_recording {
                                        let _ = app.emit_to(recording_target.as_str(), "spark://dictation-hotkey-transcribing", ());
                                        match crate::commands::stop_dictation_inner(&state).await {
                                            Ok(payload) => { let _ = app.emit_to(recording_target.as_str(), "spark://dictation-hotkey-stopped", payload); }
                                            Err(error) if error == "not recording" => {}
                                            Err(error) => { let _ = app.emit_to(recording_target.as_str(), "spark://dictation-hotkey-error", error); }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    request = configure_rx.recv() => {
                        if request.is_none() { break; }
                        if let Err(error) = portal.configure_shortcuts(&session, None, ConfigureShortcutsOptions::default()).await {
                            let _ = app.emit_to("main", "spark://dictation-hotkey-error", format!("could not open shortcut settings: {error}"));
                        }
                    }
                }
            }
            if reducer.owns_recording() {
                if let Some(state) = app.try_state::<crate::commands::AppState>() {
                    if let Ok(mut guard) = state.recording.lock() {
                        if let Some(recording) = guard.take() {
                            state.wake_word.set_yield_mic(false);
                            recording.discard();
                        }
                    }
                }
            }
        });

        Ok(format!("Bound {}: {trigger} (active while Spark runs)", action.id()))
    }

    /// Current trigger for one action, if bound.
    pub fn trigger(&self, action: ShortcutAction) -> Option<String> {
        let mut state = self.0.lock().ok()?;
        if state.bound.get(&action).is_some_and(|b| b.configure_tx.is_closed()) {
            state.bound.remove(&action);
        }
        state.bound.get(&action).map(|b| b.trigger.clone())
    }

    /// (action id, trigger) for every bound action — settings display.
    pub fn all_triggers(&self) -> Vec<(String, String)> {
        ShortcutAction::all().iter()
            .filter_map(|a| self.trigger(*a).map(|t| (a.id().to_string(), t)))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Typed Tauri commands (re-exported via commands.rs)
// ---------------------------------------------------------------------------

pub async fn configure_global_shortcut(app: AppHandle, action: String) -> Result<String, String> {
    let action = ShortcutAction::from_id(&action).ok_or_else(|| format!("unknown shortcut action: {action}"))?;
    let manager = app.state::<crate::commands::AppState>().global_shortcuts.clone();
    GlobalShortcuts::configure(app, manager, action).await
}

/// One bound shortcut as the settings UI reads it (`ShortcutBinding` in api.ts).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShortcutBinding {
    pub action: String,
    pub trigger: String,
}

pub fn shortcut_bindings(triggers: Vec<(String, String)>) -> Vec<ShortcutBinding> {
    triggers.into_iter().map(|(action, trigger)| ShortcutBinding { action, trigger }).collect()
}

pub fn global_shortcuts_status(state: tauri::State<'_, crate::commands::AppState>) -> Vec<ShortcutBinding> {
    let mut bindings = shortcut_bindings(state.global_shortcuts.all_triggers());
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Ok(out) = std::process::Command::new("hyprctl").args(["binds", "-j"]).output() {
            if out.status.success() {
                if let Some(trigger) = hypr_capture_trigger(&out.stdout) {
                    bindings.push(ShortcutBinding { action: "desktop-capture".into(), trigger });
                }
            }
        }
    }
    bindings
}

fn hypr_capture_trigger(data: &[u8]) -> Option<String> {
    let rows = serde_json::from_slice::<Vec<serde_json::Value>>(data).ok()?;
    let row = rows.iter().find(|b| b["description"] == "Spark quick capture" && b["submap"] == "")?;
    let mask = row["modmask"].as_u64()?;
    let key = row["key"].as_str()?;
    if key.is_empty() || mask & !77 != 0 { return None; }
    let mut chord: Vec<_> = [(64,"Super"),(4,"Ctrl"),(8,"Alt"),(1,"Shift")].into_iter()
        .filter_map(|(bit,name)| (mask & bit != 0).then_some(name)).collect();
    chord.push(key);
    let conflict = rows.iter().filter(|b| b["submap"] == "" && b["key"] == key && b["modmask"] == mask).count() > 1;
    Some(format!("{} (Hyprland{})", chord.join("+"), if conflict { ", conflict" } else { "" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_shortcut_checks_live_chord_and_collisions() {
        let capture = r#"{"description":"Spark quick capture","modmask":72,"key":"I","submap":""}"#;
        assert_eq!(hypr_capture_trigger(format!("[{capture}]").as_bytes()).as_deref(), Some("Super+Alt+I (Hyprland)"));
        assert!(hypr_capture_trigger(format!("[{capture},{capture}]").as_bytes()).unwrap().contains("conflict"));
        assert!(hypr_capture_trigger(b"[]").is_none());
    }

    #[test]
    fn status_serializes_as_objects_the_ui_reads() {
        let bindings = shortcut_bindings(vec![("quick-capture".into(), "SUPER+I".into())]);
        let json = serde_json::to_value(bindings).unwrap();
        assert_eq!(json, serde_json::json!([{"action": "quick-capture", "trigger": "SUPER+I"}]));
    }

    #[test]
    fn action_ids_round_trip() {
        for action in ShortcutAction::all() {
            assert_eq!(ShortcutAction::from_id(action.id()), Some(*action));
        }
        assert_eq!(ShortcutAction::from_id("dictation"), None); // legacy id is not ours
        assert_eq!(ShortcutAction::from_id(""), None);
    }

    #[test]
    fn dictation_actions_have_fixed_modes() {
        assert_eq!(ShortcutAction::DictationHold.dictation_mode(), Some(Mode::Hold));
        assert_eq!(ShortcutAction::DictationToggle.dictation_mode(), Some(Mode::Toggle));
        assert_eq!(ShortcutAction::QuickCapture.dictation_mode(), None);
    }

    #[test]
    fn preferred_triggers_are_distinct() {
        let triggers: std::collections::HashSet<_> =
            ShortcutAction::all().iter().map(|a| a.preferred_trigger()).collect();
        assert_eq!(triggers.len(), 3);
    }

    #[test]
    fn unbound_manager_reports_no_triggers() {
        let m = GlobalShortcuts::default();
        assert!(m.all_triggers().is_empty());
        assert_eq!(m.trigger(ShortcutAction::QuickCapture), None);
    }
}