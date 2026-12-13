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

if [[ -f "$HYPR_DIR/bindings.lua" ]]; then
  MODE=lua; FILE="$HYPR_DIR/bindings.lua"
elif [[ -f "$HYPR_DIR/hyprland.conf" ]]; then
  MODE=conf; FILE="$HYPR_DIR/hyprland.conf"
else
  echo "No Hyprland bindings file found in $HYPR_DIR" >&2; exit 1
fi

if [[ "${1:-}" == "--remove" ]]; then
  if grep -Eq -- "$MARK_RE" "$FILE"; then
    cp "$FILE" "$FILE.bak.spark"
    sed -E -i "/$MARK_RE/d" "$FILE"
    echo "Removed Spark bind from $FILE. Reload Hyprland config to apply."
  else
    echo "No Spark bind present."
  fi
  exit 0
fi

# Older installers wrote hyprland.conf binds ending in " -- spark-quick-capture".
# hyprland.conf has no "--" comments, so Spark received the marker as capture
# text. Drop those lines and write a current bind below.
if [[ "$MODE" == "conf" ]] && grep -Eq -- '^bind = .* -- spark-quick-capture$' "$FILE"; then
  cp "$FILE" "$FILE.bak.spark-old-bind"
  sed -E -i '/^bind = .* -- spark-quick-capture$/d' "$FILE"
  echo "Removed an outdated Spark bind from $FILE (backup: $FILE.bak.spark-old-bind)."
fi

if grep -Eq -- "$MARK_RE" "$FILE"; then
  echo "Spark bind already present in $FILE — nothing to do."
  exit 0
fi

if [[ "$MODE" == "lua" ]]; then
  # Omarchy Lua DSL: o.bind(keys, description, command). Quote the binary so
  # spaces in $HOME do not break the binding.
  QUOTED=$(printf '%s' "$SPARK_BIN" | sed "s/'/'\\\\''/g")
  LINE="o.bind(\"SUPER + ALT + I\", \"Spark quick capture\", '$QUOTED --capture') $MARK"
else
  # hyprland.conf exec is not a shell. sh -c applies the quotes; the marker
  # stays a comment so it is not passed to Spark as capture text.
  QUOTED=$(printf '%s' "$SPARK_BIN" | sed "s/'/'\\\\''/g")
  LINE="bind = SUPER ALT, I, exec, sh -c '$QUOTED --capture' # spark-quick-capture"
fi

if grep -Eq 'SUPER ALT, I|SUPER \+ ALT \+ I|Super\+Alt\+I' "$FILE"; then
  echo "Warning: $FILE already mentions Super+Alt+I. Spark's in-app portal shortcut can also bind Super+Alt+I, so both may fire." >&2
fi

cp "$FILE" "$FILE.bak.spark"
printf '\n%s\n' "$LINE" >> "$FILE"
echo "Added to $FILE (backup: $FILE.bak.spark):"
echo "  $LINE"
echo "Reload Hyprland config (omarchy menu → reload, or log out/in) to activate Super+Alt+I."