//! Bounded local capture protocol. A success receipt is sent only after SQLite commits.
use crate::db::Db;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

const MAX_CAPTURE_BYTES: u64 = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const WORKERS: usize = 4;

pub fn socket_path() -> std::io::Result<PathBuf> {
    let base = dirs::data_dir().ok_or_else(|| std::io::Error::other("user data directory unavailable"))?.join("spark");
    Ok(base.join("capture.sock"))
}
#[derive(Debug, serde::Deserialize)]
struct CaptureMsg {
    #[serde(default)] request_id: Option<String>,
    #[serde(default)] text: String,
    #[serde(default = "yes")] show: bool,
    #[serde(default)] summarize: bool,
    #[serde(default)] ping: bool,
}
const fn yes() -> bool { true }

fn connect() -> std::io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_path()?)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}
pub fn send_capture(text: &str, show: bool, summarize: bool) -> std::io::Result<()> {
    let mut stream = connect()?;
    let request_id = uuid::Uuid::new_v4().to_string();
    writeln!(stream, "{}", serde_json::json!({"request_id": request_id,"text": text, "show": show, "summarize": summarize}))?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream).take(4097).read_line(&mut reply)?;
    if reply.len() > 4096 || !reply.ends_with('\n') {
        return Err(std::io::Error::other("invalid commit receipt; capture outcome unknown"));
    }
    let v: serde_json::Value = serde_json::from_str(&reply).map_err(std::io::Error::other)?;
    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
        && v["request_id"].as_str() == Some(request_id.as_str())
        && v["idea_id"].as_str().is_some_and(|id| !id.trim().is_empty())
    { Ok(()) }
    else { Err(std::io::Error::other(v.get("error").and_then(serde_json::Value::as_str).unwrap_or("capture was not acknowledged"))) }
}

#[must_use]
pub fn capture_ping() -> bool {
    let Ok(mut stream) = connect() else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    if writeln!(stream, "{{\"ping\":true}}").is_err() { return false; }
    let mut reply = String::new();
    BufReader::new(stream).take(4096).read_line(&mut reply).is_ok() && reply.trim() == "pong"
}

pub fn spawn_listener(app: AppHandle, db: std::sync::Arc<Db>) {
    if let Err(err) = listen(app, db) { log::error!("capture socket setup failed: {err}"); }
}
fn listen(app: AppHandle, db: std::sync::Arc<Db>) -> std::io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let path = socket_path()?;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() { return Err(std::io::Error::other("capture path is not a socket")); }
        match UnixStream::connect(&path) {
            Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "capture socket is active")),
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(&path)?,
            Err(err) => return Err(err),
        }
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<UnixStream>(WORKERS);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..WORKERS {
        let (rx, app, db) = (rx.clone(), app.clone(), db.clone());
        std::thread::spawn(move || loop {
            let item = match rx.lock() { Ok(rx) => rx.recv(), Err(_) => break };
            let Ok(stream) = item else { break };
            handle(stream, &app, &db);
        });
    }
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if let Err(std::sync::mpsc::TrySendError::Full(mut stream)) = tx.try_send(stream) {
                reply(&mut stream, serde_json::json!({"ok":false,"error":"capture queue is full; retry"}));
            }
        }
    });
    Ok(())
}
fn show_capture_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.show(); let _ = w.center(); let _ = w.set_focus();
    }
}
fn read_capture_msg(reader: impl Read) -> Result<CaptureMsg, String> {
    let mut line = String::new();
    let mut bounded = BufReader::new(reader).take(MAX_CAPTURE_BYTES + 1);
    bounded.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.len() as u64 > MAX_CAPTURE_BYTES { return Err("capture message exceeds 1 MiB limit".into()); }
    if !line.ends_with('\n') { return Err("incomplete capture message".into()); }
    serde_json::from_str::<CaptureMsg>(line.trim()).map_err(|e| e.to_string())
}
fn reply(stream: &mut UnixStream, value: serde_json::Value) {
    let _ = writeln!(stream, "{value}");
    let _ = stream.flush();
}
fn handle(mut stream: UnixStream, app: &AppHandle, db: &Db) {
    let msg = match read_capture_msg(&stream) {
        Ok(msg) => msg,
        Err(err) => { reply(&mut stream, serde_json::json!({"ok":false,"error":err})); return; }
    };
    if msg.ping {
        show_capture_window(app);
        let _ = writeln!(stream, "pong");
        return;
    }
    if msg.text.trim().is_empty() {
        reply(&mut stream, serde_json::json!({"ok":false,"error":"empty capture"}));
        return;
    }
    let request_id = msg.request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if uuid::Uuid::parse_str(&request_id).is_err() {
        reply(&mut stream,serde_json::json!({"ok":false,"error":"invalid request id"}));
        return;
    }
    use sha2::{Digest,Sha256};
    let input_hash = hex::encode(Sha256::digest(serde_json::to_vec(&(msg.text.as_str(),msg.show,msg.summarize)).unwrap_or_default()));
    match db.create_capture(&request_id,&input_hash,&msg.text) {
        Ok((idea_id,created)) => {
            reply(&mut stream,serde_json::json!({"ok":true,"idea_id":idea_id,"request_id":request_id,"duplicate":!created}));
            if created {
                let _ = app.emit("spark://captured",serde_json::json!({"idea_id":idea_id,"summarize":msg.summarize,"show":msg.show}));
                if msg.show { show_capture_window(app); }
            }
        }
        Err(err) => reply(&mut stream,serde_json::json!({"ok":false,"error":err})),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn bounded_capture_accepts_valid_message() {
        let msg = read_capture_msg(Cursor::new(b"{\"text\":\"hello\",\"show\":false}\n")).unwrap();
        assert_eq!(msg.text, "hello");
        assert!(!msg.show);
    }
    #[test]
    fn bounded_capture_rejects_oversized_line() {
        let mut bytes = vec![b'a'; MAX_CAPTURE_BYTES as usize + 10];
        bytes.push(b'\n');
        assert!(read_capture_msg(Cursor::new(bytes)).unwrap_err().contains("1 MiB limit"));
    }
    #[test]
    fn incomplete_capture_is_rejected() {
        assert!(read_capture_msg(Cursor::new(br#"{"text":"hello"}"#)).is_err());
    }
}
