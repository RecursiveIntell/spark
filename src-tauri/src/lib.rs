//! Spark library entry point: app wiring, state, command registration, tray, capture.
mod capture;
mod commands;
mod db;
mod decisions;
mod global_shortcuts;
mod bridge;
mod bridge_server;
mod bridge_routes;
mod bridge_writes;
mod bridge_summarize;
mod bridge_control;
mod bridge_parity;
mod bridge_dictation;
mod hypr_keys;
mod llm;
mod models;
mod prompts;
pub mod shortcut_socket;
pub mod shortcuts;
mod stt;
mod theme;
mod voice_template;
mod wake_word;

pub use capture::capture_ping;
pub use decisions::{triage_capture, CascadeResult};
pub use global_shortcuts::GlobalShortcuts;
pub use shortcuts::{Edge, ShortcutAction, ShortcutManager};
pub use wake_word::{WakeWordConfig, WakeWordManager, WakeWordState};

// build.rs hashes ../dist into this env var so frontend-only edits recompile
// the crate and re-embed the current assets (Tauri's macro has no Cargo dep-info).
const _: &str = env!("SPARK_DIST_HASH");

use commands::AppState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};

/// Quit after the main window has saved its open edit.
///
/// Never force-quit a webview with pending writes. Capture flushes its draft
/// first and hands the request to main, which owns the final save barrier.
fn request_quit(app: &AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        if commands::dictation_is_active(&state)
            || state.wake_word.is_capturing()
            || state.wake_word.is_enrolling()
        {
            // A tray request can arrive while both editors are hidden.
            if let Some(main) = app.get_webview_window("main") {
                if !main.is_visible().unwrap_or(false)
                    && !app
                        .get_webview_window("capture")
                        .is_some_and(|w| w.is_visible().unwrap_or(false))
                {
                    let _ = main.show();
                    let _ = main.set_focus();
                }
            }
            let _ = app.emit("spark://dictation-close-blocked", ());
            return;
        }
    }
    if let Err(error) = app.emit_to("capture", "spark://quit-requested", ()) {
        log::error!("Unable to ask capture to save before exit: {error}");
    }
}

pub fn apply_webkit_workaround() {
    // Host-specific: WebKitGTK's GPU process SIGBUSes on this machine.
    // Set SPARK_WEBKIT_COMPOSITING=1 to keep compositing on other GPUs.
    if std::env::var("SPARK_WEBKIT_COMPOSITING").ok().as_deref() == Some("1") {
        eprintln!("SPARK_WEBKIT_ENV_FIX: skipped (SPARK_WEBKIT_COMPOSITING=1)");
        return;
    }
    unsafe {
        let already = libc::getenv(c"WEBKIT_DISABLE_COMPOSITING_MODE".as_ptr());
        if !already.is_null() && libc::strcmp(already, c"1".as_ptr()) == 0 {
            return;
        }
        // overwrite=0: a value the user set on purpose (for example
        // WEBKIT_DISABLE_DMABUF_RENDERER=0) wins over this default.
        libc::setenv(
            c"WEBKIT_DISABLE_COMPOSITING_MODE".as_ptr(),
            c"1".as_ptr(),
            0,
        );
        libc::setenv(c"WEBKIT_DISABLE_DMABUF_RENDERER".as_ptr(), c"1".as_ptr(), 0);
    }
    eprintln!("SPARK_WEBKIT_ENV_FIX: compositing disabled; set SPARK_WEBKIT_COMPOSITING=1 to keep the GPU process");
}

pub fn run() -> Result<(), String> {
    apply_webkit_workaround();
    let start_with_capture = std::env::args().any(|a| a == "--capture");
    let db_path = dirs::data_dir()
        .ok_or("Cannot locate a private Spark data directory")?
        .join("spark")
        .join("spark.db");
    let database =
        db::open(&db_path).map_err(|e| format!("failed to open spark database: {}", e))?;
    let db_arc = Arc::new(database);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Second launch: focus main window, or show capture for --capture.
            if args.iter().any(|a| a == "--capture") {
                if let Some(w) = app.get_webview_window("capture") {
                    let _ = w.show();
                    let _ = w.center();
                    let _ = w.set_focus();
                }
                return;
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
            let text: String = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if !text.trim().is_empty() {
                if let Err(err) = capture::send_capture(&text, true, false) {
                    log::error!("forwarded capture was not saved: {err}");
                }
            }
        }))
        .setup(move |app| {
            let handle = app.handle().clone();
            let state = AppState {
                db: db_arc.as_ref().clone(),
                cancels: Mutex::new(HashMap::new()),
                recording: Mutex::new(None),
                dictation_transcribing: std::sync::atomic::AtomicBool::new(false),
                global_shortcuts: crate::global_shortcuts::GlobalShortcuts::default(),
                shortcuts: crate::shortcuts::ShortcutManager::default(),
                wake_word: crate::wake_word::WakeWordManager::default(),
            };
            // Restore persisted wake-word config into the manager.
            {
                let s = db_arc
                    .get_settings()
                    .map_err(|e| format!("settings: {e}"))?;
                let cfg = crate::wake_word::WakeWordConfig {
                    enabled: s.wake_word_enabled,
                    any_voice: s.wake_word_any_voice,
                    ..Default::default()
                };
                let model = s.wake_word_model_path.map(std::path::PathBuf::from);
                state.wake_word.set_config(cfg);
                state.wake_word.set_model_path(model);
            }
            let resume_wake_word = state.wake_word.config().enabled;
            let wake_manager = state.wake_word.clone();
            app.manage(state);
            // The setting says "enabled", so listen again after a restart.
            // start() refuses without an enrolled template; that is logged.
            if resume_wake_word {
                let app_for = handle.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) =
                        crate::wake_word::WakeWordManager::start(app_for, wake_manager).await
                    {
                        eprintln!("spark: wake word not resumed: {err}");
                    }
                });
            }
            // Capture socket listener uses its own db handle (Arc).
            capture::spawn_listener(handle.clone(), db_arc.clone());
            // Shortcut socket: the Hyprland binding talks to the running app
            // through this, never by starting a second instance.
            {
                let manager = app.state::<AppState>().shortcuts.clone();
                shortcut_socket::spawn_listener(handle.clone(), manager);
            }
            build_tray(handle.clone());
            // Tailscale web bridge: off unless the operator enabled it. Bind
            // address comes from settings and is re-checked to be a tailnet IP.
            spawn_bridge_if_enabled(handle.clone(), db_arc.as_ref().clone());
            std::thread::spawn(|| {
                let n = stt::sweep_stale_recordings();
                if n > 0 {
                    eprintln!("spark: removed {n} leftover dictation recording(s)");
                }
            });
            if start_with_capture {
                if let Some(w) = app.get_webview_window("capture") {
                    let _ = w.show();
                    let _ = w.center();
                    let _ = w.set_focus();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let dictation_busy = window
                    .app_handle()
                    .try_state::<AppState>()
                    .map(|s| {
                        s.recording.lock().map(|g| g.is_some()).unwrap_or(false)
                            || s.dictation_transcribing
                                .load(std::sync::atomic::Ordering::Acquire)
                            || (window.label() == "main" && s.wake_word.is_enrolling())
                    })
                    .unwrap_or(false);
                if dictation_busy {
                    // Never hide/close the only visible Stop control while the
                    // microphone is active. Keep the window visible and explain.
                    api.prevent_close();
                    let _ = window.set_focus();
                    let _ = window
                        .app_handle()
                        .emit("spark://dictation-close-blocked", ());
                } else if window.label() == "capture" {
                    // Closing quick-capture just hides it (keeps the app alive).
                    api.prevent_close();
                    let _ = window.emit_to("capture", "spark://close-capture", ());
                } else if window.label() == "main" {
                    // Let the editor save before hiding. Only tray Quit should
                    // flush both windows and shut down the background listener.
                    api.prevent_close();
                    if let Err(error) = window.emit_to("main", "spark://close-main", ()) {
                        log::error!("Unable to ask the editor to save before hiding: {error}");
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_clusters,
            commands::create_cluster,
            commands::rename_cluster,
            commands::archive_cluster,
            commands::list_ideas,
            commands::get_idea,
            commands::create_idea,
            commands::update_idea,
            commands::delete_idea,
            commands::search,
            commands::count_ideas,
            commands::list_summaries,
            commands::delete_summary,
            commands::list_modes,
            commands::list_providers,
            commands::upsert_provider,
            commands::delete_provider,
            commands::list_models,
            commands::get_settings,
            commands::set_setting,
            commands::get_theme,
            commands::test_provider,
            commands::summarize,
            commands::cancel_summarize,
            commands::export_idea_markdown,
            commands::save_markdown_file,
            commands::dictation_status,
            commands::start_dictation,
            commands::stop_dictation,
            commands::cancel_dictation,
            commands::configure_global_shortcut,
            commands::global_shortcuts_status,
            commands::native_shortcuts_available,
            commands::native_shortcuts_status,
            commands::native_shortcut_assign,
            commands::native_shortcut_remove,
            commands::shortcut_chord_from_key,
            commands::shortcut_keycode_name,
            commands::shortcut_state,
            commands::show_capture,
            commands::hide_capture,
            commands::focus_main,
            commands::quit_app,
            commands::capture_saved,
            commands::triage_capture,
            commands::bridge_revoke_device,
            commands::bridge_list_devices,
            commands::bridge_status,
            commands::bridge_set_enabled,
            commands::bridge_offer_pairing,
            commands::bridge_pending_requests,
            commands::bridge_approve_request,
            commands::bridge_deny_request,
            commands::wake_word_start,
            commands::wake_word_stop,
            commands::wake_word_status,
            commands::wake_word_set_config,
            commands::wake_word_enroll,
            commands::wake_word_enroll_record,
        ])
        .run(tauri::generate_context!())
        .map_err(|e| format!("error while running spark: {}", e))
}

// Speak StatusNotifierItem directly. This avoids the legacy GTK indicator
// library and lets the watcher come online after Spark during desktop login.
struct SparkTray(AppHandle);

impl SparkTray {
    fn open(&self, label: &str) {
        if let Some(window) = self.0.get_webview_window(label) {
            let _ = window.show();
            if label == "capture" {
                let _ = window.center();
            }
            let _ = window.set_focus();
        }
    }
}

impl ksni::Tray for SparkTray {
    fn id(&self) -> String {
        "com.recursiveintell.spark".into()
    }
    fn title(&self) -> String {
        "Spark".into()
    }
    fn icon_name(&self) -> String {
        "spark".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let Some(image) = self.0.default_window_icon() else {
            return Vec::new();
        };
        let mut data = image.rgba().to_vec();
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1); // StatusNotifierItem expects network-order ARGB.
        }
        vec![ksni::Icon {
            width: image.width() as i32,
            height: image.height() as i32,
            data,
        }]
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Spark".into(),
            description: "Idea capture".into(),
            ..Default::default()
        }
    }
    fn activate(&mut self, _: i32, _: i32) {
        self.open("main");
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "Open Spark".into(),
                activate: Box::new(|s: &mut Self| s.open("main")),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quick capture".into(),
                activate: Box::new(|s: &mut Self| s.open("capture")),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|s: &mut Self| request_quit(&s.0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Start the Tailscale web bridge if the operator enabled it. Off by default.
///
/// Reads `bridge_enabled` and `bridge_bind` from the settings table (the single
/// source of truth). The bind address must be a tailnet IP; anything else is
/// logged and refused, and nothing listens.
///
/// Runs in the background and keeps trying for a while: at login Tailscale is
/// often not connected yet when Spark starts, and one failed attempt used to
/// leave the web app down for the whole session.
fn spawn_bridge_if_enabled(app: AppHandle, db: crate::db::Db) {
    if db.raw_setting("bridge_enabled").as_deref() != Some("1") {
        return;
    }
    tauri::async_runtime::spawn(async move {
        // About ten minutes: 5s, 10s, then every 20s.
        let mut delay = std::time::Duration::from_secs(5);
        for attempt in 0..32 {
            let db2 = db.clone();
            let app2 = app.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                if db2.raw_setting("bridge_enabled").as_deref() != Some("1") {
                    return Ok(true); // turned off meanwhile; nothing to do
                }
                let info = bridge::tailnet_info()?;
                let assets = commands::embedded_assets(&app2);
                let port = bridge_control::port(&db2);
                bridge_control::start(db2, &info, port, assets).map(|_| true)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            match result {
                Ok(_) => return,
                Err(err) => {
                    eprintln!("spark-bridge: not started (attempt {}): {err}", attempt + 1);
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(std::time::Duration::from_secs(20));
        }
    });
}

fn build_tray(app: AppHandle) {
    use ksni::TrayMethods;
    tauri::async_runtime::spawn(async move {
        if let Err(error) = SparkTray(app).assume_sni_available(true).spawn().await {
            eprintln!("spark: unable to start desktop tray: {error}");
        }
    });
}
