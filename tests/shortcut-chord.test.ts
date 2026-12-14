import assert from "node:assert/strict";
import test from "node:test";
import {
  chordFromKeyEvent,
  formatChord,
  keyPart,
  keycodeName,
  noModifiers,
} from "../src/shortcut-chord.ts";

test("the operator's numpad period key becomes a layout-independent keycode chord", () => {
  // Numpad . / slash / Delete is xkb keycode 91.
  assert.equal(keyPart("NumpadDecimal"), "code:91");
  assert.equal(chordFromKeyEvent("NumpadDecimal", noModifiers()), "code:91");
});

test("a modified numpad key keeps the modifier order the backend expects", () => {
  const mods = { ctrl: false, alt: true, shift: false, super: true };
  assert.equal(chordFromKeyEvent("NumpadDecimal", mods), "SUPER+ALT+code:91");
});

test("letters and digits use keysyms", () => {
  assert.equal(keyPart("KeyI"), "I");
  assert.equal(keyPart("Digit7"), "7");
  assert.equal(chordFromKeyEvent("KeyI", { ctrl: true, alt: false, shift: false, super: true }), "SUPER+CTRL+I");
});

test("modifier keys alone are not assignable", () => {
  assert.equal(chordFromKeyEvent("ShiftLeft", noModifiers()), null);
  assert.equal(chordFromKeyEvent("ControlRight", noModifiers()), null);
  assert.equal(chordFromKeyEvent("MetaLeft", noModifiers()), null);
  assert.equal(chordFromKeyEvent("Unidentified", noModifiers()), null);
  assert.equal(chordFromKeyEvent("", noModifiers()), null);
});

test("unknown keys are rejected rather than guessed", () => {
  assert.equal(keyPart("SomeUnknownKey"), null);
  assert.equal(chordFromKeyEvent("SomeUnknownKey", noModifiers()), null);
});

test("formatChord renders the numpad key by name", () => {
  assert.equal(formatChord("code:91"), "Numpad . (Decimal / Slash / Delete)");
  assert.equal(formatChord("SUPER+ALT+code:91"), "Super+Alt+Numpad . (Decimal / Slash / Delete)");
});

test("formatChord renders keysym chords", () => {
  assert.equal(formatChord("SUPER+ALT+I"), "Super+Alt+I");
  assert.equal(formatChord("code:75"), "F9");
});

test("formatChord says when nothing is bound", () => {
  assert.equal(formatChord(""), "not bound");
});

test("keycodeName covers the operator's key and common neighbours", () => {
  assert.match(keycodeName(91), /Numpad/);
  assert.match(keycodeName(91), /\./);
  assert.equal(keycodeName(75), "F9");
});
