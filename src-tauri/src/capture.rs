//! Quick-capture intake: a unix socket the CLI / hotkey writes to, plus a
//! single-instance forwarder. A captured line becomes an Inbox idea and the
//! capture window is shown (or the idea is saved silently with --no-show).
use crate::db::Db;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager};

pub fn socket_path() -> PathBuf {
    let base = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("spark");
    let _ = std::fs::create_dir_all(&base);
    base.join("capture.sock")
}

/// Message protocol: a single JSON line
/// {"text": "...", "show": true, "summarize": false} or {"ping": true}
#[derive(Debug, serde::Deserialize)]
struct CaptureMsg {
    #[serde(default)]
    text: String,
    #[serde(default = "yes")]
    show: bool,
    #[serde(default)]
    summarize: bool,
    #[serde(default)]
    ping: bool,
}
const fn yes() -> bool { true }

pub fn send_capture(text: &str, show: bool, summarize: bool) -> std::io::Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)?;
    let msg = serde_json::json!({"text": text, "show": show, "summarize": summarize});
    writeln!(stream, "{msg}")?;
    stream.flush()?;
    Ok(())
}

/// Ask a running Spark to show its quick-capture window. Returns true if a
/// running instance answered (used by `spark --capture` from the global hotkey).
#[must_use]
pub fn capture_ping() -> bool {
    let path = socket_path();
    let Ok(mut stream) = UnixStream::connect(&path) else { return false };
    stream.set_read_timeout(Some(std::time::Duration::from_millis(800))).ok();
    if writeln!(stream, "{{\"ping\":true}}").is_err() {
        return false;
    }
    let _ = stream.flush();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).is_ok() && reply.contains("pong")
}

/// Spawn the socket listener thread. Requires a  handle + .
pub fn spawn_listener(app: AppHandle, db: std::sync::Arc<Db>) {
    let path = socket_path();
    // Remove a stale socket from a previous crashed run.
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            log::error!("capture socket bind failed: {err}");
            return;
        }
    };
    // Restrict socket perms to the owner.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let app = app.clone();
            let db = db.clone();
            std::thread::spawn(move || handle(stream, app, db));
        }
    });
}

fn show_capture_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.show();
        let _ = w.center();
        let _ = w.set_focus();
    }
}

/// Cap a single capture message so a runaway local client cannot exhaust
/// memory via an unbounded line (F-10). 1 MiB is far above any real capture.
const MAX_CAPTURE_BYTES: u64 = 1024 * 1024;

fn read_capture_msg(reader: impl Read) -> Result<CaptureMsg, String> {
    let mut line = String::new();
    let mut bounded = BufReader::new(reader).take(MAX_CAPTURE_BYTES + 1);
    bounded.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.len() as u64 > MAX_CAPTURE_BYTES {
        return Err("capture message exceeds 1 MiB limit".into());
    }
    serde_json::from_str::<CaptureMsg>(line.trim()).map_err(|e| e.to_string())
}

fn handle(mut stream: UnixStream, app: AppHandle, db: std::sync::Arc<Db>) {
    let msg = match read_capture_msg(&stream) {
        Ok(msg) => msg,
        Err(err) => {
            log::warn!("capture message rejected: {err}");
            return;
        }
    };

    if msg.ping {
        show_capture_window(&app);
        let _ = writeln!(stream, "pong");
        let _ = stream.flush();
        return;
    }

    if msg.text.trim().is_empty() {
        return;
    }
    match db.create_idea(Some("inbox"), "", &msg.text, &[], "cli") {
        Ok(idea) => {
            let _ = app.emit(
                "spark://captured",
                serde_json::json!({"idea_id": idea.id, "summarize": msg.summarize}),
            );
            if msg.show {
                show_capture_window(&app);
            }
        }
        Err(err) => log::error!("capture save failed: {err}"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bounded_capture_accepts_valid_message() {
        let msg = read_capture_msg(Cursor::new(br#"{"text":"hello","show":false}"#)).unwrap();
        assert_eq!(msg.text, "hello");
        assert!(!msg.show);
    }

    #[test]
    fn bounded_capture_rejects_oversized_line() {
        let mut bytes = vec![b'a'; MAX_CAPTURE_BYTES as usize + 10];
        bytes.push(b'\n');
        let result = read_capture_msg(Cursor::new(bytes));
        assert!(result.unwrap_err().contains("1 MiB limit"));
    }
}
