#!/usr/bin/env bash
# install-hotkey.sh — add a global Super+Alt+I quick-capture bind for Spark on Omarchy/Hyprland.
# Idempotent + reversible: appends one marked line; --remove takes it back out.
# It does NOT touch any existing bind. A backup is made before editing.
set -euo pipefail

MARK="-- spark-quick-capture"
# Lua binds end with "-- spark-quick-capture", hyprland.conf binds with
# "# spark-quick-capture". Match either, and only at the end of a line.
MARK_RE='(--|#) spark-quick-capture$'
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -n "${SPARK_BIN:-}" ]]; then
  SPARK_BIN="$SPARK_BIN"
elif [[ -x "$ROOT/src-tauri/target/release/spark" ]]; then
  SPARK_BIN="$ROOT/src-tauri/target/release/spark"
elif command -v spark >/dev/null 2>&1; then
  SPARK_BIN="$(command -v spark)"
elif [[ "${1:-}" != "--remove" ]]; then
  echo "No Spark binary found. Build with ./run.sh --rebuild or set SPARK_BIN." >&2
  exit 1
fi
HYPR_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hypr"

# POSIX single-quote one shell word: ' becomes '\''.
shq() { local q="'\\''"; printf "'%s'" "${1//\'/$q}"; }
# Escape for a Lua double-quoted string.
luaq() { local s="${1//\\/\\\\}"; printf '%s' "${s//\"/\\\"}"; }

if [[ -f "$HYPR_DIR/bindings.lua" ]]; then
  MODE=lua; FILE="$HYPR_DIR/bindings.lua"
elif [[ -f "$HYPR_DIR/hyprland.conf" ]]; then
  MODE=conf; FILE="$HYPR_DIR/hyprland.conf"
else
  echo "No Hyprland bindings file found in $HYPR_DIR" >&2; exit 1
fi
# Edit the real file, not a symlink to it (sed -i would replace the link).
FILE="$(readlink -f "$FILE")"
BACKUP="$FILE.bak.spark-$(date +%Y%m%d-%H%M%S)"

if [[ "${1:-}" == "--remove" ]]; then
  # Only this script's own bind (it runs `spark --capture`). A Quick Capture
  # shortcut set in Spark's Settings uses `--shortcut` and is left alone.
  OWN_RE="--capture.*$MARK_RE"
  if grep -Eq -- "$OWN_RE" "$FILE"; then
    cp "$FILE" "$BACKUP"
    sed -E -i "/$OWN_RE/d" "$FILE"
    echo "Removed Spark bind from $FILE (backup: $BACKUP). Reload Hyprland config to apply."
  else
    echo "No bind from this script present. (Shortcuts set in Spark's Settings are changed there.)"
  fi
  exit 0
fi

# Older installers wrote hyprland.conf binds ending in " -- spark-quick-capture".
# hyprland.conf has no "--" comments, so Spark received the marker as capture
# text. Drop those lines and write a current bind below.
if [[ "$MODE" == "conf" ]] && grep -Eq -- '^bind = .* -- spark-quick-capture$' "$FILE"; then
  cp "$FILE" "$BACKUP"
  sed -E -i '/^bind = .* -- spark-quick-capture$/d' "$FILE"
  echo "Removed an outdated Spark bind from $FILE (backup: $BACKUP)."
fi

if grep -Eq -- "$MARK_RE" "$FILE"; then
  echo "A Spark Quick Capture bind is already in $FILE — nothing to do."
  echo "(To change its keys, use Settings → Shortcuts in Spark.)"
  exit 0
fi

CMD="$(shq "$SPARK_BIN") --capture"
if [[ "$MODE" == "lua" ]]; then
  # Omarchy Lua DSL: o.bind(keys, description, command). The command string is
  # handed to the shell as is, so the path is shell-quoted, then Lua-escaped.
  # Spark's Settings → Shortcuts recognizes this line and can replace it.
  LINE="o.bind(\"SUPER + ALT + I\", \"Spark quick capture\", \"$(luaq "$CMD")\") $MARK"
else
  # The marker stays a comment so it is not passed to Spark as capture text.
  LINE="bind = SUPER ALT, I, exec, sh -c $(shq "$CMD") # spark-quick-capture"
fi

if grep -Eq 'SUPER ALT, I|SUPER \+ ALT \+ I|Super\+Alt\+I' "$FILE"; then
  echo "Warning: $FILE already mentions Super+Alt+I. Spark's in-app portal shortcut can also bind Super+Alt+I, so both may fire." >&2
fi

cp "$FILE" "$BACKUP"
printf '\n%s\n' "$LINE" >> "$FILE"
echo "Added to $FILE (backup: $BACKUP):"
echo "  $LINE"
echo "Reload Hyprland config (omarchy menu → reload, or log out/in) to activate Super+Alt+I."