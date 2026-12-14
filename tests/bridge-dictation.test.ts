import assert from "node:assert/strict";
import test from "node:test";
import { encodeWav, resampleLinear, requireAudio, TARGET_RATE } from "../src/bridge-dictation.ts";

const ascii = (b: Uint8Array, from: number, len: number) =>
  String.fromCharCode(...b.slice(from, from + len));

test("encoded audio is a RIFF/WAVE file with a correct 44-byte header", () => {
  const wav = encodeWav(new Float32Array(1600), TARGET_RATE);
  assert.equal(ascii(wav, 0, 4), "RIFF");
  assert.equal(ascii(wav, 8, 4), "WAVE");
  assert.equal(ascii(wav, 12, 4), "fmt ");
  assert.equal(ascii(wav, 36, 4), "data");
  assert.equal(wav.length, 44 + 1600 * 2);
});

test("header fields describe 16 kHz mono 16-bit PCM", () => {
  const wav = encodeWav(new Float32Array(10), 16000);
  const v = new DataView(wav.buffer);
  assert.equal(v.getUint16(20, true), 1, "PCM");
  assert.equal(v.getUint16(22, true), 1, "mono");
  assert.equal(v.getUint32(24, true), 16000, "sample rate");
  assert.equal(v.getUint16(34, true), 16, "bits per sample");
});

test("RIFF and data sizes are consistent with the payload", () => {
  const n = 500;
  const wav = encodeWav(new Float32Array(n), 16000);
  const v = new DataView(wav.buffer);
  assert.equal(v.getUint32(4, true), 36 + n * 2, "RIFF size");
  assert.equal(v.getUint32(40, true), n * 2, "data size");
});

test("samples are clamped and scaled without overflow", () => {
  const wav = encodeWav(Float32Array.from([2, -2, 0, 1, -1]), 16000);
  const v = new DataView(wav.buffer);
  const s = (i: number) => v.getInt16(44 + i * 2, true);
  assert.equal(s(0), 32767, "above 1 clamps to max");
  assert.equal(s(1), -32768, "below -1 clamps to min");
  assert.equal(s(2), 0);
  assert.equal(s(3), 32767);
  assert.equal(s(4), -32768);
});

test("resampling 48 kHz to 16 kHz keeps one-third of the samples", () => {
  const input = new Float32Array(4800);
  const out = resampleLinear(input, 48000, 16000);
  assert.equal(out.length, 1600);
});

test("resampling at the same rate returns the input unchanged", () => {
  const input = Float32Array.from([0.1, 0.2, 0.3]);
  assert.equal(resampleLinear(input, 16000, 16000), input);
});

test("an empty recording is refused instead of being uploaded as silence", () => {
  assert.throws(() => requireAudio(0, 48000), /No audio was captured/);
  assert.throws(() => requireAudio(1000, 48000), /No audio was captured/);
});

test("a real-length recording passes the capture check", () => {
  assert.doesNotThrow(() => requireAudio(48000, 48000));
});
