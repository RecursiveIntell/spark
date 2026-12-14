//! Shortcut intake: a unix socket the Hyprland binding talks to.
//!
//! Hyprland runs `spark --shortcut <action> <edge>` when a chord fires. That
//! process must reach the running app without starting a second GTK instance,
//! so it sends one bounded JSON line over this socket and reads one receipt
//! back. The socket is separate from the capture socket so a shortcut can
//! never be mistaken for a note to save.

use crate::shortcuts::{Edge, ShortcutAction};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use tauri::AppHandle;

/// Where the shortcut socket lives.
pub fn socket_path() -> PathBuf {
    let base = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("spark");
    let _ = std::fs::create_dir_all(&base);
    base.join("shortcut.sock")
}

/// The wire format: one JSON line, `{"action": "...", "edge": "..."}`.
#[derive(Debug, serde::Deserialize)]
struct ShortcutMsg {
    action: String,
    edge: String,
}

/// Cap a shortcut request line so a runaway local client cannot exhaust
/// memory. Real requests are well under 100 bytes.
const MAX_SHORTCUT_BYTES: u64 = 4096;

/// Parse one request line into an action and edge.
pub fn parse_shortcut_request(line: &str) -> Result<(ShortcutAction, Edge), String> {
    let msg: ShortcutMsg = serde_json::from_str(line.trim())
        .map_err(|e| format!("unreadable shortcut request: {e}"))?;
    let action = ShortcutAction::parse(&msg.action)?;
    let edge = match msg.edge.as_str() {
        "press" => Edge::Press,
        "release" => Edge::Release,
        "toggle" => Edge::Toggle,
        other => return Err(format!("unknown shortcut edge: {other}")),
    };
    Ok((action, edge))
}

/// One receipt line, e.g. `{"ok":true,"result":"recording started"}`.
fn shortcut_receipt(ok: bool, result: Option<&str>, error: Option<&str>) -> String {
    format!(
        "{}\n",
        serde_json::json!({"ok": ok, "result": result, "error": error})
    )
}

/// Parse a receipt line, returning the error text when it is not an `ok`.
pub fn parse_shortcut_receipt(line: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("unreadable shortcut receipt: {e}"))?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(value
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("ok")
            .to_string())
    } else {
        Err(value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("shortcut was not handled")
            .to_string())
    }
}

/// Send a shortcut request to the running app and wait for its receipt.
///
/// Used by the `spark --shortcut ...` CLI path.
pub fn send_shortcut(action: &str, edge: &str) -> std::io::Result<String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let msg = serde_json::json!({"action": action, "edge": edge});
    writeln!(stream, "{msg}")?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream).take(8192).read_line(&mut reply)?;
    parse_shortcut_receipt(&reply).map_err(std::io::Error::other)
}

/// Read one bounded request line from a client.
fn read_shortcut_msg(reader: impl Read) -> Result<String, String> {
    let mut line = String::new();
    let mut bounded = BufReader::new(reader).take(MAX_SHORTCUT_BYTES + 1);
    bounded
        .read_line(&mut line)
        .map_err(|e| format!("could not read shortcut request: {e}"))?;
    if line.len() as u64 > MAX_SHORTCUT_BYTES {
        return Err("shortcut request exceeds the size limit".into());
    }
    Ok(line)
}

/// Start the shortcut listener.
pub fn spawn_listener(app: AppHandle, manager: crate::shortcuts::ShortcutManager) {
    let path = socket_path();
    // Remove a stale socket from a previous crashed run.
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            log::error!("shortcut socket bind failed: {err}");
            return;
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let app = app.clone();
            let manager = manager.clone();
            std::thread::spawn(move || {
                // The handler awaits the transcription, so it needs an async
                // context of its own.
                tauri::async_runtime::block_on(handle(stream, app, manager));
            });
        }
    });
}

/// Handle one shortcut client connection.
async fn handle(
    mut stream: UnixStream,
    app: AppHandle,
    manager: crate::shortcuts::ShortcutManager,
) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let read_half = match stream.try_clone() {
        Ok(half) => half,
        Err(err) => {
            let _ = writeln!(
                stream,
                "{}",
                shortcut_receipt(false, None, Some(&err.to_string()))
            );
            return;
        }
    };
    let line = match read_shortcut_msg(read_half) {
        Ok(line) => line,
        Err(err) => {
            let _ = writeln!(stream, "{}", shortcut_receipt(false, None, Some(&err)));
            return;
        }
    };
    let (action, edge) = match parse_shortcut_request(&line) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = writeln!(stream, "{}", shortcut_receipt(false, None, Some(&err)));
            return;
        }
    };
    let outcome = crate::shortcuts::apply(&app, &manager, action, edge).await;
    let receipt = match outcome {
        Ok(result) => shortcut_receipt(true, Some(&result), None),
        Err(err) => shortcut_receipt(false, None, Some(&err)),
    };
    let _ = writeln!(stream, "{receipt}");
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn accepts_the_three_shortcut_edges() {
        let (action, edge) =
            parse_shortcut_request(r#"{"action":"dictation-toggle","edge":"toggle"}"#).unwrap();
        assert_eq!(action, ShortcutAction::DictationToggle);
        assert_eq!(edge, Edge::Toggle);

        let (action, edge) =
            parse_shortcut_request(r#"{"action":"dictation-hold","edge":"press"}"#).unwrap();
        assert_eq!(action, ShortcutAction::DictationHold);
        assert_eq!(edge, Edge::Press);

        let (action, edge) =
            parse_shortcut_request(r#"{"action":"dictation-hold","edge":"release"}"#).unwrap();
        assert_eq!(action, ShortcutAction::DictationHold);
        assert_eq!(edge, Edge::Release);
    }

    #[test]
    fn rejects_unknown_actions_and_edges() {
        assert!(parse_shortcut_request(r#"{"action":"bogus","edge":"press"}"#).is_err());
        assert!(parse_shortcut_request(r#"{"action":"dictation","edge":"press"}"#).is_err());
        assert!(parse_shortcut_request(r#"{"action":"quick-capture","edge":"sideways"}"#).is_err());
        assert!(parse_shortcut_request("not json").is_err());
        assert!(parse_shortcut_request(r#"{"edge":"press"}"#).is_err());
    }

    #[test]
    fn receipt_round_trips() {
        let ok = shortcut_receipt(true, Some("recording started"), None);
        assert_eq!(parse_shortcut_receipt(&ok).unwrap(), "recording started");
        let bad = shortcut_receipt(false, None, Some("not recording"));
        assert!(parse_shortcut_receipt(&bad)
            .unwrap_err()
            .contains("not recording"));
    }

    #[test]
    fn bounded_reader_rejects_an_oversized_line() {
        let big = "x".repeat((MAX_SHORTCUT_BYTES + 10) as usize);
        let result = read_shortcut_msg(Cursor::new(big));
        assert!(result.unwrap_err().contains("size limit"));
    }

    #[test]
    fn bounded_reader_accepts_a_real_request() {
        let line = r#"{"action":"dictation-toggle","edge":"toggle"}"#;
        let result = read_shortcut_msg(Cursor::new(line.to_string())).unwrap();
        assert!(parse_shortcut_request(&result).is_ok());
    }
}
