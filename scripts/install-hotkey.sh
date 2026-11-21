#!/usr/bin/env bash
# install-hotkey.sh — add a global Super+I quick-capture bind for Spark on Omarchy/Hyprland.
# Idempotent + reversible: appends one marked line; --remove takes it back out.
# It does NOT touch any existing bind. A backup is made before editing.
set -euo pipefail

MARK="-- spark-quick-capture"
SPARK_BIN="${SPARK_BIN:-$HOME/projects/spark/src-tauri/target/release/spark}"
HYPR_DIR="$HOME/.config/hypr"

if [[ -f "$HYPR_DIR/bindings.lua" ]]; then
  MODE=lua; FILE="$HYPR_DIR/bindings.lua"
elif [[ -f "$HYPR_DIR/hyprland.conf" ]]; then
  MODE=conf; FILE="$HYPR_DIR/hyprland.conf"
else
  echo "No Hyprland bindings file found in $HYPR_DIR" >&2; exit 1
fi

if [[ "${1:-}" == "--remove" ]]; then
  if grep -qF "$MARK" "$FILE"; then
    sed -i "/spark-quick-capture/d" "$FILE"
    echo "Removed Spark bind from $FILE. Reload Hyprland config to apply."
  else
    echo "No Spark bind present."
  fi
  exit 0
fi

if grep -qF "$MARK" "$FILE"; then
  echo "Spark bind already present in $FILE — nothing to do."
  exit 0
fi

if [[ "$MODE" == "lua" ]]; then
  # Omarchy Lua DSL: o.bind(keys, description, command)
  LINE="o.bind(\"SUPER + I\", \"Spark quick capture\", \"$SPARK_BIN --capture\") $MARK"
else
  LINE="bind = SUPER, I, exec, $SPARK_BIN --capture $MARK"
fi

cp "$FILE" "$FILE.bak.spark"
printf '\n%s\n' "$LINE" >> "$FILE"
echo "Added to $FILE (backup: $FILE.bak.spark):"
echo "  $LINE"
echo "Reload Hyprland config (omarchy menu → reload, or log out/in) to activate Super+I."