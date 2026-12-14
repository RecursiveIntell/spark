// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--version" | "-V") => {
            println!("Spark {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("Usage: spark [--capture | --shortcut <action> <edge> | --version | --help]");
            println!("  --shortcut <action> <edge>  deliver a shortcut event to the running Spark");
            println!("    actions: quick-capture | dictation-hold | dictation-toggle");
            println!("    edges:   press | release | toggle");
            println!("Use spark-cli to send text to the running app.");
            return Ok(());
        }
        _ => {}
    }
    // `spark --shortcut <action> <edge>` (from a Hyprland binding): deliver the
    // event to the running instance over the shortcut socket. This MUST happen
    // before the single-instance plugin and before the positional-text
    // forwarder, or the edge name would be captured as a note.
    if args.get(1).map(String::as_str) == Some("--shortcut") {
        let action = args.get(2).map(String::as_str).unwrap_or("");
        let edge = args.get(3).map(String::as_str).unwrap_or("");
        if action.is_empty() || edge.is_empty() {
            eprintln!("spark: --shortcut needs <action> <edge>");
            return Err("missing shortcut action or edge".into());
        }
        // Validate before touching the socket so a typo never reaches the app.
        if spark_lib::shortcuts::ShortcutAction::parse(action).is_err() {
            eprintln!("spark: unknown shortcut action: {action}");
            return Err(format!("unknown shortcut action: {action}"));
        }
        if !matches!(edge, "press" | "release" | "toggle") {
            eprintln!("spark: unknown shortcut edge: {edge}");
            return Err(format!("unknown shortcut edge: {edge}"));
        }
        return match spark_lib::shortcut_socket::send_shortcut(action, edge) {
            Ok(result) => {
                println!("{result}");
                Ok(())
            }
            Err(err) => {
                eprintln!("spark: shortcut not delivered: {err}");
                Err(err.to_string())
            }
        };
    }
    // `spark --capture` (from the global hotkey): if Spark is already running,
    // ask it to show the quick-capture window; otherwise fall through and start
    // the app with the capture window visible.
    if args.iter().any(|a| a == "--capture") && spark_lib::capture_ping() {
        return Ok(());
    }
    spark_lib::run()
}
