# Adversarial audit — qwen/qwen4-max:free @ reasoning_effort=xhigh

Model: qwen/qwen4-max:free  
Usage: {"prompt_tokens": 4626, "completion_tokens": 14896, "total_tokens": 19522, "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0, "audio_tokens": 0, "video_tokens": 0}, "completion_tokens_details": {"reasoning_tokens": 12317, "image_tokens": 0, "audio_tokens": 0}, "cost": 0, "cost_details": {"source": "free_path", "floor_applied": false}}

## 1. VERDICT: CONDITIONAL

Architecture (extend seams, keep Rust core, Android-first, Track A/B split) is sound. But Track A's feasibility is unproven, the privacy gate misses OS-level backup exfiltration, several Tauri/Android specifics are factually wrong, and key lifecycle/quality gates are absent. Fix before Phase 0 installs.

## 2. TOP FINDINGS (ranked)

**F1 — HIGH. Track A rests on an unverified, lifecycle-hostile companion server.**
Challenges: §0 "ship … existing Ollama client pointed at … `127.0.0.1:11434` … zero changes to `llm.rs` … days"; §5 Phase 1 gate.
- Android 12+ phantom-process killer, Doze, and cached-app freezer will kill/stall a Termux-hosted server; not in §6 risk register. "Days" is inferred on top of source-reported apps.
- Endpoint contract undefined: §3's own `temux_llm` exposes only `/api/generate`; Spark streams `/api/chat` (llm.rs). Incompatible as listed.
- Model-load/first-token latency on phone may exceed existing HTTP timeouts — "zero changes" unproven.
Correction: add a Phase 0.5 spike gate (companion installs on operator device, `/api/chat` SSE + `/api/tags` work, survives screen-off/background ≥30 min). Define the required endpoint contract. Use `adb reverse tcp:11434 tcp:11434` to host Ollama as the guard-compliant Phase 1 dev/UX path; treat on-device companion as optional until proven.

**F2 — HIGH. Privacy claim contradicted by OS backups.**
Challenges: §4 "no cloud sync in v1"; §5 Phase 4 "keys stay in app-private SQLite … no cloud calls"; gate "privacy smoke (no unexpected network)".
Android Auto Backup (`allowBackup` default true) and iOS iCloud/iTunes backup upload app-private data — including API keys — to cloud. A network smoke test will not catch this.
Correction: `android:allowBackup="false"` + `dataExtractionRules`/`fullBackupContent` exclusions (incl. D2D transfer); iOS `NSURLIsExcludedFromBackupKey` on the DB; add backup-config assertion to Phase 4 gate.

**F3 — HIGH. Android permissions placed in the wrong layer; runtime flows missing.**
Challenges: §5 Phase 1 "Add mobile permissions in `capabilities/default.json` (network/interop as needed)".
Capabilities are Tauri command ACLs, not Android permissions. Missing: AndroidManifest `INTERNET`/`RECORD_AUDIO`/`POST_NOTIFICATIONS` (+ FGS types if used), runtime permission requests (API 23+/33+), share `intent-filter`. Also: Rust reqwest bypasses Android's cleartext policy, but any WebView-side `fetch` to `http://127.0.0.1` needs a network-security-config exception and Ollama `OLLAMA_ORIGINS`.
Correction: manifest + runtime-permission handling; mandate all HTTP via Rust commands.

**F4 — MED-HIGH. `cfg(unix)` no-op claim is false; Cargo-level gating omitted.**
Challenges: §1 "`#[cfg(unix)]` perms simply no-op on Android"; §2.2 "no-ops harmlessly".
`unix` is true on Android and iOS — the chmod code compiles and runs. Likely harmless on app-private storage, but the stated rationale is wrong. Related: module `#[cfg]` alone won't build — desktop deps (ashpd/zbus, tray-icon, tauri `tray-icon` feature, hotkey/PipeWire crates) must move to `[target.'cfg(not(any(target_os="android",target_os="ios")))'.dependencies]`.
Correction: target-gated Cargo tables + feature unification; verify perms on device.

**F5 — MED. Build target contradicts CSS plan.**
Challenges: §5 Phase 1 "set Vite build target `chrome105`" + "`visualViewport` / `dvh`"; §6 "chrome105 / safari14".
`dvh` needs Chrome 108+/Safari 15.4+; esbuild does not polyfill CSS units → broken keyboard-safe layout on 105–107. minSdk 24 devices can also have WebView <105 if never updated.
Correction: raise targets or implement a `visualViewport` JS fallback; check the operator device's WebView version; record minSdk.

**F6 — MED. Toolchain/config steps factually off; JDK missing; 16KB nuance.**
Challenges: §5 Phase 1 "add `android` to `tauri.conf.json` bundle targets"; Phase 0 install list; gate "no system config changed".
- "android" is not a Tauri v2 bundle target; mobile builds use the generated Gradle project + `bundle.android` (minSdkVersion).
- JDK 17 + SDK license acceptance omitted — hard prerequisites.
- NDK r27 supports but does not default 16KB alignment (r28+ defaults, or `-Wl,-z,max-page-size=16384`). Sideload-only removes the Play policy, but 16KB-page Android 15+ devices still need aligned libs — including Track B's llama.cpp/ggml `.so`.
- Linux `adb` often needs udev rules → violates the "no system config changed" gate; use wireless debugging or scope the gate.
Correction: fix config step; add JDK/licenses; pin NDK r28+ or explicit alignment for every native lib; clarify udev.

**F7 — MED. "Keep remote for dev only" contradicts the observed guard.**
Challenges: §5 Phase 1 vs §2.1 (LAN HTTP blocked).
Correction: specify `adb reverse` loopback for dev, or the deliberate guard change. If changed: validate resolved IPs (not literals/hostnames), defeat DNS rebinding, disable redirects, restrict to `kind="ollama"` + empty key, typed tests — as partially stated.

**F8 — MED. Dictation privacy conflict.**
Challenges: §5 Phase 3 "Android `SpeechRecognizer` … or `whisper.cpp` … if offline parity is required".
`SpeechRecognizer` frequently routes audio to Google servers (device-dependent) — conflicts with §4/Phase 4 no-cloud stance. This is a privacy decision, not just parity.
Correction: default to on-device whisper.cpp, or explicit opt-in + privacy label; check `supportsOnDeviceRecognition`; add to privacy gate.

**F9 — MED. Track B quality and inference lifecycle unaddressed.**
Challenges: §5 Phase 2 (prompts "reuse unchanged"; four management commands; `gpu_layers` fallback).
- Six prompts/EVIDENCE_RULE tuned for larger models; 0.5B/1.5B may break `[needs receipt]` discipline. No quality gate.
- Missing: single-context concurrency serialization, model load/unload RAM policy, background-freeze handling during generation (FGS or abort policy), disk-space check, a download command + progress events ("~5" listed as 4), hash provenance (pinned manifest over HTTPS).
Correction: add offline eval gate vs hosted baseline; define inference lifecycle; start CPU-only (`gpu_layers=0`) to de-risk Vulkan cross-compile, GPU later.

**F10 — LOW-MED. Export/capture reuse understates mobile work.**
Challenges: §1 "history/export … Reuse logic"; §4 diagram "quick tile"; §5 Phase 3.
Desktop export likely uses file dialogs/paths — Android scoped storage needs SAF/share sheet; tauri fs/dialog mobile support unverified; no official share-intent plugin verified → custom Kotlin spike. TileService appears in the diagram but not in Phase 3 scope.
Correction: add SAF/share export spike; schedule Kotlin plugin work; reconcile scope.

**F11 — LOW. mmap overclaim.**
Challenges: §6 "mmap avoids it" (jetsam).
mmap reduces dirty pages; KV cache/compute buffers remain dirty. Correction: "reduces"; keep ctx cap; measure.

**F12 — LOW. Sequencing.**
Challenges: §8 phone OS "not confirmed" vs Phase 0 Android installs first; Track A companion ecosystem is effectively Android-only.
Correction: confirm device before installs; state explicitly that iOS depends on Track B.

**Cannot verify (flagged, accepted as stated pending receipts):** all source line numbers/counts (145 lines, 35 commands, llm.rs ranges), prior audit "35/0/4, F-01…F-12 fixed", Node v26.13.1 / Tauri CLI 2.12.6 / NDK availability, and all §3 third-party claims (temux_llm, Tellama, llama-crab, kiln bindings, Llamatik AAR maturity, PocketPal NPU). Re-run baseline as planned; do not treat the prior audit doc as current evidence.

## 3. MISSING ITEMS

- JDK 17, SDK license acceptance, Tauri bundle identifier change (default `com.tauri.dev` rejected).
- AndroidManifest permissions + runtime-permission flows; share intent-filter; FGS types if used.
- Backup exclusions (Android Auto Backup/D2D; iCloud) — see F2.
- Companion-server endpoint contract + lifecycle spike gate; `adb reverse` dev path.
- Cargo target-specific dependency/feature gating.
- SAF/share-sheet export and GGUF import picker; disk-space check.
- Inference concurrency, model residency policy, background-generation policy, timeout tuning for slow first token.
- Small-model quality eval gate; receipt records model id + quantization.
- `download_model` command + progress events; pinned SHA-256 manifest source.
- DB migration policy: shared codebase must not break desktop; feature-flag rollback leaves new schema behind.
- Release keystore generation + backup (loss breaks sideload updates).
- Device-confirmation gate before toolchain install; device WebView version check.
- 16KB alignment for all native libs incl. llama.cpp; rusqlite `bundled` (FTS5) cross-compile check.
- License verification: Qwen2.5 0.5B/1.5B (Apache-2.0 — verify; 3B is research-licensed, not chosen), bindings/AAR licenses.
- CI gate: `cargo check --target aarch64-linux-android` (host tests don't cover mobile cfg paths).
- Phase 0 "half day" is optimistic (multi-GB SDK/NDK downloads); estimates are inferred — buffer them.

## 4. QUESTIONS

1. What is the operator's phone: OS, Android version, SoC, RAM, WebView version? (Gates everything; §8 admits unknown.)
2. Shipping target: Track A companion or Track B self-contained? Decide before Phase 1, not after.
3. Is offline dictation required, or is cloud `SpeechRecognizer` acceptable with explicit consent?
4. Is export in v1 scope (drives SAF/share work)?
5. Keep the LAN HTTP guard untouched in v1 (adb reverse for dev), or approve the narrow policy change now?
6. Trusted source for GGUF files + pinned hashes?
7. Sideload-only confirmed? (16KB-page devices still matter even without Play.)
8. Mac availability timeline for the iOS track — and acceptance that iOS is Track B-only?
9. Who writes `docs/SPARK-MOBILE-AUDIT.md` and applies fixes back, with what verification?
