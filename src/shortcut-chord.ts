// Shortcut chord helpers for the Settings UI.
//
// The backend owns chord parsing and validation; this module only turns a
// DOM KeyboardEvent into the chord string the backend expects, and formats a
// chord for display. Both directions are pure so they can be unit tested
// without a browser.

export interface ChordModifiers {
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
  super: boolean;
}

/** The modifier order Spark displays and accepts. */
export const MODIFIER_ORDER: ReadonlyArray<keyof ChordModifiers> = ["super", "ctrl", "alt", "shift"];

/** Modifier labels, in the same order as MODIFIER_ORDER. */
export const MODIFIER_LABELS: Record<keyof ChordModifiers, string> = {
  super: "Super",
  ctrl: "Ctrl",
  alt: "Alt",
  shift: "Shift",
};

export function noModifiers(): ChordModifiers {
  return { ctrl: false, alt: false, shift: false, super: false };
}

/**
 * Build a chord string from a DOM key event's `code` and modifier state.
 *
 * Returns null when the key cannot be addressed by Spark (for example a
 * bare modifier key, which is never a useful shortcut on its own).
 */
export function chordFromKeyEvent(code: string, modifiers: ChordModifiers): string | null {
  if (!code) return null;
  // A modifier key by itself is not an assignable shortcut.
  if (/^(Control|Alt|Shift|Meta)(Left|Right)?$/.test(code)) return null;
  if (code === "Unidentified") return null;

  const key = keyPart(code);
  if (!key) return null;

  const parts: string[] = [];
  if (modifiers.super) parts.push("SUPER");
  if (modifiers.ctrl) parts.push("CTRL");
  if (modifiers.alt) parts.push("ALT");
  if (modifiers.shift) parts.push("SHIFT");
  parts.push(key);
  return parts.join("+");
}

/**
 * The key portion of a DOM `code`, in the vocabulary the backend accepts.
 *
 * Numpad keys become `code:<n>` so they stay layout- and NumLock-independent.
 * Everything else becomes a keysym.
 */
export function keyPart(code: string): string | null {
  if (NUMPAD_KEYCODES[code] !== undefined) return `code:${NUMPAD_KEYCODES[code]}`;
  if (KEYSYMS[code] !== undefined) return KEYSYMS[code];
  if (/^Key[A-Z]$/.test(code)) return code.slice(3);
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  return null;
}

/** xkb keycodes for the numpad block. `NumpadDecimal` is the period / slash / Delete key. */
export const NUMPAD_KEYCODES: Record<string, number> = {
  Numpad0: 90,
  Numpad1: 87,
  Numpad2: 88,
  Numpad3: 89,
  Numpad4: 83,
  Numpad5: 84,
  Numpad6: 85,
  Numpad7: 79,
  Numpad8: 80,
  Numpad9: 81,
  NumpadDecimal: 91,
  NumpadDivide: 106,
  NumpadSubtract: 82,
  NumpadMultiply: 63,
  NumpadEnter: 104,
  NumpadEqual: 125,
};

/** Hyprland keysyms for the keys that are not layout-independent. */
export const KEYSYMS: Record<string, string> = {
  Space: "space",
  Escape: "escape",
  Tab: "tab",
  CapsLock: "caps_lock",
  Backspace: "backspace",
  Enter: "return",
  Home: "home",
  PageUp: "page_up",
  PageDown: "page_down",
  End: "end",
  Insert: "insert",
  Delete: "delete",
  ArrowLeft: "left",
  ArrowUp: "up",
  ArrowRight: "right",
  ArrowDown: "down",
  Minus: "minus",
  Equal: "equal",
  BracketLeft: "bracketleft",
  BracketRight: "bracketright",
  Backslash: "backslash",
  Semicolon: "semicolon",
  Quote: "apostrophe",
  Comma: "comma",
  Period: "period",
  Slash: "slash",
  Backquote: "grave",
  F1: "F1",
  F2: "F2",
  F3: "F3",
  F4: "F4",
  F5: "F5",
  F6: "F6",
  F7: "F7",
  F8: "F8",
  F9: "F9",
  F10: "F10",
  F11: "F11",
  F12: "F12",
};

/**
 * A readable label for a chord, e.g. `Super+Alt+I` or `Numpad . (Decimal / Slash / Delete)`.
 *
 * `code:<n>` chords are labelled from the keycode table so the operator sees
 * the physical key they chose.
 */
export function formatChord(chord: string): string {
  if (!chord) return "not bound";
  const parts = chord.split("+");
  const key = parts[parts.length - 1];
  const mods = parts.slice(0, -1);
  const modText = mods
    .map((m) => MODIFIER_LABELS[m.toLowerCase() as keyof ChordModifiers] ?? m)
    .join("+");
  const keyText = key.startsWith("code:")
    ? keycodeName(Number(key.slice(5)))
    : key;
  return modText ? `${modText}+${keyText}` : keyText;
}

/** A readable name for an xkb keycode. */
export function keycodeName(keycode: number): string {
  switch (keycode) {
    case 90: return "Numpad 0";
    case 87: return "Numpad 1";
    case 88: return "Numpad 2";
    case 89: return "Numpad 3";
    case 83: return "Numpad 4";
    case 84: return "Numpad 5";
    case 85: return "Numpad 6";
    case 79: return "Numpad 7";
    case 80: return "Numpad 8";
    case 81: return "Numpad 9";
    case 91: return "Numpad . (Decimal / Slash / Delete)";
    case 106: return "Numpad / (Divide)";
    case 82: return "Numpad - (Subtract)";
    case 63: return "Numpad * (Multiply)";
    case 104: return "Numpad Enter";
    case 125: return "Numpad = (Equal)";
    case 75: return "F9";
    case 76: return "F10";
    case 95: return "F11";
    case 96: return "F12";
    default: return `key ${keycode}`;
  }
}
