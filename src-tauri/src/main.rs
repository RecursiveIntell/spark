// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), String> {
    webkit_env_fix();
    let args: Vec<String> = std::env::args().collect();
    // `spark --capture` (from the global hotkey): if Spark is already running,
    // ask it to show the quick-capture window; otherwise fall through and start
    // the app with the capture window visible.
    if args.iter().any(|a| a == "--capture") && spark_lib::capture_ping() {
        return Ok(());
    }
    spark_lib::run()
}

/// WebKitGTK's WebKitWebProcess SIGBUSes on this host when GPU compositing is
/// enabled (host-wide: coredumps show it for unrelated WebKit apps too, since
/// 2026-11-21). Force in-process rendering before any thread spawns.
#[inline(never)]
fn webkit_env_fix() {
    eprintln!("SPARK_WEBKIT_ENV_FIX: applying via libc::setenv");
    unsafe {
        libc::setenv(c"WEBKIT_DISABLE_COMPOSITING_MODE".as_ptr(), c"1".as_ptr(), 1);
        libc::setenv(c"WEBKIT_DISABLE_DMABUF_RENDERER".as_ptr(), c"1".as_ptr(), 1);
        let p = libc::getenv(c"WEBKIT_DISABLE_COMPOSITING_MODE".as_ptr());
        if p.is_null() {
            eprintln!("SPARK_WEBKIT_ENV_FIX: getenv returned NULL");
        } else {
            eprintln!("SPARK_WEBKIT_ENV_FIX: getenv={:?}", std::ffi::CStr::from_ptr(p));
        }
    }
}
