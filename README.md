# Spark

A local-first Linux desktop app for capturing idea fragments, clustering related notes/technologies, and distilling them with a selected LLM. Built for Omarchy/Hyprland; developed and verified on this host.

- **Native shell:** Tauri v2 + Rust backend; Vite + TypeScript UI.
- **Storage:** SQLite + FTS5, autosave, local data under `~/.local/share/spark/` (directory `0700`, DB `0600`).
- **LLM:** Ollama local default; NVIDIA NIM preset for `nvidia/nemotron-3.5-lightning-30b-a3b`; generic OpenAI-compatible hosts.
- **Dictation:** records via PipeWire until stopped, then invokes the existing voxtype/Parakeet Vulkan setup. On this host, Spark selects `/usr/lib/voxtype/voxtype-vulkan` because the user's config explicitly requests `gguf_backend = "vulkan"`; no voxtype settings are changed. Override binary with `SPARK_VOXTYPE_BIN` if needed.
- **Theme:** reads `~/.local/state/omarchy/current/theme/colors.toml`.

## Run

```bash
~/projects/spark/src-tauri/target/release/spark
```

## Set NVIDIA NIM

1. In Spark, open **Settings → NVIDIA NIM**.
2. Paste an NVIDIA API key, save, then select **NVIDIA NIM** in the provider picker.
3. The model preset is `nvidia/nemotron-3.5-lightning-30b-a3b`; use **Test connection** to verify your account/key.

The key is stored in Spark's owner-only SQLite database and sent only to the configured endpoint. No hosted call is made until you select NIM and summarize/test.

## Dictation

Click 🎙 to start recording; click again to stop and transcribe. There is no app-set recording timer. Temporary WAV files live in `~/.local/share/spark/dictation/` during processing and are removed after transcription. Transcription runs locally; this host's current config selects Parakeet Ultra Q4_K_M through Vulkan on RADV. Very long recordings are still bounded by available disk/RAM and Parakeet inference limits.

## Capture

- In-app: **Ctrl+N** or the `+` button.
- CLI: `~/projects/spark/scripts/spark-cli "idea text"` (or pipe stdin). Spark must be running.
- Optional global key: `~/projects/spark/scripts/install-hotkey.sh` adds `Super+I` to Omarchy's `~/.config/hypr/bindings.lua`; run `--remove` to reverse it. The installer has **not** been run; no Hyprland config was modified.

## Verification

From `src-tauri/`: `RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib`.
From the project root: `npm run build`.
Live Ollama pipeline test: `RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib live_full_pipeline -- --ignored --nocapture`.
