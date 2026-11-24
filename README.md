# Spark

Spark is a local-first Linux desktop app for capturing idea fragments, clustering related notes and technologies, and distilling them with a selected LLM. It uses Tauri v2 and Rust, with a Vite + TypeScript frontend.

This repository is the source-only baseline of the existing work. It is not a claim of a completed production release.

## Current baseline status

The November 23 audit remediation is staged on a repair branch; see `docs/REMEDIATION-2026-11-23.md` for exact scope and verification limitations. Remote provider requests require explicit Settings opt-in. Wake phrase activation is intentionally disabled until real phrase recognition exists.

- Notes, clusters, summaries, provider configuration, local dictation, and capture interfaces are implemented in the source.
- The 2026-11-22 controller check passed the frontend build, 12 frontend tests, and 50 Rust tests; six additional Rust tests are ignored live/host-integration tests (real microphone, transcriber, and Ollama required). The frontend build emitted a CSS warning.
- The wake-word module is **incomplete**: it has no Settings controls, its audio-energy function is a placeholder, and phrase detection is not implemented. Do not treat the presence of the module or its historical commit message as evidence that "Hey Spark" works.
- An installed AppImage on the development host was older than the latest wake-word source commit at the start of this reconciliation. Repository publication alone does not update an installed app.
- Mouse/overlay behavior, installation parity, and wake-word behavior need focused follow-up changes and live verification.
- Historical audits and design documents under `docs/` are evidence of their stated scope and time, not proof that every proposed feature or fix is currently installed.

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
npm run build
node --test tests/*.test.ts

cd src-tauri
RUSTUP_TOOLCHAIN=stable cargo test --lib
RUSTUP_TOOLCHAIN=stable cargo clippy --all-targets -- -D warnings
```

To run the release binary from this checkout:

```bash
./run.sh --rebuild
```

This launches the source build directly; it does not replace `~/.local/bin/spark` or install an AppImage.

## Configure providers and dictation

Open **Settings** to configure Ollama or an OpenAI-compatible provider. New provider keys are stored through Linux Secret Service (`secret-tool`); existing keys must be migrated by saving their provider in Settings. Spark refuses to use legacy plaintext credentials. Retired key cleanup is retriable. Pre-migration backups can contain old keys; rotate them if necessary. Use HTTPS for remote providers.

Click the microphone button to record, then click again to stop and transcribe. The cleanup code path removes temporary audio files on stop, error, and quit; this is covered by an ignored live test (`cargo test --lib live_drop_recording_stops -- --ignored`) because it needs a real microphone, so live verification on your machine is still required. This host's configuration selects local Parakeet inference through Vulkan; verify your own voxtype installation before relying on dictation.

## Capture

- In-app: **Ctrl+N** or the `+` button.
- CLI: `./scripts/spark-cli "idea text"`, or pipe stdin. Spark must be running.
- The optional `scripts/install-hotkey.sh` installer adds a Hyprland binding only when explicitly run. Repository installation does not modify Hyprland configuration.

## Repository boundary

Generated dependencies, Cargo build output, packaged binaries, local receipts, notes databases, and credentials are not included. `docs/HOSTILE-AUDIT-2026-11-19.md` records the earlier audit and its remaining acceptance debt. Subsequent repairs should be proposed through focused pull requests with their own verification evidence.
