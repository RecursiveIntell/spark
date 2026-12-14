// Phone dictation: capture microphone audio in the browser, encode it as a
// 16 kHz mono 16-bit WAV, and upload it to the bridge for transcription on the
// PC. The PC uses the same local transcriber as the desktop app, so audio
// never goes to a third-party speech service.
//
// Capture uses AudioContext and yields raw PCM directly. That avoids
// MediaRecorder, whose output (WebM/MP4) the transcriber path does not accept.

export const TARGET_RATE = 16000;

/** Encode mono float samples (-1..1) as a 16-bit little-endian PCM WAV. */
export function encodeWav(samples: Float32Array, sampleRate: number): Uint8Array {
  const dataBytes = samples.length * 2;
  const buf = new ArrayBuffer(44 + dataBytes);
  const v = new DataView(buf);
  const writeAscii = (offset: number, s: string) => {
    for (let i = 0; i < s.length; i++) v.setUint8(offset + i, s.charCodeAt(i));
  };
  writeAscii(0, "RIFF");
  v.setUint32(4, 36 + dataBytes, true);
  writeAscii(8, "WAVE");
  writeAscii(12, "fmt ");
  v.setUint32(16, 16, true);            // PCM chunk size
  v.setUint16(20, 1, true);             // PCM format
  v.setUint16(22, 1, true);             // mono
  v.setUint32(24, sampleRate, true);
  v.setUint32(28, sampleRate * 2, true); // byte rate
  v.setUint16(32, 2, true);             // block align
  v.setUint16(34, 16, true);            // bits per sample
  writeAscii(36, "data");
  v.setUint32(40, dataBytes, true);
  for (let i = 0; i < samples.length; i++) {
    const s = Math.max(-1, Math.min(1, samples[i]));
    v.setInt16(44 + i * 2, s < 0 ? s * 0x8000 : s * 0x7fff, true);
  }
  return new Uint8Array(buf);
}

/** Linear-resample mono samples to the target rate. Pure, so it is testable. */
export function resampleLinear(input: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (fromRate === toRate) return input;
  const ratio = fromRate / toRate;
  const out = new Float32Array(Math.floor(input.length / ratio));
  for (let i = 0; i < out.length; i++) {
    const pos = i * ratio;
    const idx = Math.floor(pos);
    const frac = pos - idx;
    const a = input[idx] ?? 0;
    const b = input[idx + 1] ?? a;
    out[i] = a + (b - a) * frac;
  }
  return out;
}

/** Hard ceiling matching the server's ~10 minute upload cap (32 000 B/s). */
export const MAX_RECORD_SECONDS = 600;

export interface PhoneRecorder {
  /** Stop capture and return the encoded 16 kHz mono WAV. */
  stop(): Promise<{ wav: Uint8Array; seconds: number }>;
  /** Stop capture and discard everything. */
  cancel(): void;
}

/** Whether this page can record: needs a secure context (HTTPS) and a mic API. */
export function canRecord(): boolean {
  return typeof window !== "undefined" && window.isSecureContext && !!navigator.mediaDevices?.getUserMedia;
}

/**
 * Start recording from the microphone. Samples are collected as raw PCM, so no
 * browser-specific container (WebM/MP4) ever reaches the transcriber. Recording
 * stops by itself at MAX_RECORD_SECONDS so an abandoned tab cannot grow forever.
 */
export async function startRecording(): Promise<PhoneRecorder> {
  if (!canRecord()) throw new Error("Microphone access needs HTTPS. Open Spark through its https:// tailnet address.");
  // Browsers (iOS Safari especially) only start an AudioContext during the tap
  // that triggered it. Create and resume it BEFORE the first await, or it stays
  // suspended and records silence.
  const ctx = new AudioContext();
  const resumed = ctx.resume();
  let stream: MediaStream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true } });
    await resumed;
  } catch (err) {
    void ctx.close();
    throw err;
  }
  if (ctx.state !== "running") {
    stream.getTracks().forEach((t) => t.stop());
    void ctx.close();
    throw new Error("The browser would not start audio capture. Tap the microphone button again.");
  }
  const source = ctx.createMediaStreamSource(stream);
  const node = ctx.createScriptProcessor(4096, 1, 1);
  const chunks: Float32Array[] = [];
  let total = 0;
  const cap = ctx.sampleRate * MAX_RECORD_SECONDS;
  node.onaudioprocess = (e) => {
    if (total >= cap) return;
    const data = new Float32Array(e.inputBuffer.getChannelData(0)); // copy: the buffer is reused
    chunks.push(data);
    total += data.length;
  };
  source.connect(node);
  node.connect(ctx.destination); // required for onaudioprocess to fire in Safari
  const startedAt = Date.now();

  const teardown = async () => {
    node.onaudioprocess = null;
    source.disconnect();
    node.disconnect();
    stream.getTracks().forEach((t) => t.stop()); // release the mic indicator
    await ctx.close();
  };
  return {
    async stop() {
      const rate = ctx.sampleRate;
      await teardown();
      requireAudio(total, rate);
      const merged = new Float32Array(total);
      let off = 0;
      for (const c of chunks) { merged.set(c, off); off += c.length; }
      const wav = encodeWav(resampleLinear(merged, rate, TARGET_RATE), TARGET_RATE);
      return { wav, seconds: (Date.now() - startedAt) / 1000 };
    },
    cancel() { void teardown(); chunks.length = 0; },
  };
}

/** Shortest recording worth transcribing: a quarter second of audio. */
export const MIN_RECORD_SECONDS = 0.25;

/** Throw if capture produced (almost) no audio, so it is never uploaded as silence. */
export function requireAudio(sampleCount: number, sampleRate: number): void {
  if (sampleCount < sampleRate * MIN_RECORD_SECONDS) {
    throw new Error("No audio was captured. Check microphone permission and try again.");
  }
}
