# Spark

Spark is a local-first Linux desktop app for capturing idea fragments, clustering related notes and technologies, and distilling them with a selected LLM. It uses Tauri v2 and Rust, with a Vite + TypeScript frontend.

This repository is the source-only baseline of the existing work. It is not a claim of a completed production release.

## Current baseline status

Checked against source, not against an installed AppImage or a live microphone.

- Notes, clusters, summaries, provider configuration, local dictation, and capture are implemented.
- `scripts/spark-cli` waits for a JSON receipt (`ok` and `idea_id`) and exits non-zero if Spark does not confirm the save.
- Provider API keys are stored in the local SQLite file (`~/.local/share/spark/spark.db`, directory `0700`, file `0600`). They are not in a system keyring. They are sent only to the configured base URL. Plain `http` is allowed only for loopback; other URLs must be `https`. Cross-origin redirects are refused.
- The enrolled-voice listener is a spectral template of samples you record (Goertzel band energies, threshold in the `rpw2` file). Enrollment and listening use the microphone directly. They do not need voxtype or pw-record. A match is always saved as an Inbox idea. voxtype fills in a transcript when it works; when it does not, the idea is still saved and the WAV is kept. It is not a neural "Hey Spark" model. A similar sound can still match. CI does not prove microphone or phrase accuracy.
- WebKit compositing is disabled at startup because this development host's WebKitGPU process SIGBUSes. Set `SPARK_WEBKIT_COMPOSITING=1` before launch to keep the GPU process.
- `scripts/install-hotkey.sh` is optional and can double-fire with the in-app Super+I portal shortcut. It looks for `SPARK_BIN`, then the release binary next to this repo, then `spark` on `PATH`.
- Historical audits under `docs/` are evidence of their stated date. They are not a description of this tree.

## Architecture

- **Storage:** SQLite + FTS5; autosave and local data under `~/.local/share/spark/` on the development host.
- **LLM:** Ollama by default; NVIDIA NIM and generic OpenAI-compatible endpoints can be configured. Hosted-provider calls occur only when explicitly selected and used.
- **Dictation:** `pw-record` followed by the configured local voxtype/Parakeet setup. The host-specific Vulkan selection can be overridden with `SPARK_VOXTYPE_BIN`.
- **Theme:** optionally reads Omarchy's `colors.toml`.

## Requirements

- Rust stable, satisfying the `rust-version` in `src-tauri/Cargo.toml`.
- Node.js and npm compatible with the lockfile.
- Linux desktop dependencies required by Tauri v2.
- `pw-record` and voxtype for the host's existing local transcription path.

## Build and test

```bash
npm ci
npm test
npm run build

cd src-tauri
RUSTUP_TOOLCHAIN=stable cargo test --lib
RUSTUP_TOOLCHAIN=stable cargo clippy --all-targets -- -D warnings
```

`cargo test --lib` does not run the ignored microphone, voxtype, or live Ollama tests. Those still need this host. GitHub Actions (`.github/workflows/ci.yml`) runs the same offline gates on Ubuntu.

To run the release binary from this checkout:

```bash
./run.sh --rebuild
```

This launches the source build directly; it does not replace `~/.local/bin/spark` or install an AppImage.

## Configure providers and dictation

Open **Settings** to configure Ollama or an OpenAI-compatible provider. Provider keys are stored in the local Spark database (not a keyring) and are sent to the configured endpoint when the provider is used. Use HTTPS for remote providers.

Click the microphone button to record, then click again to stop and transcribe. Temporary audio is removed on stop, error, cancellation, and quit. Enrollment samples are kept only until the spectral template is written, then deleted, including when a later sample fails or enrollment is cancelled. Live mic behavior is still an ignored test (`cargo test --lib live_drop_recording_stops -- --ignored`).

## Enrolled voice

Settings → type the phrase → **Record phrase**. That records five 2.5s samples from the microphone and writes `~/.local/share/spark/<phrase>.rpw`. It does not call voxtype. **Start listener** compares live audio to that template and turns the trigger on. It will not arm without a real `rpw2` template. A match is saved to Inbox even when voxtype cannot transcribe; the audio file is kept in that case. Old text stubs and raw blobs are rejected. Do not describe this as verified "Hey Spark" keyword spotting.

## Capture

- In-app: **Ctrl+N** or the `+` button.
- CLI: `./scripts/spark-cli "idea text"`, or pipe stdin. Spark must be running.
- The optional `scripts/install-hotkey.sh` installer adds a Hyprland binding only when explicitly run. Repository installation does not modify Hyprland configuration.

## Repository boundary

Generated dependencies, Cargo build output, packaged binaries, local receipts, notes databases, and credentials are not included. `docs/HOSTILE-AUDIT-2026-11-19.md` records the earlier audit and its remaining acceptance debt. Subsequent repairs should be proposed through focused pull requests with their own verification evidence.
