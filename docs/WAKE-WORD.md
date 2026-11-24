# Optional Hey Spark keyword capture

The previous energy-trigger implementation has been removed. This integration uses a single local openWakeWord ONNX classifier. A VAD threshold is used **only after** a keyword score crosses the gate, to end a note, not to recognize the phrase.

Requirements:
- Linux audio device providing 16 kHz mono capture through PortAudio (Python sounddevice).
- A dedicated Python environment with openwakeword, numpy, sounddevice and onnxruntime. Install and verify these explicitly, including the local openWakeWord embedding and mel-spectrogram feature models. See https://github.com/dscripka/openWakeWord .
- A trusted, genuinely trained and calibrated Hey Spark binary keyword model at `$XDG_DATA_HOME/spark/wakeword/hey_spark.onnx` (default `~/.local/share/spark/wakeword/hey_spark.onnx`). Spark does not train or bundle this model. An arbitrary ONNX file or a renamed unrelated model is not evidence of phrase recognition. Use an operator-validated artifact.
- Optionally set SPARK_WAKE_PYTHON to the dedicated environment's Python executable.

Explicitly arm once in Settings. The worker initializes the model and microphone before reporting ready. It listens at most ten minutes, writes no ambient audio before a trigger, then records at most 60 seconds of post-trigger speech (two seconds silence ends capture), releases the microphone, transcribes locally, and saves to Inbox. Cancellation kills the worker and cleans temporary audio. Listening does not persist across restart. The manual microphone cannot start during a wake lease. No runtime model downloads.

Acceptance: test true phrase recall, false activations per hour on representative speech/noise, competing mic acquisition, missing/invalid model, unplugged mic, timeout, cancel during capture and STT, and a verified commit receipt after transcription. Thresholds are conservative initial defaults, **not calibrated measurements**. Real-model and hardware acceptance are mandatory before representing the feature as production-ready.
