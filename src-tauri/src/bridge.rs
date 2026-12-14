//! Tailscale web bridge: a small HTTP surface so Spark's UI can run in a
//! browser on a paired tailnet device (iPad, phone).
//!
//! Security model, enforced here and tested below:
//! - Binds only to an address inside the Tailscale CGNAT range (100.64.0.0/10)
//!   or IPv6 `fd7a:115c:a1e0::/48`. Never 0.0.0.0 or a LAN address.
//! - Every request except `GET /api/health` needs `Authorization: Bearer <token>`.
//!   Tokens are random, shown once at pairing, and stored only as SHA-256 hashes.
//!   Comparison is constant-time.
//! - Request bodies are capped; unknown routes are 404, not forwarded anywhere.
//! - The bridge never reads or writes API keys. Provider keys stay on the PC.
//!
//! The bridge calls `Db` methods directly rather than the Tauri command
//! wrappers, because Tauri's `State` cannot be constructed outside its runtime.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

/// Tailscale's IPv4 CGNAT range, 100.64.0.0/10.
pub fn is_tailnet_ipv4(addr: Ipv4Addr) -> bool {
    let o = addr.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

/// Tailscale's IPv6 ULA prefix, fd7a:115c:a1e0::/48.
pub fn is_tailnet_ipv6(addr: Ipv6Addr) -> bool {
    let s = addr.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

/// True only for addresses inside the tailnet. Wildcards, loopback, and LAN
/// addresses are all refused.
pub fn is_allowed_bind(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => is_tailnet_ipv4(v4),
        IpAddr::V6(v6) => is_tailnet_ipv6(v6),
    }
}

/// SHA-256 hex of a token. Only hashes are stored, so a leaked file does not
/// reveal a usable credential.
pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex::encode(h.finalize())
}

/// Constant-time equality for two hex digests of the same length.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// One paired device. `token_hash` is the only credential material on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub name: String,
    pub token_hash: String,
    pub created_at: String,
}

/// Registry of paired devices. Persisted as JSON with 0600 permissions.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DeviceRegistry {
    pub devices: Vec<PairedDevice>,
}

impl DeviceRegistry {
    /// Returns the matching device name if the presented token is paired.
    pub fn authenticate(&self, presented_token: &str) -> Option<&str> {
        let presented = hash_token(presented_token);
        self.devices
            .iter()
            .find(|d| constant_time_eq(&d.token_hash, &presented))
            .map(|d| d.name.as_str())
    }

    /// Pair a new device, returning its one-time token. The token itself is
    /// never stored.
    pub fn pair(&mut self, name: &str, token: &str, created_at: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err("device name must be 1-64 characters".into());
        }
        if self.devices.iter().any(|d| d.name == name) {
            return Err(format!("a device named {name} is already paired"));
        }
        self.devices.push(PairedDevice {
            name: name.to_string(),
            token_hash: hash_token(token),
            created_at: created_at.to_string(),
        });
        Ok(())
    }

    /// Revoke a device by name. Returns whether anything was removed.
    pub fn revoke(&mut self, name: &str) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.name != name);
        self.devices.len() != before
    }
}

/// Maximum accepted request body, in bytes. Notes are text; 256 KiB is far
/// above any real capture and keeps a bad client from exhausting memory.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// Where the device registry lives, alongside the database.
pub fn registry_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("spark").join("bridge-devices.json"))
}

/// Read the paired-device registry. A missing file is an empty registry
/// (nobody is paired yet). A malformed file is an error: the bridge must not
/// start with a registry it cannot trust.
pub fn load_registry() -> Result<DeviceRegistry, String> {
    let path = registry_path().ok_or("cannot locate the Spark data directory")?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| format!("device registry is malformed: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DeviceRegistry::default()),
        Err(e) => Err(format!("cannot read device registry: {e}")),
    }
}

/// Write the registry with owner-only permissions. Written to a temp file and
/// renamed so a crash cannot leave a half-written credential file.
pub fn save_registry(reg: &DeviceRegistry) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = registry_path().ok_or("cannot locate the Spark data directory")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create data dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(reg).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot write device registry: {e}"))?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write device registry: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace device registry: {e}"))
}

/// 256 bits from the OS random source, hex-encoded.
pub fn new_token() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("OS randomness unavailable: {e}"))?;
    Ok(hex::encode(bytes))
}

/// This machine's tailnet identity, read from the local Tailscale daemon.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TailnetInfo {
    /// A tailnet IPv4 address to bind to.
    pub ip: String,
    /// The MagicDNS name phones use, without the trailing dot.
    pub dns_name: String,
}

/// Parse `tailscale status --json`. Only an address inside the tailnet range is
/// accepted as the bind address, so a malformed or hostile status document can
/// never widen where the bridge listens.
pub fn parse_tailnet_info(json: &str) -> Result<TailnetInfo, String> {
    let doc: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("unreadable tailscale status: {e}"))?;
    let me = doc.get("Self").ok_or("tailscale status has no Self entry")?;
    let dns_name = me
        .get("DNSName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty())
        .ok_or("tailscale did not report this machine's DNS name")?;
    let ip = me
        .get("TailscaleIPs")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter_map(|s| s.parse::<std::net::Ipv4Addr>().ok())
        .find(|ip| is_tailnet_ipv4(*ip))
        .ok_or("tailscale reported no tailnet IPv4 address")?;
    Ok(TailnetInfo { ip: ip.to_string(), dns_name })
}

/// Ask the local Tailscale daemon who this machine is on the tailnet.
pub fn tailnet_info() -> Result<TailnetInfo, String> {
    let out = std::process::Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .map_err(|e| format!("tailscale is not available: {e}"))?;
    if !out.status.success() {
        return Err("tailscale is not running or not logged in".into());
    }
    parse_tailnet_info(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_only_inside_the_tailnet() {
        assert!(is_allowed_bind("100.83.204.11".parse().unwrap()));
        assert!(is_allowed_bind("100.64.0.1".parse().unwrap()));
        assert!(is_allowed_bind("100.127.255.254".parse().unwrap()));
        assert!(is_allowed_bind(
            "fd7a:115c:a1e0::1730:cc0c".parse().unwrap()
        ));
    }

    #[test]
    fn refuses_wildcards_loopback_and_lan() {
        for addr in [
            "0.0.0.0",
            "127.0.0.1",
            "192.168.50.148",
            "10.0.0.5",
            "100.63.255.255",
            "100.128.0.0",
            "::",
            "::1",
            "2001:db8::1",
        ] {
            assert!(
                !is_allowed_bind(addr.parse().unwrap()),
                "{addr} must be refused"
            );
        }
    }

    #[test]
    fn tokens_are_stored_as_hashes_only() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "secret-token-value", "2026-12-14")
            .unwrap();
        let json = serde_json::to_string(&reg).unwrap();
        assert!(!json.contains("secret-token-value"));
        assert_eq!(reg.devices[0].token_hash, hash_token("secret-token-value"));
    }

    #[test]
    fn authenticates_only_the_paired_token() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "good-token", "2026-12-14").unwrap();
        assert_eq!(reg.authenticate("good-token"), Some("ipad"));
        assert_eq!(reg.authenticate("good-tokeN"), None);
        assert_eq!(reg.authenticate(""), None);
        assert_eq!(reg.authenticate("good-token "), None);
    }

    #[test]
    fn revoked_device_loses_access() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "tok", "2026-12-14").unwrap();
        assert!(reg.revoke("ipad"));
        assert_eq!(reg.authenticate("tok"), None);
        assert!(!reg.revoke("ipad"));
    }

    #[test]
    fn rejects_duplicate_and_bad_device_names() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "a", "t").unwrap();
        assert!(reg.pair("ipad", "b", "t").is_err());
        assert!(reg.pair("   ", "c", "t").is_err());
        assert!(reg.pair(&"x".repeat(65), "d", "t").is_err());
    }

    #[test]
    fn constant_time_eq_is_exact() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
    }

    #[test]
    fn parses_tailnet_identity_from_status_json() {
        let json = r#"{"Self":{"DNSName":"hp.tail445500.ts.net.","TailscaleIPs":["fd7a:115c:a1e0::1730:cc0c","100.83.204.11"]}}"#;
        let info = parse_tailnet_info(json).unwrap();
        assert_eq!(info.ip, "100.83.204.11");
        assert_eq!(info.dns_name, "hp.tail445500.ts.net");
    }

    #[test]
    fn refuses_a_non_tailnet_address_even_if_tailscale_claims_it() {
        let json = r#"{"Self":{"DNSName":"x.ts.net.","TailscaleIPs":["192.168.1.5","0.0.0.0"]}}"#;
        assert!(parse_tailnet_info(json).is_err());
    }

    #[test]
    fn rejects_incomplete_or_garbage_status() {
        assert!(parse_tailnet_info("not json").is_err());
        assert!(parse_tailnet_info("{}").is_err());
        assert!(parse_tailnet_info(r#"{"Self":{"TailscaleIPs":["100.1.1.1"]}}"#).is_err());
    }
}
