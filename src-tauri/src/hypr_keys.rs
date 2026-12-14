//! Native Hyprland/Omarchy shortcut management.
//!
//! Edits only Spark-tagged lines in `~/.config/hypr/bindings.lua`. The caller
//! owns module registration and UI/CLI wiring. Runtime operations require a
//! live Hyprland instance and a safe, user-owned Omarchy bindings file.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn owner_uid() -> u32 {
    unsafe { libc::getuid() }
}
const MARKER_PREFIX: &str = "-- spark-";

/// Which half of a chord fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Press,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    QuickCapture,
    DictationHold,
    DictationToggle,
}

impl Action {
    fn parse(id: &str) -> Result<Self, String> {
        match id {
            "quick-capture" => Ok(Self::QuickCapture),
            "dictation-hold" => Ok(Self::DictationHold),
            "dictation-toggle" => Ok(Self::DictationToggle),
            _ => Err(format!("unsupported Spark shortcut action: {id}")),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::QuickCapture => "quick-capture",
            Self::DictationHold => "dictation-hold",
            Self::DictationToggle => "dictation-toggle",
        }
    }

    /// Description of the press half. Hyprland shows it in `hyprctl binds`.
    pub fn press_description(self) -> &'static str {
        match self {
            Self::QuickCapture => "Spark quick capture",
            Self::DictationHold => "Spark dictation hold",
            Self::DictationToggle => "Spark dictation toggle",
        }
    }

    /// Description of the release half (hold-to-talk only).
    pub fn release_description(self) -> &'static str {
        match self {
            Self::DictationHold => "Spark dictation hold release",
            _ => self.press_description(),
        }
    }

    /// The CLI command Hyprland runs for this action and edge.
    pub fn command(self, spark_path: &str, edge: Edge) -> String {
        match (self, edge) {
            (Self::QuickCapture, _) => {
                format!("{spark_path} --shortcut quick-capture press")
            }
            (Self::DictationHold, Edge::Press) => {
                format!("{spark_path} --shortcut dictation-hold press")
            }
            (Self::DictationHold, Edge::Release) => {
                format!("{spark_path} --shortcut dictation-hold release")
            }
            (Self::DictationToggle, _) => {
                format!("{spark_path} --shortcut dictation-toggle toggle")
            }
        }
    }
}

fn home() -> Result<PathBuf, String> {
    let raw = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let path = PathBuf::from(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("HOME must be an absolute path without parent traversal".into());
    }
    let canonical = fs::canonicalize(&path).map_err(|e| format!("cannot resolve HOME: {e}"))?;
    if !canonical
        .to_string_lossy()
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
    {
        return Err(
            "HOME path contains characters unsafe for generated Omarchy Lua/shell commands".into(),
        );
    }
    let meta = fs::metadata(&canonical).map_err(|e| format!("cannot inspect HOME: {e}"))?;
    if meta.uid() != owner_uid() || !meta.is_dir() {
        return Err("HOME is not a directory owned by the current user".into());
    }
    Ok(canonical)
}

fn config_path() -> Result<PathBuf, String> {
    let path = home()?.join(".config/hypr/bindings.lua");
    let parent = path.parent().ok_or("invalid Hyprland config path")?;
    let canonical_parent = fs::canonicalize(parent)
        .map_err(|e| format!("cannot resolve Hyprland config directory: {e}"))?;
    if canonical_parent != parent {
        return Err("Hyprland config directory must not be a symlink".into());
    }
    let meta =
        fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect bindings.lua: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != owner_uid() {
        return Err(
            "bindings.lua must be a regular, current-user-owned file (not a symlink)".into(),
        );
    }
    Ok(path)
}

fn spark_executable() -> Result<PathBuf, String> {
    let path = home()?.join(".local/bin/spark");
    let meta =
        fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect Spark executable: {e}"))?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.uid() != owner_uid()
        || meta.mode() & 0o111 == 0
    {
        return Err(
            "~/.local/bin/spark must be a user-owned executable regular file, not a symlink".into(),
        );
    }
    Ok(path)
}

/// The live Hyprland instance signature.
///
/// Prefer the inherited env var. A GUI started outside the compositor's
/// environment may not have it, so fall back to the single instance directory
/// under `$XDG_RUNTIME_DIR/hypr/`. Returns `None` if there is not exactly one
/// live instance, rather than guessing between several.
fn instance_signature() -> Option<String> {
    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        let sig = sig.to_string_lossy().into_owned();
        if !sig.is_empty() {
            return Some(sig);
        }
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let mut found = fs::read_dir(PathBuf::from(runtime).join("hypr"))
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned());
    let first = found.next()?;
    if found.next().is_some() {
        return None;
    }
    Some(first)
}

/// `hyprctl` with the instance pinned explicitly, so it never depends on the
/// GUI's inherited environment.
fn hyprctl() -> Option<Command> {
    let sig = instance_signature()?;
    let mut cmd = Command::new("hyprctl");
    cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    Some(cmd)
}

fn hyprland_live() -> bool {
    hyprctl()
        .map(|mut cmd| {
            cmd.args(["version"])
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .unwrap_or(false)
}

/// Whether the current session supports native Hyprland binding management.
pub fn available() -> bool {
    hyprland_live() && config_path().is_ok() && spark_executable().is_ok()
}

/// The non-modifier half of a chord.
///
/// A keysym chord (`SUPER+ALT+I`) resolves against the active keyboard layout.
/// A keycode chord (`code:91`) resolves against the physical key, so it keeps
/// working across layouts and NumLock states — which is what the operator's
/// numpad period / slash / Delete key needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChordKey {
    Keysym(String),
    Keycode(u32),
}

/// A canonical Hyprland chord: optional modifiers plus exactly one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    pub mods: Vec<String>,
    pub key: ChordKey,
}

impl Chord {
    /// The Hyprland modifier bitmask for this chord.
    pub fn mask(&self) -> u32 {
        let mut mask = 0;
        for m in &self.mods {
            mask |= match m.as_str() {
                "SHIFT" => 1,
                "CTRL" => 4,
                "ALT" => 8,
                "SUPER" => 64,
                _ => 0,
            };
        }
        mask
    }

    /// Canonical display form, e.g. `SUPER+ALT+I` or `code:91`.
    pub fn display(&self) -> String {
        let mut parts = self.mods.clone();
        match &self.key {
            ChordKey::Keysym(sym) => parts.push(sym.clone()),
            ChordKey::Keycode(code) => parts.push(format!("code:{code}")),
        }
        parts.join("+")
    }

    /// The keysym portion of a live bind row, if it has one.
    #[allow(dead_code)]
    fn keysym_of(&self) -> Option<&str> {
        match &self.key {
            ChordKey::Keysym(sym) => Some(sym.as_str()),
            ChordKey::Keycode(_) => None,
        }
    }
}
/// Two chords conflict when they would fire on the same physical press.
/// Keysym and keycode chords never conflict: they are different key spaces.
pub fn chords_conflict(a: &Chord, b: &Chord) -> bool {
    if a.mask() != b.mask() {
        return false;
    }
    match (&a.key, &b.key) {
        (ChordKey::Keysym(x), ChordKey::Keysym(y)) => x.eq_ignore_ascii_case(y),
        (ChordKey::Keycode(x), ChordKey::Keycode(y)) => x == y,
        _ => false,
    }
}

/// DOM `KeyboardEvent.code` values that map to a physical xkb keycode.
///
/// Keycodes are the only layout-independent way to address the numpad block:
/// `NumpadDecimal` is the period / slash / Delete key the operator asked for,
/// and its keysym flips between `KP_Delete` and `KP_Decimal` with NumLock.
/// Letters, digits and function keys use keysyms instead, because those read
/// better in the Settings UI and match Omarchy's own conventions.
fn dom_code_keycode(code: &str) -> Option<u32> {
    Some(match code {
        // Numpad block (xkb keycodes from keycodes/evdev).
        "Numpad0" => 90,
        "Numpad1" => 87,
        "Numpad2" => 88,
        "Numpad3" => 89,
        "Numpad4" => 83,
        "Numpad5" => 84,
        "Numpad6" => 85,
        "Numpad7" => 79,
        "Numpad8" => 80,
        "Numpad9" => 81,
        "NumpadDecimal" => 91,
        "NumpadDivide" => 106,
        "NumpadSubtract" => 82,
        "NumpadMultiply" => 63,
        "NumpadEnter" => 104,
        "NumpadEqual" => 125,
        _ => return None,
    })
}

/// DOM `KeyboardEvent.code` values that map to a Hyprland keysym.
fn dom_code_keysym(code: &str) -> Option<&'static str> {
    Some(match code {
        "Space" => "space",
        "Escape" => "escape",
        "Tab" => "tab",
        "CapsLock" => "caps_lock",
        "Backspace" => "backspace",
        "Enter" => "return",
        "Home" => "home",
        "PageUp" => "page_up",
        "PageDown" => "page_down",
        "End" => "end",
        "Insert" => "insert",
        "Delete" => "delete",
        "ArrowLeft" => "left",
        "ArrowUp" => "up",
        "ArrowRight" => "right",
        "ArrowDown" => "down",
        "Minus" => "minus",
        "Equal" => "equal",
        "BracketLeft" => "bracketleft",
        "BracketRight" => "bracketright",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        "Backquote" => "grave",
        "F1" => "F1",
        "F2" => "F2",
        "F3" => "F3",
        "F4" => "F4",
        "F5" => "F5",
        "F6" => "F6",
        "F7" => "F7",
        "F8" => "F8",
        "F9" => "F9",
        "F10" => "F10",
        "F11" => "F11",
        "F12" => "F12",
        _ => return None,
    })
}

/// DOM `KeyboardEvent.code` -> a chord string Spark can assign.
///
/// Numpad keys become `code:<n>` (physical, NumLock-independent); everything
/// else becomes a keysym.
pub fn dom_code_to_chord(code: &str) -> Result<String, String> {
    if code.is_empty() || code.len() > 32 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("unrecognized key".into());
    }
    if let Some(keycode) = dom_code_keycode(code) {
        return Ok(format!("code:{keycode}"));
    }
    if let Some(keysym) = dom_code_keysym(code) {
        return Ok(keysym.to_string());
    }
    if let Some(letter) = code.strip_prefix("Key") {
        if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
            return Ok(letter.to_ascii_uppercase());
        }
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() {
            return Ok(digit.to_string());
        }
    }
    Err("unrecognized key".into())
}

/// A human-readable name for a keycode, used in the Settings UI.
pub fn keycode_name(keycode: u32) -> String {
    match keycode {
        90 => "Numpad 0".into(),
        87 => "Numpad 1".into(),
        88 => "Numpad 2".into(),
        89 => "Numpad 3".into(),
        83 => "Numpad 4".into(),
        84 => "Numpad 5".into(),
        85 => "Numpad 6".into(),
        79 => "Numpad 7".into(),
        80 => "Numpad 8".into(),
        81 => "Numpad 9".into(),
        91 => "Numpad . (Decimal / Slash / Delete)".into(),
        106 => "Numpad / (Divide)".into(),
        82 => "Numpad - (Subtract)".into(),
        63 => "Numpad * (Multiply)".into(),
        104 => "Numpad Enter".into(),
        125 => "Numpad = (Equal)".into(),
        75 => "F9".into(),
        76 => "F10".into(),
        95 => "F11".into(),
        96 => "F12".into(),
        other => format!("key {other}"),
    }
}

/// Parse and canonicalise a chord.
///
/// Accepts `SUPER+ALT+I` (keysym) and `code:91` / `SUPER+code:91` (physical
/// keycode). Keycode chords may omit modifiers; keysym chords may not, so a
/// bare letter can never shadow an application shortcut.
fn canonical_chord(chord: &str) -> Result<Chord, String> {
    if chord.is_empty() || chord.len() > 80 || !chord.is_ascii() {
        return Err("chord must be non-empty ASCII, at most 80 bytes".into());
    }
    let mut mods = BTreeSet::new();
    let mut key: Option<ChordKey> = None;
    for raw in chord.split('+') {
        let trimmed = raw.trim_matches(' ');
        if trimmed.is_empty() {
            return Err("chord has an empty component".into());
        }
        if trimmed != raw {
            // Only surrounding spaces are tolerated; a newline or tab means
            // the caller passed something that is not a chord.
            return Err(format!("invalid chord token: {raw:?}"));
        }
        let token = trimmed.to_ascii_uppercase();
        if token == "CODE" {
            return Err("invalid chord: 'code' must be written as code:<number>".into());
        }
        if let Some(number) = token.strip_prefix("CODE:") {
            if key.is_some() {
                return Err("chord must contain exactly one non-modifier key".into());
            }
            let code: u32 = number
                .parse()
                .map_err(|_| format!("invalid keycode: {trimmed}"))?;
            if !(8..=255).contains(&code) {
                return Err(format!("keycode out of range: {code}"));
            }
            key = Some(ChordKey::Keycode(code));
            continue;
        }
        if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("invalid chord token: {raw}"));
        }
        match token.as_str() {
            "SUPER" | "CTRL" | "ALT" | "SHIFT" => {
                if !mods.insert(token.clone()) {
                    return Err(format!("duplicate modifier: {token}"));
                }
            }
            _ if key.is_none() => key = Some(ChordKey::Keysym(token)),
            _ => return Err("chord must contain exactly one non-modifier key".into()),
        }
    }
    let key = key.ok_or("chord is missing its key")?;
    let canonical_mods: Vec<String> = ["SUPER", "CTRL", "ALT", "SHIFT"]
        .into_iter()
        .filter(|m| mods.contains(*m))
        .map(str::to_string)
        .collect();
    if canonical_mods.is_empty() && matches!(key, ChordKey::Keysym(_)) {
        return Err("at least one modifier is required".into());
    }
    Ok(Chord {
        mods: canonical_mods,
        key,
    })
}

/// Decode a live `hyprctl binds -j` row into its canonical chord.
fn chord_from_bind(row: &Value) -> Option<Chord> {
    let mask = row.get("modmask")?.as_u64()?;
    if mask & !77 != 0 {
        return None;
    }
    let mods: Vec<String> = [(64, "SUPER"), (4, "CTRL"), (8, "ALT"), (1, "SHIFT")]
        .into_iter()
        .filter_map(|(bit, name)| (mask & bit != 0).then_some(name.to_string()))
        .collect();
    let keycode = row.get("keycode").and_then(Value::as_u64).unwrap_or(0);
    let key = row.get("key").and_then(Value::as_str).unwrap_or("");
    let key = if !key.is_empty() {
        ChordKey::Keysym(key.to_string())
    } else if keycode > 0 {
        ChordKey::Keycode(keycode as u32)
    } else {
        return None;
    };
    Some(Chord { mods, key })
}

fn live_binds() -> Result<Vec<Value>, String> {
    if !hyprland_live() {
        return Err("Hyprland is not available in this session".into());
    }
    let output = hyprctl()
        .ok_or("could not find the live Hyprland instance")?
        .args(["binds", "-j"])
        .output()
        .map_err(|e| format!("could not query Hyprland binds: {e}"))?;
    if !output.status.success() {
        return Err("hyprctl binds -j failed".into());
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("invalid Hyprland binds JSON: {e}"))
}

/// One bound shortcut as the Settings UI reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShortcutBinding {
    pub action: String,
    pub trigger: String,
}

/// Return active Spark action IDs and their canonical live chords.
pub fn status() -> Result<Vec<(String, String)>, String> {
    let rows = live_binds()?;
    let mut result = Vec::new();
    for action in [
        Action::QuickCapture,
        Action::DictationHold,
        Action::DictationToggle,
    ] {
        let press_label = action.press_description();
        let release_label = action.release_description();
        let matches: Vec<&Value> = rows
            .iter()
            .filter(|r| {
                let desc = r.get("description").and_then(Value::as_str).unwrap_or("");
                (desc == press_label || desc == release_label)
                    && r.get("submap").and_then(Value::as_str) == Some("")
            })
            .collect();
        let chosen = match action {
            Action::DictationHold => {
                // Both halves must exist and resolve to the same chord.
                let press = matches
                    .iter()
                    .find(|r| r.get("description").and_then(Value::as_str) == Some(press_label));
                let release = matches
                    .iter()
                    .find(|r| r.get("description").and_then(Value::as_str) == Some(release_label));
                match (press, release) {
                    (Some(p), Some(r)) if chord_from_bind(p) == chord_from_bind(r) => Some(*p),
                    _ => None,
                }
            }
            _ => matches
                .iter()
                .find(|r| r.get("description").and_then(Value::as_str) == Some(press_label))
                .copied(),
        };
        if let Some(row) = chosen {
            if let Some(chord) = chord_from_bind(row) {
                result.push((action.id().to_string(), chord.display()));
            }
        }
    }
    Ok(result)
}

fn owned_line(line: &str, id: &str) -> bool {
    line.trim_end().ends_with(&format!("{MARKER_PREFIX}{id}"))
}

/// Quote a value for a Lua double-quoted string.
fn lua_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// POSIX single-quote one shell word: `'` becomes `'\''`.
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn lua_line(action: Action, chord: &Chord, spark_path: &str) -> String {
    // `o.bind` passes the dispatcher string to `hl.dsp.exec_cmd` verbatim; it
    // does NOT evaluate Lua. So the Lua string must hold the final shell line
    // directly. The path is POSIX-single-quoted inside the shell line, then the
    // whole line is Lua-escaped once.
    let command = |edge: Edge| lua_quote(&action.command(&shell_single_quote(spark_path), edge));

    let quoted_chord = lua_quote(&chord.display().replace('+', " + "));
    match action {
        Action::DictationHold => format!(
            "o.bind_hold(\"{quoted_chord}\", \"{}\", \"{}\", \"{}\", \"{}\") {MARKER_PREFIX}{}",
            lua_quote(action.press_description()),
            command(Edge::Press),
            lua_quote(action.release_description()),
            command(Edge::Release),
            action.id()
        ),
        _ => format!(
            "o.bind(\"{quoted_chord}\", \"{}\", \"{}\") {MARKER_PREFIX}{}",
            lua_quote(action.press_description()),
            command(Edge::Press),
            action.id()
        ),
    }
}

fn parse_owned_lines(text: &str, action: Action) -> Result<Vec<usize>, String> {
    let spark_path = home()?
        .join(".local/bin/spark")
        .to_string_lossy()
        .into_owned();
    let mut found = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if owned_line(line, action.id()) {
            // scripts/install-hotkey.sh writes a Quick Capture bind with the
            // same marker but its own command (`<spark> --capture`, any path).
            // It is still Spark's line, so Settings may replace it.
            let installer_line = action == Action::QuickCapture
                && line.contains("o.bind(")
                && line.contains(" --capture");
            let command_ok = installer_line
                || line.contains(&spark_path)
                && match action {
                    Action::QuickCapture => line.contains("--shortcut quick-capture press"),
                    Action::DictationHold => {
                        line.contains("--shortcut dictation-hold press")
                            && line.contains("--shortcut dictation-hold release")
                    }
                    Action::DictationToggle => line.contains("--shortcut dictation-toggle toggle"),
                };
            if !(line.contains("o.bind(") || line.contains("o.bind_hold(")) || !command_ok {
                return Err(format!(
                    "refusing to modify unrecognized Spark-owned line {}",
                    i + 1
                ));
            }
            found.push(i);
        }
    }
    if found.len() > 1 {
        return Err(format!(
            "multiple Spark-owned lines found for {}",
            action.id()
        ));
    }
    Ok(found)
}

/// Reject a chord that some other live bind already owns.
fn check_collision(rows: &[Value], chord: &Chord, action: Action) -> Result<(), String> {
    for row in rows {
        if row.get("submap").and_then(Value::as_str) != Some("") {
            continue;
        }
        let Some(existing) = chord_from_bind(row) else {
            continue;
        };
        if !chords_conflict(chord, &existing) {
            continue;
        }
        // The action's own current binding is not a conflict with itself.
        let desc = row.get("description").and_then(Value::as_str).unwrap_or("");
        if desc == action.press_description() || desc == action.release_description() {
            continue;
        }
        let label = if desc.is_empty() {
            "(unlabeled binding)"
        } else {
            desc
        };
        return Err(format!("chord is already bound in Hyprland: {label}"));
    }
    Ok(())
}

fn atomic_replace(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = path.parent().ok_or("invalid config path")?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = parent.join(format!(
        ".bindings.lua.spark-{}-{nonce}.tmp",
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode & 0o777)
        .open(&temp)
        .map_err(|e| format!("cannot create temporary bindings file: {e}"))?;
    let result = (|| {
        file.write_all(bytes)
            .map_err(|e| format!("cannot write temporary bindings file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("cannot sync temporary bindings file: {e}"))?;
        fs::rename(&temp, path)
            .map_err(|e| format!("cannot atomically replace bindings.lua: {e}"))?;
        if let Ok(dir) = OpenOptions::new().read(true).open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Assign an allowlisted Spark action to a modifier+key chord.
///
/// Config replacement is atomic; a failed reload/live verification restores
/// the exact original file and attempts to reload that restored version.
pub fn assign(action_id: &str, chord: &str) -> Result<String, String> {
    let action = Action::parse(action_id)?;
    let canonical = canonical_chord(chord)?;
    let path = config_path()?;
    let spark = spark_executable()?;
    let rows = live_binds()?;
    check_collision(&rows, &canonical, action)?;

    let old_meta = fs::metadata(&path).map_err(|e| format!("cannot inspect bindings.lua: {e}"))?;
    let old_bytes = fs::read(&path).map_err(|e| format!("cannot read bindings.lua: {e}"))?;
    let old_text =
        String::from_utf8(old_bytes.clone()).map_err(|_| "bindings.lua is not valid UTF-8")?;
    let owned = parse_owned_lines(&old_text, action)?;
    let owned_set: BTreeSet<usize> = owned.into_iter().collect();
    let mut lines: Vec<String> = old_text
        .lines()
        .map(str::to_string)
        .enumerate()
        .filter_map(|(i, line)| (!owned_set.contains(&i)).then_some(line))
        .collect();
    let spark_string = spark.to_string_lossy();
    lines.push(lua_line(action, &canonical, &spark_string));
    let mut new_text = lines.join("\n");
    new_text.push('\n');
    if new_text.as_bytes() == old_bytes {
        return Ok(format!(
            "{} already assigned to {}",
            action.id(),
            canonical.display()
        ));
    }

    atomic_replace(&path, new_text.as_bytes(), old_meta.mode())?;
    let reload = reload_hyprland();
    let verified = reload && verify_live(action, &canonical).unwrap_or(false);
    if !verified {
        let rollback = atomic_replace(&path, &old_bytes, old_meta.mode());
        let rollback_reload = reload_hyprland();
        return Err(match (rollback, rollback_reload) {
            (Ok(()), true) => "Hyprland did not verify the new binding; original bindings.lua restored and reloaded".into(),
            (Ok(()), false) => "Hyprland did not verify the new binding; original file restored, but rollback reload failed".into(),
            (Err(e), _) => format!("Hyprland did not verify the new binding; ROLLBACK FAILED: {e}"),
        });
    }
    Ok(format!(
        "Assigned {} to {}",
        action.id(),
        canonical.display()
    ))
}

/// Remove Spark's own binding for an action, leaving every other line intact.
pub fn remove(action_id: &str) -> Result<String, String> {
    let action = Action::parse(action_id)?;
    let path = config_path()?;
    let old_meta = fs::metadata(&path).map_err(|e| format!("cannot inspect bindings.lua: {e}"))?;
    let old_bytes = fs::read(&path).map_err(|e| format!("cannot read bindings.lua: {e}"))?;
    let old_text =
        String::from_utf8(old_bytes.clone()).map_err(|_| "bindings.lua is not valid UTF-8")?;
    let owned = parse_owned_lines(&old_text, action)?;
    if owned.is_empty() {
        return Ok(format!("{} has no Spark binding", action.id()));
    }
    let owned_set: BTreeSet<usize> = owned.into_iter().collect();
    let lines: Vec<String> = old_text
        .lines()
        .map(str::to_string)
        .enumerate()
        .filter_map(|(i, line)| (!owned_set.contains(&i)).then_some(line))
        .collect();
    let mut new_text = lines.join("\n");
    new_text.push('\n');
    atomic_replace(&path, new_text.as_bytes(), old_meta.mode())?;
    if !reload_hyprland() {
        let rollback = atomic_replace(&path, &old_bytes, old_meta.mode());
        let rollback_reload = reload_hyprland();
        return Err(match (rollback, rollback_reload) {
            (Ok(()), true) => {
                "Hyprland did not reload; original bindings.lua restored and reloaded".into()
            }
            (Ok(()), false) => {
                "Hyprland did not reload; original file restored, but rollback reload failed".into()
            }
            (Err(e), _) => format!("Hyprland did not reload; ROLLBACK FAILED: {e}"),
        });
    }
    Ok(format!("Removed {} from Hyprland", action.id()))
}

/// Reload Hyprland's config without touching monitor state.
fn reload_hyprland() -> bool {
    hyprctl()
        .map(|mut cmd| {
            cmd.args(["reload", "config-only"])
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .unwrap_or(false)
}

/// Confirm the compositor really owns the requested binding now.
fn verify_live(action: Action, chord: &Chord) -> Result<bool, String> {
    let rows = live_binds()?;
    let matching: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            let desc = r.get("description").and_then(Value::as_str).unwrap_or("");
            let owns = desc == action.press_description() || desc == action.release_description();
            owns && r.get("submap").and_then(Value::as_str) == Some("")
                && chord_from_bind(r).as_ref() == Some(chord)
        })
        .collect();
    Ok(match action {
        Action::DictationHold => {
            matching.iter().any(|r| {
                r.get("description").and_then(Value::as_str) == Some(action.press_description())
            }) && matching.iter().any(|r| {
                r.get("description").and_then(Value::as_str) == Some(action.release_description())
            })
        }
        _ => matching.iter().any(|r| {
            r.get("description").and_then(Value::as_str) == Some(action.press_description())
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_normalization_and_masks() {
        let chord = canonical_chord("ALT+SUPER+i").unwrap();
        assert_eq!(chord.display(), "SUPER+ALT+I");
        assert_eq!(chord.mask(), 72);
        assert_eq!(chord.key, ChordKey::Keysym("I".into()));
        assert_eq!(canonical_chord("CTRL+SHIFT+K").unwrap().mask(), 5);
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_chords() {
        for chord in [
            "",
            "SUPER+I; exec evil",
            "SUPER+ALT",
            "SUPER+SUPER+I",
            "SUPER+I+J",
            "SUPER+../I",
            "SUPER+I\n",
            "code:",
            "code:abc",
            "code:0",
            "code:99999",
            "code:91+code:92",
            "SUPER+code:91+J",
        ] {
            assert!(canonical_chord(chord).is_err(), "accepted {chord:?}");
        }
    }

    #[test]
    fn action_allowlist_is_exact() {
        assert!(Action::parse("quick-capture").is_ok());
        assert!(Action::parse("dictation-hold").is_ok());
        assert!(Action::parse("dictation-toggle").is_ok());
        assert!(Action::parse("dictation").is_err());
    }

    #[test]
    fn host_bind_json_decodes_canonical_chord() {
        let row =
            serde_json::json!({"modmask":72,"key":"I","keycode":0,"release":false,"submap":""});
        let chord = chord_from_bind(&row).unwrap();
        assert_eq!(chord.display(), "SUPER+ALT+I");
        assert_eq!(chord.mask(), 72);
    }

    #[test]
    fn keycode_chords_need_no_modifier_and_are_layout_independent() {
        let chord = canonical_chord("code:91").unwrap();
        assert_eq!(chord.display(), "code:91");
        assert_eq!(chord.mask(), 0);
        assert_eq!(chord.key, ChordKey::Keycode(91));

        let with_mod = canonical_chord("super+code:91").unwrap();
        assert_eq!(with_mod.display(), "SUPER+code:91");
        assert_eq!(with_mod.mask(), 64);
    }

    #[test]
    fn keycode_bind_rows_decode_to_keycode_chords() {
        let row =
            serde_json::json!({"modmask":0,"key":"","keycode":91,"release":false,"submap":""});
        let chord = chord_from_bind(&row).unwrap();
        assert_eq!(chord.display(), "code:91");
        assert_eq!(chord.key, ChordKey::Keycode(91));
    }

    #[test]
    fn dom_code_maps_to_the_physical_key() {
        assert_eq!(dom_code_to_chord("NumpadDecimal").unwrap(), "code:91");
        assert_eq!(dom_code_to_chord("Numpad0").unwrap(), "code:90");
        assert_eq!(dom_code_to_chord("KeyI").unwrap(), "I");
        assert_eq!(dom_code_to_chord("Digit7").unwrap(), "7");
        assert_eq!(dom_code_to_chord("F9").unwrap(), "F9");
        assert!(dom_code_to_chord("NumpadEnter").is_ok());
        assert!(dom_code_to_chord("Unidentified").is_err());
        assert!(dom_code_to_chord("").is_err());
    }

    #[test]
    fn numpad_period_has_a_readable_name() {
        let name = keycode_name(91);
        assert!(name.contains("Numpad"), "{name}");
        assert!(name.contains('.'), "{name}");
    }

    #[test]
    fn the_install_script_line_can_be_replaced_from_settings() {
        let text = "o.bind(\"SUPER + ALT + I\", \"Spark quick capture\", \"'/opt/my spark/spark' --capture\") -- spark-quick-capture\n";
        assert_eq!(parse_owned_lines(text, Action::QuickCapture), Ok(vec![0]));
        // A line with the marker but a foreign command is still refused.
        let odd = "o.bind(\"SUPER + I\", \"x\", \"rm -rf ~\") -- spark-quick-capture\n";
        assert!(parse_owned_lines(odd, Action::QuickCapture).is_err());
    }

    #[test]
    fn owned_markers_are_action_specific() {
        assert!(owned_line(
            "o.bind(...) -- spark-quick-capture",
            "quick-capture"
        ));
        assert!(!owned_line(
            "o.bind(...) -- spark-quick-capture",
            "dictation-hold"
        ));
    }

    #[test]
    fn hold_uses_omarchy_native_press_release_helper() {
        let chord = canonical_chord("code:91").unwrap();
        let line = lua_line(Action::DictationHold, &chord, "/tmp/spark");
        assert!(line.contains("o.bind_hold"));
        assert!(line.contains("code:91"));
        assert!(line.contains("--shortcut dictation-hold press"));
        assert!(line.contains("--shortcut dictation-hold release"));
    }

    #[test]
    fn hold_press_and_release_have_distinct_descriptions() {
        let chord = canonical_chord("code:91").unwrap();
        let line = lua_line(Action::DictationHold, &chord, "/tmp/spark");
        assert!(line.contains("Spark dictation hold"));
        assert!(line.contains("Spark dictation hold release"));
    }

    #[test]
    fn lua_line_quotes_the_spark_path() {
        let chord = canonical_chord("SUPER+ALT+I").unwrap();
        let line = lua_line(Action::QuickCapture, &chord, "/home/o'brien/spark");
        // The dispatcher is a plain Lua string holding the final shell line.
        // The path is POSIX single-quoted, so the apostrophe is escaped as '\''.
        assert!(
            line.contains(r#"'/home/o'\\''brien/spark' --shortcut quick-capture press"#),
            "{line}"
        );
        assert!(!line.contains("o.shell_quote"), "{line}");
    }

    #[test]
    fn dictation_toggle_line_is_a_runnable_shell_command() {
        let chord = canonical_chord("code:91").unwrap();
        let line = lua_line(Action::DictationToggle, &chord, "/home/sikmindz/.local/bin/spark");
        // The Lua string must not contain a Lua call; the dispatcher is literal text.
        assert!(!line.contains("o.shell_quote"), "{line}");
        assert!(
            line.contains("'/home/sikmindz/.local/bin/spark' --shortcut dictation-toggle toggle"),
            "{line}"
        );
    }

    #[test]
    fn keycode_and_keysym_chords_do_not_collide() {
        let keysym = canonical_chord("SUPER+ALT+I").unwrap();
        let keycode = canonical_chord("SUPER+code:91").unwrap();
        assert!(!chords_conflict(&keysym, &keycode));
        assert!(chords_conflict(
            &keycode,
            &canonical_chord("SUPER+code:91").unwrap()
        ));
    }

    #[test]
    fn keycode_chords_do_not_need_a_modifier_but_keysym_chords_do() {
        assert!(canonical_chord("code:91").is_ok());
        assert!(canonical_chord("I").is_err());
    }
}
