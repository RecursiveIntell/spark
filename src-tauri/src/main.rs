// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), String> {
    spark_lib::apply_webkit_workaround();
    let args: Vec<String> = std::env::args().collect();
    // `spark --capture` (from the global hotkey): if Spark is already running,
    // ask it to show the quick-capture window; otherwise fall through and start
    // the app with the capture window visible.
    if args.iter().any(|a| a == "--capture") && spark_lib::capture_ping() {
        return Ok(());
    }
    spark_lib::run()
}
