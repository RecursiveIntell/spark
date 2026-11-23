//! Read the live Omarchy theme palette so Spark matches the desktop exactly.
//! Source of truth: ~/.local/state/omarchy/current/theme/colors.toml
use crate::models::ThemePalette;
use std::collections::HashMap;

pub fn default_palette() -> ThemePalette {
    ThemePalette {
        background: "#101315".into(),
        foreground: "#cacccc".into(),
        accent: "#798186".into(),
        highlight: "#de6145".into(),
        selection: "#343d41".into(),
        muted: "#4b4e55".into(),
        darker_background: "#0c0e10".into(),
        lighter_background: "#16191c".into(),
        bright_foreground: "#a5aeb4".into(),
        source: "builtin".into(),
    }
}

fn parse_colors_toml(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim().to_string();
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(k, v);
        }
    }
    map
}

pub fn read_omarchy() -> ThemePalette {
    let mut p = default_palette();
    let path = dirs::home_dir()
        .and_then(|h| {
        let p = h.join(".local/state/omarchy/current/theme/colors.toml");
        if p.is_file() { return Some(p); }
        // Omarchy >= 3 stores the live theme under ~/.config/omarchy/current/theme/
        dirs::config_dir().map(|c| c.join("omarchy/current/theme/colors.toml")).filter(|p| p.is_file())
    });
    let Some(path) = path else { return p };
    let Ok(text) = std::fs::read_to_string(&path) else { return p };
    let m = parse_colors_toml(&text);
    let get = |k: &str, fallback: &str| m.get(k).cloned().unwrap_or_else(|| fallback.into());
    p.background = get("background", &p.background);
    p.foreground = get("foreground", &p.foreground);
    p.accent = get("accent", &p.accent);
    p.highlight = get("bright_red", &p.highlight);
    p.selection = get("selection", &p.selection);
    p.muted = get("muted", &p.muted);
    p.darker_background = get("darker_background", &p.darker_background);
    p.lighter_background = get("lighter_background", &p.lighter_background);
    p.bright_foreground = get("bright_foreground", &p.bright_foreground);
    p.source = path.display().to_string();
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_format() {
        let sample = r##"
mode = "dark"
accent = "#798186"
background = "#101315"
foreground = "#cacccc"
bright_red = "#de6145"
# a comment
selection = "#343d41"
"##;
        let m = parse_colors_toml(sample);
        assert_eq!(m.get("accent").unwrap(), "#798186");
        assert_eq!(m.get("background").unwrap(), "#101315");
        assert_eq!(m.get("bright_red").unwrap(), "#de6145");
        assert!(!m.contains_key("mode") || m.get("mode").unwrap() == "dark");
    }

    #[test]
    fn default_palette_is_charcoal() {
        let p = default_palette();
        assert_eq!(p.background, "#101315");
        assert_eq!(p.highlight, "#de6145");
    }

    #[test]
    fn read_omarchy_does_not_panic() {
        // Whether or not the file exists, this must return a valid palette.
        let p = read_omarchy();
        assert!(p.background.starts_with('#'));
        assert!(p.foreground.starts_with('#'));
    }
}