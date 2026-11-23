// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), String> {
    // WebKitGTK's WebKitWebProcess SIGBUSes on this host when GPU compositing is
    // enabled (system-wide issue, also hits non-Spark WebKit apps). Set this
    // BEFORE anything spawns threads so the webview inherits it.
    // SAFETY: main() runs before any thread is spawned.
    unsafe {
        std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    };
    let args: Vec<String> = std::env::args().collect();
    // `spark --capture` (from the global hotkey): if Spark is already running,
    // ask it to show the quick-capture window; otherwise fall through and start
    // the app with the capture window visible.
    if args.iter().any(|a| a == "--capture") && spark_lib::capture_ping() {
        return Ok(());
    }
    spark_lib::run()
}