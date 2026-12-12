//! Spark library entry point: app wiring, state, command registration, tray, capture.
mod capture;
mod commands;
mod db;
mod decisions;
mod llm;
mod models;
mod hotkey;
mod prompts;
mod stt;
mod theme;
mod global_shortcuts;
mod voice_template;
mod wake_word;

pub use capture::capture_ping;
pub use decisions::{triage_capture, CascadeResult};
pub use global_shortcuts::{GlobalShortcuts, ShortcutAction};
pub use hotkey::Mode;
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
/// The microphone and wake-word listener stop at once (F-04). The main
/// window gets `spark://quit-requested`, flushes its pending save and calls
/// `quit_app`. If it does not answer within a few seconds, exit anyway.
fn request_quit(app: &AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        let _ = state.wake_word.stop();
        state.wake_word.set_yield_mic(false);
        let rec = state.recording.lock().ok().and_then(|mut g| g.take());
        if let Some(rec) = rec {
            drop(rec); // Recording::Drop kills pw-record + removes the WAV
        }
    }
    if app.emit_to("main", "spark://quit-requested", ()).is_err() {
        app.exit(0);
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        app.exit(0);
    });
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
        libc::setenv(c"WEBKIT_DISABLE_COMPOSITING_MODE".as_ptr(), c"1".as_ptr(), 0);
        libc::setenv(c"WEBKIT_DISABLE_DMABUF_RENDERER".as_ptr(), c"1".as_ptr(), 0);
    }
    eprintln!("SPARK_WEBKIT_ENV_FIX: compositing disabled; set SPARK_WEBKIT_COMPOSITING=1 to keep the GPU process");
}

pub fn run() -> Result<(), String> {
    apply_webkit_workaround();
    let start_with_capture = std::env::args().any(|a| a == "--capture");
    let db_path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("spark")
        .join("spark.db");
    let database = db::open(&db_path).map_err(|e| format!("failed to open spark database: {}", e))?;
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
            let text: String = args.iter().skip(1).filter(|a| !a.starts_with("--")).cloned().collect::<Vec<_>>().join(" ");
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
                hotkeys: crate::hotkey::HotkeyManager::default(),
                global_shortcuts: crate::global_shortcuts::GlobalShortcuts::default(),
                wake_word: crate::wake_word::WakeWordManager::default(),
            };
            // Restore persisted wake-word config into the manager.
            {
                let s = db_arc.get_settings().map_err(|e| format!("settings: {e}"))?;
                let cfg = crate::wake_word::WakeWordConfig { enabled: s.wake_word_enabled, ..Default::default() };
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
                    if let Err(err) = crate::wake_word::WakeWordManager::start(app_for, wake_manager).await {
                        eprintln!("spark: wake word not resumed: {err}");
                    }
                });
            }
            // Capture socket listener uses its own db handle (Arc).
            capture::spawn_listener(handle.clone(), db_arc.clone());
            build_tray(&handle)?;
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
                            || s.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire)
                    })
                    .unwrap_or(false);
                if dictation_busy {
                    // Never hide/close the only visible Stop control while the
                    // microphone is active. Keep the window visible and explain.
                    api.prevent_close();
                    let _ = window.set_focus();
                    let _ = window.emit("spark://dictation-close-blocked", ());
                } else if window.label() == "capture" {
                    // Closing quick-capture just hides it (keeps the app alive).
                    api.prevent_close();
                    let _ = window.hide();
                } else if window.label() == "main" {
                    // Closing the main window quits the app for real: the hidden
                    // capture window must not keep the process alive (Super+W).
                    // Unique marker string so the running binary is identifiable.
                    eprintln!("SPARK_QUIT_VIA_MAIN_CLOSE: stopping wake-word listener and exiting");
                    api.prevent_close();
                    request_quit(window.app_handle());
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
            commands::configure_dictation_hotkey,
            commands::dictation_hotkey_status,
            commands::configure_global_shortcut,
            commands::global_shortcuts_status,
            commands::show_capture,
            commands::hide_capture,
            commands::focus_main,
            commands::quit_app,
            commands::triage_capture,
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

fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::TrayIconBuilder;
    let show = MenuItem::with_id(app, "show", "Open Spark", true, None::<&str>)?;
    let capture = MenuItem::with_id(app, "capture", "Quick capture", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &capture, &quit])?;
    let Some(icon) = app.default_window_icon().cloned() else {
        log::warn!("spark tray skipped: no default window icon");
        return Ok(());
    };
    let _tray = TrayIconBuilder::new()
        .icon(icon)
        .menu(&menu)
        .tooltip("Spark — idea capture")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "capture" => {
                if let Some(w) = app.get_webview_window("capture") {
                    let _ = w.show();
                    let _ = w.center();
                    let _ = w.set_focus();
                }
            }
            "quit" => {
                // Stop any active recording before exiting so the microphone
                // never keeps capturing after Spark closes (F-04).
                if let Some(state) = app.try_state::<AppState>() {
                    if state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = app.emit_to("main", "spark://dictation-close-blocked", ());
                        return;
                    }
                }
                request_quit(app);
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}