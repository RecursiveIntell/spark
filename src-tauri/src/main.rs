// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--version" | "-V") => { println!("Spark {}", env!("CARGO_PKG_VERSION")); return Ok(()); }
        Some("--help" | "-h") => { println!("Usage: spark [--capture | --version | --help]\nUse spark-cli to send text to the running app."); return Ok(()); }
        _ => {}
    }
    // `spark --capture` (from the global hotkey): if Spark is already running,
    // ask it to show the quick-capture window; otherwise fall through and start
    // the app with the capture window visible.
    if args.iter().any(|a| a == "--capture") && spark_lib::capture_ping() {
        return Ok(());
    }
    spark_lib::run()
}
