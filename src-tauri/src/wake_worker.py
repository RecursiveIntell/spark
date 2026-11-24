#!/usr/bin/env python3
"""One-shot, offline keyword spotting. Only post-trigger speech is written."""
import json
import math
import sys
import time
import wave

RATE = 16000
FRAME = 1280
FRAME_SECS = FRAME / RATE
SCORE_THRESHOLD = 0.85
CONSECUTIVE = 2
LISTEN_SECONDS = 600
RECORD_SECONDS = 60
INITIAL_SPEECH_SECONDS = 5
SILENCE_SECONDS = 2
RMS_THRESHOLD = 0.018


def emit(event, **data):
    print(json.dumps({"event": event, **data}, allow_nan=False), flush=True)


class KeywordGate:
    def __init__(self):
        self.consecutive = 0

    def accept(self, score):
        if not math.isfinite(score) or not 0 <= score <= 1:
            raise ValueError("invalid keyword score")
        self.consecutive = self.consecutive + 1 if score >= SCORE_THRESHOLD else 0
        return self.consecutive >= CONSECUTIVE


def run(model_path, output_path):
    # Dependencies and feature models are installed by the operator.
    # No runtime downloads, cloud APIs, model training, or sample retention.
    import numpy as np
    import sounddevice as sd
    from openwakeword.model import Model

    model = Model(wakeword_models=[model_path], inference_framework="onnx")
    test = model.predict(np.zeros(FRAME, dtype=np.int16))
    if len(test) != 1:
        raise ValueError("exactly one binary keyword model is required")
    label = next(iter(test))
    if not math.isfinite(float(test[label])):
        raise ValueError("invalid model output")
    model.reset()
    gate = KeywordGate()
    with sd.RawInputStream(samplerate=RATE, channels=1, dtype="int16", blocksize=FRAME) as stream:
        emit("ready")
        deadline = time.monotonic() + LISTEN_SECONDS
        while time.monotonic() < deadline:
            raw, overflow = stream.read(FRAME)
            if overflow:
                raise RuntimeError("microphone overflow")
            samples = np.frombuffer(raw, dtype=np.int16)
            scores = model.predict(samples)
            if label not in scores:
                raise ValueError("keyword output changed")
            if gate.accept(float(scores[label])):
                break
        else:
            emit("timeout")
            return
        emit("recording")
        total = voiced = quiet = 0
        with wave.open(output_path, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(RATE)
            for _ in range(int(RECORD_SECONDS / FRAME_SECS)):
                raw, overflow = stream.read(FRAME)
                if overflow:
                    raise RuntimeError("microphone overflow")
                samples = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768
                rms = float(np.sqrt(np.mean(samples * samples)))
                wav.writeframesraw(raw)
                total += 1
                if rms >= RMS_THRESHOLD:
                    voiced += 1
                    quiet = 0
                else:
                    quiet += 1
                if voiced < 3 and total * FRAME_SECS >= INITIAL_SPEECH_SECONDS:
                    emit("no_speech")
                    return
                if voiced >= 3 and quiet * FRAME_SECS >= SILENCE_SECONDS:
                    break
        if voiced < 3:
            emit("no_speech")
        else:
            emit("captured", duration_secs=total * FRAME_SECS)


if __name__ == "__main__":
    try:
        if len(sys.argv) != 3:
            raise ValueError("expected model and output paths")
        run(sys.argv[1], sys.argv[2])
    except Exception as exc:
        emit("error", message=(type(exc).__name__ + ": " + str(exc))[:512])
        sys.exit(1)
