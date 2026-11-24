"""Synthetic worker protocol tests; no microphone or keyword model is used."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import patch
import wave

import numpy as np

PATH = Path(__file__).resolve().parents[1] / "src-tauri/src/wake_worker.py"
spec = importlib.util.spec_from_file_location("wake_worker", PATH)
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)


class WorkerTests(unittest.TestCase):
    def test_gate_requires_consecutive_valid_model_predictions(self):
        gate = worker.KeywordGate()
        self.assertFalse(gate.accept(0.9))
        self.assertFalse(gate.accept(0.2))
        self.assertFalse(gate.accept(0.95))
        self.assertTrue(gate.accept(0.86))
        for bad in (-0.1, 1.1, float("nan"), float("inf")):
            with self.assertRaises(ValueError):
                gate.accept(bad)

    def exercise(self, scores, frames, clock, test):
        scores = iter([0.0, *scores])
        frames = iter(frames)
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "capture.wav"

            class FakeModel:
                def __init__(self, **kwargs):
                    pass
                def predict(self, samples):
                    return {"hey_spark": next(scores)}
                def reset(self):
                    pass

            class FakeStream:
                def __init__(self, **kwargs):
                    pass
                def __enter__(self):
                    return self
                def __exit__(self, *args):
                    pass
                def read(self, count):
                    value, overflow = next(frames)
                    return np.full(count, value, dtype=np.int16).tobytes(), overflow

            modules = {
                "sounddevice": types.SimpleNamespace(RawInputStream=FakeStream),
                "openwakeword": types.ModuleType("openwakeword"),
                "openwakeword.model": types.SimpleNamespace(Model=FakeModel),
            }
            events = io.StringIO()
            with patch.dict(sys.modules, modules), patch.object(worker.time, "monotonic", side_effect=clock), contextlib.redirect_stdout(events):
                worker.run("fake.onnx", str(output))
            test([json.loads(line) for line in events.getvalue().splitlines()], output)

    def test_loud_non_keyword_does_not_write_audio(self):
        def check(events, output):
            self.assertEqual([e["event"] for e in events], ["ready", "timeout"])
            self.assertFalse(output.exists())
        self.exercise([0.2, 0.3], [(20000, False)] * 2, [0, 1, 2, 601], check)

    def test_detected_keyword_captures_only_post_trigger_audio(self):
        def check(events, output):
            self.assertEqual([e["event"] for e in events], ["ready", "recording", "captured"])
            with wave.open(str(output), "rb") as wav:
                self.assertEqual(wav.getframerate(), 16000)
                self.assertEqual(wav.getnchannels(), 1)
                self.assertEqual(wav.getsampwidth(), 2)
                self.assertEqual(wav.getnframes(), 28 * worker.FRAME)
                samples = np.frombuffer(wav.readframes(wav.getnframes()), dtype=np.int16)
                self.assertEqual(int(samples[0]), 3000)
                self.assertFalse(np.any(samples == 20000))
        self.exercise([0.91, 0.92], [(20000, False)] * 2 + [(3000, False)] * 3 + [(0, False)] * 25, [0, 1, 2], check)

    def test_no_post_trigger_speech_is_not_reported_as_capture(self):
        def check(events, output):
            self.assertEqual([e["event"] for e in events], ["ready", "recording", "no_speech"])
        self.exercise([0.91, 0.92], [(0, False)] * 65, [0, 1, 2], check)

    def test_overflow_fails_closed(self):
        with self.assertRaisesRegex(RuntimeError, "overflow"):
            self.exercise([0.95], [(0, True)], [0, 1], lambda *_: None)


if __name__ == "__main__":
    unittest.main()
