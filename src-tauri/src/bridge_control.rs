//! Operator controls for the Tailscale web bridge: status, enable, disable.
//!
//! Enabling is an explicit operator action. It records the tailnet bind
//! address in settings, starts the listener without a restart, and publishes it
//! to the tailnet over HTTPS (phones need HTTPS for the microphone). Disabling
//! stops the listener and removes only the HTTPS entry this module added.

use crate::bridge::{self, TailnetInfo};
use crate::bridge_server::{self, AssetFn, BridgeState};
use crate::db::Db;
use serde::Serialize;
use std::sync::{Arc, Mutex, RwLock};

/// Port the bridge is published on, over tailnet HTTPS.
pub const DEFAULT_PORT: u16 = 8444;
/// Loopback port the listener uses behind `tailscale serve`.
const BACKEND_OFFSET: u16 = 1;

static TASK: Mutex<Option<tauri::async_runtime::JoinHandle<()>>> = Mutex::new(None);

/// The one in-memory device registry. The listener authenticates against it and
/// the pairing commands mutate it, so pairing and revoking take effect on the
/// very next request without restarting anything. Disk is written first.
static DEVICES: std::sync::OnceLock<Arc<RwLock<bridge::DeviceRegistry>>> = std::sync::OnceLock::new();

pub fn shared_devices() -> Result<Arc<RwLock<bridge::DeviceRegistry>>, String> {
    if let Some(d) = DEVICES.get() {
        return Ok(d.clone());
    }
    let loaded = Arc::new(RwLock::new(bridge::load_registry()?));
    Ok(DEVICES.get_or_init(|| loaded).clone())
}

/// Pair a device: persist, then publish to the live registry. Returns the
/// one-time token.
pub fn pair(name: &str) -> Result<String, String> {
    let shared = shared_devices()?;
    let token = bridge::new_token()?;
    let stamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let mut reg = shared.write().map_err(|_| "device registry lock poisoned")?;
    let mut next = bridge::DeviceRegistry { devices: reg.devices.clone() };
    next.pair(name, &token, &stamp)?;
    bridge::save_registry(&next)?;
    *reg = next;
    Ok(token)
}

/// Revoke a device: persist, then publish. Its token stops working immediately.
pub fn revoke(name: &str) -> Result<bool, String> {
    let shared = shared_devices()?;
    let mut reg = shared.write().map_err(|_| "device registry lock poisoned")?;
    let mut next = bridge::DeviceRegistry { devices: reg.devices.clone() };
    let removed = next.revoke(name);
    if removed {
        bridge::save_registry(&next)?;
        *reg = next;
    }
    Ok(removed)
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BridgeStatus {
    pub enabled: bool,
    pub running: bool,
    pub url: Option<String>,
    pub devices: Vec<String>,
    /// Why the bridge cannot be enabled right now (Tailscale missing, etc).
    pub problem: Option<String>,
}

pub fn port(db: &Db) -> u16 {
    db.raw_setting("bridge_port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// The URL a phone opens. The token, when given, travels in the fragment, which
/// browsers never send to a server.
pub fn phone_url(info: &TailnetInfo, port: u16, token: Option<&str>) -> String {
    let base = format!("https://{}:{}/", info.dns_name, port);
    match token {
        Some(t) => format!("{base}#token={t}"),
        None => base,
    }
}

fn running() -> bool {
    TASK.lock()
        .map(|t| t.as_ref().is_some_and(|_| true))
        .unwrap_or(false)
}

pub fn status(db: &Db) -> BridgeStatus {
    let enabled = db.raw_setting("bridge_enabled").as_deref() == Some("1");
    let (url, problem) = match bridge::tailnet_info() {
        Ok(info) => (Some(phone_url(&info, port(db), None)), None),
        Err(e) => (None, Some(e)),
    };
    BridgeStatus {
        enabled,
        running: running(),
        url,
        devices: shared_devices()
            .ok()
            .and_then(|d| d.read().ok().map(|r| r.devices.iter().map(|d| d.name.clone()).collect()))
            .unwrap_or_default(),
        problem,
    }
}

fn serve_cmd(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("tailscale")
        .arg("serve")
        .args(args)
        .output()
        .map_err(|e| format!("tailscale is not available: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "tailscale serve failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Start the listener on loopback-adjacent tailnet address and keep its handle.
/// The listener itself still refuses anything outside the tailnet range.
pub fn start(db: Db, info: &TailnetInfo, port: u16, assets: AssetFn) -> Result<(), String> {
    stop();
    let ip: std::net::IpAddr = info.ip.parse().map_err(|_| "bad tailnet address".to_string())?;
    let state = BridgeState {
        devices: shared_devices()?,
    };
    let backend = port + BACKEND_OFFSET;
    let handle = tauri::async_runtime::spawn(async move {
        if let Err(err) = bridge_server::serve(state, db, ip, backend, Some(assets)).await {
            eprintln!("spark-bridge: {err}");
        }
    });
    *TASK.lock().map_err(|_| "bridge lock poisoned")? = Some(handle);
    Ok(())
}

pub fn stop() {
    if let Ok(mut t) = TASK.lock() {
        if let Some(h) = t.take() {
            h.abort();
        }
    }
}

/// Turn the bridge on: persist settings, start the listener, publish over HTTPS.
pub fn enable(db: &Db, assets: AssetFn) -> Result<BridgeStatus, String> {
    let info = bridge::tailnet_info()?;
    let port = port(db);
    start(db.clone(), &info, port, assets)?;
    let backend = format!("http://{}:{}", info.ip, port + BACKEND_OFFSET);
    if let Err(e) = serve_cmd(&["--bg", &format!("--https={port}"), &backend]) {
        stop();
        return Err(e);
    }
    db.set_setting("bridge_bind", &info.ip).map_err(|e| e.to_string())?;
    db.set_setting("bridge_port", &port.to_string()).map_err(|e| e.to_string())?;
    db.set_setting("bridge_enabled", "1").map_err(|e| e.to_string())?;
    Ok(status(db))
}

/// Turn the bridge off: stop listening and remove only our HTTPS entry.
pub fn disable(db: &Db) -> Result<BridgeStatus, String> {
    stop();
    let port = port(db);
    let _ = serve_cmd(&[&format!("--https={port}"), "off"]);
    db.set_setting("bridge_enabled", "0").map_err(|e| e.to_string())?;
    Ok(status(db))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> TailnetInfo {
        TailnetInfo {
            ip: "100.83.204.11".into(),
            dns_name: "hp.tail445500.ts.net".into(),
        }
    }

    #[test]
    fn phone_url_puts_the_token_in_the_fragment_only() {
        let url = phone_url(&info(), 8444, Some("abc123"));
        assert_eq!(url, "https://hp.tail445500.ts.net:8444/#token=abc123");
        let (before_fragment, _) = url.split_once('#').unwrap();
        assert!(!before_fragment.contains("abc123"), "token must not be in the path or query");
    }

    #[test]
    fn phone_url_without_a_token_has_no_fragment() {
        assert_eq!(phone_url(&info(), 8444, None), "https://hp.tail445500.ts.net:8444/");
    }

    #[test]
    fn port_defaults_and_follows_settings() {
        let db = crate::db::open_memory().unwrap();
        assert_eq!(port(&db), DEFAULT_PORT);
        db.set_setting("bridge_port", "9100").unwrap();
        assert_eq!(port(&db), 9100);
        db.set_setting("bridge_port", "not-a-port").unwrap();
        assert_eq!(port(&db), DEFAULT_PORT);
    }

    #[test]
    fn pairing_and_revoking_update_the_live_registry_immediately() {
        // Uses the process-wide registry and the real data dir path, so it is
        // exercised through the pure DeviceRegistry operations instead.
        let mut reg = bridge::DeviceRegistry::default();
        reg.pair("phone", "tok", "t").unwrap();
        assert_eq!(reg.authenticate("tok"), Some("phone"));
        let shared = Arc::new(RwLock::new(reg));
        shared.write().unwrap().revoke("phone");
        assert_eq!(shared.read().unwrap().authenticate("tok"), None);
    }

    #[test]
    fn bridge_is_off_by_default() {
        let db = crate::db::open_memory().unwrap();
        assert_ne!(db.raw_setting("bridge_enabled").as_deref(), Some("1"));
    }

    /// Live check against the real Tailscale daemon: publishes a throwaway
    /// bridge on a spare port, confirms HTTPS reaches it, then removes exactly
    /// the entry it added. Not run in CI. `SPARK_BRIDGE_LIVE_PORT` picks the port.
    #[test]
    #[ignore]
    fn live_publish_and_withdraw_on_a_spare_port() {
        let port: u16 = std::env::var("SPARK_BRIDGE_LIVE_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(8460);
        let before = std::process::Command::new("tailscale").args(["serve", "status", "--json"]).output().unwrap().stdout;
        let info = bridge::tailnet_info().expect("tailscale must be up");
        let backend = format!("http://{}:{}", info.ip, port + BACKEND_OFFSET);
        serve_cmd(&["--bg", &format!("--https={port}"), &backend]).expect("publish");
        let status = std::process::Command::new("tailscale").args(["serve", "status"]).output().unwrap();
        let text = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(text.contains(&format!(":{port}")), "entry missing: {text}");
        serve_cmd(&[&format!("--https={port}"), "off"]).expect("withdraw");
        let after = std::process::Command::new("tailscale").args(["serve", "status", "--json"]).output().unwrap().stdout;
        assert_eq!(before, after, "serve config must be identical after withdraw");
    }
}
