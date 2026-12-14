//! The XDG GlobalShortcuts portal path.
//!
//! This is the **secondary** shortcut owner: it only works on desktops whose
//! portal can capture a key. Spark's dispatch semantics live in
//! [`crate::shortcuts`], which is the single owner of hold/toggle behaviour;
//! this module only registers shortcuts with the portal and forwards the
//! resulting edges to that owner.
//!
//! On Hyprland, `xdg-desktop-portal-hyprland` reports version 1, ignores
//! `preferred_trigger`, returns an empty `trigger_description`, and has no
//! `ConfigureShortcuts` method. The native Hyprland owner in
//! [`crate::hypr_keys`] is therefore the path that can actually assign a key
//! on this desktop.

use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

use crate::shortcuts::{Edge, ShortcutAction};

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
    /// Sends an "open the portal config dialog" request to the owning task.
    configure_tx: mpsc::UnboundedSender<()>,
    portal_version: u32,
}

impl GlobalShortcuts {
    /// Bind (or reconfigure) one action. Safe to call repeatedly.
    pub async fn configure(
        app: AppHandle,
        manager: GlobalShortcuts,
        action: ShortcutAction,
    ) -> Result<String, String> {
        {
            let mut state = manager
                .0
                .lock()
                .map_err(|_| "shortcut manager lock poisoned")?;
            if let Some(bound) = state.bound.get(&action) {
                if bound.configure_tx.is_closed() {
                    state.bound.remove(&action);
                } else if bound.portal_version < 2 {
                    return Err(
                        "This desktop portal cannot reconfigure an active shortcut. Restart Spark, then choose a new key."
                            .into(),
                    );
                } else {
                    let tx = bound.configure_tx.clone();
                    let trigger = bound.trigger.clone();
                    drop(state);
                    return tx
                        .send(())
                        .map(|_| format!("Configuration opened for {trigger}"))
                        .map_err(|_| {
                            "shortcut listener stopped; press again to rebind".to_string()
                        });
                }
            }
        }
        Self::bind(app, manager, action).await
    }

    async fn bind(
        app: AppHandle,
        manager: GlobalShortcuts,
        action: ShortcutAction,
    ) -> Result<String, String> {
        use ashpd::desktop::global_shortcuts::{
            BindShortcutsOptions, GlobalShortcuts as Portal, NewShortcut,
        };
        use ashpd::desktop::CreateSessionOptions;

        let portal = Portal::new()
            .await
            .map_err(|e| format!("XDG GlobalShortcuts portal unavailable: {e}"))?;
        let portal_version = portal.version();
        if portal_version < 1 {
            return Err("desktop portal does not support global shortcuts".into());
        }
        let session = portal
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(|e| format!("could not create shortcut session: {e}"))?;
        // Subscribe before binding so a quick press immediately after the portal
        // confirmation cannot be lost.
        let activated = portal
            .receive_activated()
            .await
            .map_err(|e| format!("could not listen for shortcut activation: {e}"))?;
        let deactivated = portal
            .receive_deactivated()
            .await
            .map_err(|e| format!("could not listen for shortcut release: {e}"))?;
        let request = portal
            .bind_shortcuts(
                &session,
                &[NewShortcut::new(action.id(), action.description())],
                None,
                BindShortcutsOptions::default(),
            )
            .await
            .map_err(|e| format!("shortcut binding request failed: {e}"))?;
        let response = request
            .response()
            .map_err(|e| format!("shortcut binding was not accepted: {e}"))?;
        let Some(shortcut) = response.shortcuts().iter().find(|s| s.id() == action.id()) else {
            return Err(format!(
                "the desktop did not bind {}; no shortcut is active",
                action.id()
            ));
        };
        let trigger = shortcut.trigger_description().to_string();

        let (configure_tx, mut configure_rx) = mpsc::unbounded_channel::<()>();
        {
            let mut state = manager
                .0
                .lock()
                .map_err(|_| "shortcut manager lock poisoned")?;
            state.bound.insert(
                action,
                BoundShortcut {
                    trigger: trigger.clone(),
                    configure_tx,
                    portal_version,
                },
            );
        }

        // Listen for ShortcutsChanged to update trigger when user reconfigures.
        let changed_stream = portal
            .receive_shortcuts_changed()
            .await
            .map_err(|e| format!("could not listen for shortcuts changed: {e}"))?;
        let manager_clone = manager.clone();
        tauri::async_runtime::spawn(async move {
            let mut stream = std::pin::pin!(changed_stream);
            while let Some(changed) = stream.next().await {
                let new_trigger = changed
                    .shortcuts()
                    .iter()
                    .find(|s| s.id() == action.id())
                    .map(|s| s.trigger_description().to_string());
                if let Some(t) = new_trigger {
                    if let Ok(mut state) = manager_clone.0.lock() {
                        if let Some(bound) = state.bound.get_mut(&action) {
                            bound.trigger = t;
                        }
                    }
                }
            }
        });

        // The session (private type) moves into this task and lives as long
        // as the shortcut is bound. One task per action; events are filtered
        // by shortcut id so cross-session broadcasts are ignored.
        let shortcuts_manager = app
            .try_state::<crate::commands::AppState>()
            .map(|state| state.shortcuts.clone())
            .ok_or_else(|| "Spark is not ready".to_string())?;
        tauri::async_runtime::spawn(async move {
            use ashpd::desktop::global_shortcuts::{
                Activated, ConfigureShortcutsOptions, Deactivated,
            };
            use futures_util::stream::{select, StreamExt};

            enum PortalEvent {
                Activated(Activated),
                Deactivated(Deactivated),
            }
            let events = select(
                activated.map(PortalEvent::Activated),
                deactivated.map(PortalEvent::Deactivated),
            );
            tokio::pin!(events);

            loop {
                tokio::select! {
                    event = events.next() => {
                        let Some(event) = event else { break; };
                        let (id, edge) = match event {
                            PortalEvent::Activated(ev) => {
                                (ev.shortcut_id().to_owned(), Edge::Press)
                            }
                            PortalEvent::Deactivated(ev) => {
                                (ev.shortcut_id().to_owned(), Edge::Release)
                            }
                        };
                        if id != action.id() { continue; }
                        // The shared owner decides what this edge means.
                        let _ = crate::shortcuts::apply(
                            &app,
                            &shortcuts_manager,
                            action,
                            edge,
                        ).await;
                    }
                    request = configure_rx.recv() => {
                        if request.is_none() { break; }
                        if let Err(error) = portal
                            .configure_shortcuts(&session, None, ConfigureShortcutsOptions::default())
                            .await
                        {
                            let _ = app.emit_to(
                                "main",
                                "spark://dictation-hotkey-error",
                                format!("could not open shortcut settings: {error}"),
                            );
                        }
                    }
                }
            }
        });

        if trigger.is_empty() {
            // The portal registered the shortcut but cannot tell us which key
            // fires it. Say so plainly instead of implying a key was chosen.
            Ok(format!(
                "Registered {} with the desktop portal, but this portal does not report a key. Bind it in your desktop settings. (active while Spark runs)",
                action.id()
            ))
        } else {
            Ok(format!(
                "Bound {}: {trigger} (active while Spark runs)",
                action.id()
            ))
        }
    }

    /// Current trigger for one action, if bound.
    pub fn trigger(&self, action: ShortcutAction) -> Option<String> {
        let mut state = self.0.lock().ok()?;
        if state
            .bound
            .get(&action)
            .is_some_and(|b| b.configure_tx.is_closed())
        {
            state.bound.remove(&action);
        }
        state.bound.get(&action).map(|b| b.trigger.clone())
    }

    /// (action id, trigger) for every bound action — settings display.
    pub fn all_triggers(&self) -> Vec<(String, String)> {
        ShortcutAction::ALL
            .iter()
            .filter_map(|a| self.trigger(*a).map(|t| (a.id().to_string(), t)))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Typed Tauri commands (re-exported via commands.rs)
// ---------------------------------------------------------------------------

pub async fn configure_global_shortcut(app: AppHandle, action: String) -> Result<String, String> {
    let action = ShortcutAction::parse(&action).map_err(|e| e.to_string())?;
    let manager = app
        .state::<crate::commands::AppState>()
        .global_shortcuts
        .clone();
    GlobalShortcuts::configure(app, manager, action).await
}

/// One bound shortcut as the settings UI reads it (`ShortcutBinding` in api.ts).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShortcutBinding {
    pub action: String,
    pub trigger: String,
}

pub fn shortcut_bindings(triggers: Vec<(String, String)>) -> Vec<ShortcutBinding> {
    triggers
        .into_iter()
        .map(|(action, trigger)| ShortcutBinding { action, trigger })
        .collect()
}

pub fn global_shortcuts_status(
    state: tauri::State<'_, crate::commands::AppState>,
) -> Vec<ShortcutBinding> {
    shortcut_bindings(state.global_shortcuts.all_triggers())
}
