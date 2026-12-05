#!/usr/bin/env bash
# install-hotkey.sh — add a global Super+I quick-capture bind for Spark on Omarchy/Hyprland.
# Idempotent + reversible: appends one marked line; --remove takes it back out.
# It does NOT touch any existing bind. A backup is made before editing.
set -euo pipefail


repo_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SPARK_BIN="${SPARK_BIN:-$repo_dir/src-tauri/target/release/spark}"
HYPR_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hypr"

if [[ -f "$HYPR_DIR/bindings.lua" ]]; then
  MODE=lua; FILE="$HYPR_DIR/bindings.lua"
elif [[ -f "$HYPR_DIR/hyprland.conf" ]]; then
  MODE=conf; FILE="$HYPR_DIR/hyprland.conf"
else
  echo "No Hyprland bindings file found in $HYPR_DIR" >&2; exit 1
fi

# Recognize lines emitted by both the original and current installer.
if [[ "$MODE" == "lua" ]]; then
  managed='^o\.bind\("SUPER \+ I", "Spark quick capture", .*\) -- spark-quick-capture$'
else
  managed='^bind = SUPER, I, exec, .* --capture (--|#) spark-quick-capture$'
fi

if [[ "${1:-}" == "--remove" ]]; then
  if grep -Eq -- "$managed" "$FILE"; then
    cp -- "$FILE" "$FILE.bak.spark"
    sed -E -i "\\@$managed@d" "$FILE"
    echo "Removed Spark bind from $FILE. Reload Hyprland config to apply."
  else
    echo "No Spark bind present."
  fi
  exit 0
fi

if grep -Eq -- "$managed" "$FILE"; then
  if [[ "$MODE" == "conf" ]] && grep -E -- "$managed" "$FILE" | grep -q -- ' -- spark-quick-capture$'; then
    cp -- "$FILE" "$FILE.bak.spark"
    sed -E -i "\\@$managed@s/ -- spark-quick-capture$/ # spark-quick-capture/" "$FILE"
    echo "Updated Spark bind in $FILE. Reload Hyprland config to apply."
    exit 0
  fi
  echo "Spark bind already present in $FILE — nothing to do."
  exit 0
fi

printf -v command '%q --capture' "$SPARK_BIN"
if [[ "$MODE" == "lua" ]]; then
  # Escape the shell command a second time for the outer Lua string.
  command="${command//\\/\\\\}"
  command="${command//\"/\\\"}"
  LINE="o.bind(\"SUPER + I\", \"Spark quick capture\", \"$command\") -- spark-quick-capture"
else
  LINE="bind = SUPER, I, exec, $command # spark-quick-capture"
fi

cp "$FILE" "$FILE.bak.spark"
printf '\n%s\n' "$LINE" >> "$FILE"
echo "Added to $FILE (backup: $FILE.bak.spark):"
echo "  $LINE"
echo "Reload Hyprland config (omarchy menu → reload, or log out/in) to activate Super+I."
