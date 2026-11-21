# Spark Mobile — Evidence-Led Execution Plan (v2, post-audit)

**Status:** advisory / proposed (not implemented). Date: 2026-11-20.
**Audience:** Josh (operator). Author: Ares.
**Audit:** `qwen/qwen4-max:free` @ `reasoning_effort=xhigh` via Nous Portal. Full verdict **CONDITIONAL** in `docs/SPARK-MOBILE-AUDIT.md`. All 12 findings incorporated below; v1 is superseded.
**Evidence states:** source = `observed`; open-source capability = `source-reported` (not locally reproduced); effort numbers = `inferred`; audit factual claims spot-verified where noted.

---

## 0. Verdict (lead)

Spark can move to a phone **without rewriting it**. The valuable work — SQLite schema, FTS5, six versioned prompts with prompt hashes, streaming token/done/error events, typed command surface, and the provider abstraction — is platform-neutral Rust/TS and carries over. Work is concentrated in four replaceable seams (theme, dictation, hotkey/capture, tray), one data-path fix, and one additive seam (a local inference adapter).

**Recommended route:** Android first (this Linux host can build Android; iOS requires macOS/Xcode — separate later track). Two tracks, in this order:

- **Phase 1 dev path:** `adb reverse tcp:11434 tcp:11434` forwards the phone's loopback port to Ollama on this PC. This keeps Spark's existing Ollama client and the F-12 URL guard **unchanged**, and validates the entire mobile UX and capture→summarize loop with no new inference code.
- **Track A (companion server on phone):** optional and **gated on a lifecycle spike** — Android kills background Termux servers (Doze, phantom-process killer, OEM killers), and some on-device servers expose only `/api/generate` while Spark needs `/api/chat`. Do not assume "days"; prove it or skip it.
- **Track B (embedded llama.cpp as `kind="local"` in Rust):** the durable self-contained product. Start CPU-only, add GPU after cross-compilation is proven.

**Single source of truth:** SQLite DB remains authoritative; UI is a rebuildable projection. No cloud sync in v1.

---

## 1. Reusable assets (observed in source)

| Asset | File / evidence | Mobile disposition |
|---|---|---|
| Domain model: Cluster, Idea, Summary, Provider, Settings, StreamToken/Done/Error | `models.rs` (145 lines) | **Reuse unchanged**; add `LocalModel` later. |
| SQLite schema + FTS5 triggers + WAL + 0700/0600 perms | `db.rs:52-132` | **Reuse**, with new mobile data path (§2.2). FTS5 cross-compile must be checked (bundled SQLite). |
| Six summarize modes + EVIDENCE_RULE + prompt hash | `prompts.rs:5-88` | **Reuse**, but add a small-model quality eval gate (§5 Phase 2). |
| Streaming dispatcher + cancellation + truncation detection | `llm.rs:67-336` | **Reuse**; add one adapter branch. |
| Typed command surface (35 commands) | `lib.rs:93-129`, `commands.rs` | **Reuse**; add ~5 model-management commands. |
| Frontend capture→autosave→summarize→history/export | `main.ts` (1307 lines), `api.ts` | **Reuse logic**; responsive CSS + touch/keyboard; export needs SAF/share work (F10). |
| Safe markdown + `[needs receipt]` highlighting | `markdown.ts` | **Reuse unchanged**. |
| Build (Vite + tsc --noEmit) | `package.json`, `vite.config.ts` | **Reuse**; mobile WebView target + `dvh` fallback (F5). |
| Tests + ignored live Ollama pipeline | `llm.rs:345-543`, `db.rs`, `prompts.rs` | **Reuse** as regression gate; add `cargo check --target aarch64-linux-android` CI gate (F-missing). |

**Baseline caveat (audit F-acceptance):** prior hostile audit (`docs/HOSTILE-AUDIT-2026-11-19.md`) records 35/0/4, F-01…F-12 fixed. Treat it as *last known state, not current evidence*; re-run before editing.

---

## 2. Hard constraints (observed / verified)

1. **`validate_base_url` rejects plain HTTP on LAN** — `commands.rs:126-136`: https or `http://localhost|127.0.0.1|::1` only. Protects API keys (F-12). Remote LAN is **blocked today**; loopback allowed.
   - Dev path: `adb reverse tcp:11434 tcp:11434` maps phone loopback to PC Ollama — guard stays untouched.
   - If remote LAN is later approved: validate **resolved IPs** (not literals/hostnames), defeat DNS rebinding, disable redirects, restrict to `kind="ollama"` with empty key, typed tests. Do not just delete the guard.
2. **Data path** — `lib.rs:21-24` uses `dirs::data_dir().unwrap_or_else(|| PathBuf::from("/tmp"))`. `dirs` may return `None` on Android → DB in `/tmp`. Use `app.path().app_data_dir()` inside `setup` on mobile. Never shared storage.
3. **Linux-only modules** — `hotkey.rs`, `stt.rs`, `theme.rs`, tray icon, `capture.rs` Unix socket. `capture::spawn_listener` is called **unconditionally** (`lib.rs:59`) → must be `#[cfg(desktop)]` gated. **Cargo-level gating also required** (F4): move `ashpd`/zbus, tray-icon feature, hotkey/PipeWire deps into `[target.'cfg(not(any(target_os="android",target_os="ios")))'.dependencies]`. `#[cfg(unix)]` is **true on Android/iOS** — the chmod block compiles there; verify on device rather than claiming a no-op.
4. **No git repo** (`git status` exit 128) → mandatory manual snapshot before edits.
5. **iOS cannot be built on Linux** → Android first; iOS is a separate Track-B-only gate requiring a Mac.
6. **Toolchain absent on this host (observed 2026-11-20):** targets only `i686-unknown-linux-musl`, `x86_64-unknown-linux-gnu`; no `ANDROID_HOME`/`ANDROID_SDK_ROOT`, no SDK/NDK, no `adb`. Node v26.13.1, npm 11.20.0, Tauri CLI 2.12.6 present. **JDK 17 + SDK license acceptance also required** (F6). Estimate is optimistic — multi-GB downloads; buffer time.
7. **`bundle.android.minSdkVersion`, not `targets`** — Tauri v2 does not take `"android"` in `bundle.targets`; mobile uses generated Gradle + `bundle.android` (`minSdkVersion` default 24, `versionCode`). Platform config can be in `tauri.android.conf.json`. Verified against official Tauri config docs.
8. **16 KB page alignment** — NDK r27 supports but does not default it; use NDK r28+ or `-Wl,-z,max-page-size=16384` for **every** native lib, including Track B's llama.cpp/ggml `.so`. Sideload-only removes Play policy but Android 15+ 16 KB devices still matter (F6).
9. **OS backup exfiltration (F2)** — Android Auto Backup (`allowBackup` default true) and D2D transfer, iOS iCloud/iTunes backup, can upload app-private DB/API keys to cloud. A network smoke test won't catch it. Must set `android:allowBackup="false"` + `dataExtractionRules`/`fullBackupContent` exclusions, and `NSURLIsExcludedFromBackupKey` on iOS DB.
10. **Permissions are AndroidManifest, not Tauri capabilities (F3)** — `capabilities/default.json` is the Tauri command ACL, not OS permissions. Need manifest `INTERNET`/`RECORD_AUDIO`/`POST_NOTIFICATIONS` (+ FGS types if used), runtime permission requests (API 23+/33+), share intent-filter. All HTTP must go through Rust commands (WebView `fetch` to `http://127.0.0.1` would need network-security-config + OLLAMA_ORIGINS).
11. **`dvh` support (F5, verified)** — Chrome 108+ / Safari 15.4+; esbuild does not polyfill CSS units. `chrome105` build target + `dvh` breaks keyboard layout on 105–107. Use `vh` fallback, raise target, or `visualViewport` JS fallback; check device WebView version.
12. **Android kills background servers (F1, verified)** — Doze (screen off, unplugged, stationary), phantom-process killer (Android 12+, SIGKILL), OEM killers, cached-app freezer. A Termux-hosted companion server is lifecycle-hostile unless battery-optimization whitelist, wake lock, phantom-killer disable, and OEM settings are configured. Treat Track A as a spike, not a given.
13. **Dictation privacy (F8)** — Android `SpeechRecognizer` often routes audio to Google servers. Default to on-device `whisper.cpp`; cloud STT only with explicit opt-in and `supportsOnDeviceRecognition` check.

---

## 3. Open-source landscape (source-reported 2026-11-20)

- **llama.cpp** (`ggml-org/llama.cpp`): de-facto base; official Android binding (`examples/llama.android`), SME2/AMX CPU detection, GGUF, Metal/Vulkan/CPU. Rust bindings: `llama-cpp-2`, `llama-crab`, `kiln` (device probe). **Best fit** for a Rust-core app.
- **ExecuTorch** (`pytorch/executorch`): Maven AAR, XNNPACK/Vulkan/Qualcomm, `.pte`; strong but export-centric.
- **MLC-LLM** (`mlc-ai/mlc-llm`): one toolchain iOS/Android/Web, GPU-oriented, `mlc_llm package`.
- **LiteRT-LM** (`google-ai-edge/LiteRT-LM`): Android GPU/NPU (Hexagon), Gemma-oriented.
- **Reference apps**: PocketPal AI (MIT, RN + llama.rn + whisper.rn, CPU/GPU/NPU fallback), LocalMind (Flutter + llamadart), kmp-ai / Llamatik (KMP + llama.cpp, prebuilt AAR/xcframework), `temux_llm` (LiteRT-LM exposing **only** `127.0.0.1:11434/api/generate`), Tellama (on-device GGUF with Ollama+OpenAI-compatible API), `ollama-adreno-termux` (full Ollama on Adreno via Termux, `/api/chat`).

**Endpoint contract for Track A:** Spark streams `/api/chat` (NDJSON) and lists via `/api/tags`. A companion must support both. `temux_llm` alone is incompatible; Ollama-under-Termux or Tellama's Ollama-compatible route qualify.

**Decision:** embed llama.cpp via Rust bindings for the product; use `adb reverse` for dev UX; do not rewrite in RN/Kotlin/Flutter.

---

## 4. Architecture

```
  Frontend (src/*.ts, logic reused + responsive CSS + vh/dvh fallback)
       Tauri WebView (Android WebView / iOS WKWebView) — all HTTP via Rust
  ───────────────────────────────────────────────────────────────
  Rust core (reuse): db.rs models.rs prompts.rs commands.rs llm.rs
    llm::chat dispatch:
      kind=ollama       → ollama_chat (adb-reverse loopback / approved LAN)
      kind=openai_compat→ openai_chat
      kind=local        → local_chat (llama.cpp FFI) [Track B]
    Platform seams (feature-gated, Cargo target-gated):
      theme.rs → system light/dark;  stt.rs → whisper.cpp default
      capture.rs → share intent (Kotlin plugin);  hotkey/tray → disabled/notifications
      data path → app.path().app_data_dir()
  ───────────────────────────────────────────────────────────────
   Phase1 dev: adb reverse → PC Ollama    Track B: embedded llama.cpp (GGUF)
```

---

## 5. Phased execution

### Phase 0 — Confirm device, snapshot, preflight (1–2 days; buffer downloads)
- **Confirm operator's phone first** (OS, Android version, SoC, RAM, WebView version) — gates all installs and the `dvh` decision (F12/F5).
- Create manual snapshot of `~/projects/spark` (no git): timestamped `cp -a` or init git + commit. Verify before any edit.
- Re-run baseline: `cargo test --lib` (expect 35/0/4), `npm run build`, binary SHA-256. Treat prior audit as last-known, not current.
- Install (record versions): Android command-line tools + platform/build-tools, **JDK 17**, **NDK r28+** (or explicit 16KB rustflags), platform-tools/`adb`, `rustup target add aarch64-linux-android`, accept SDK licenses. Keep under user/project path. Scope "no system config changed" to "no Hyprland/Omarchy config changed"; `adb` udev rules may be needed — use wireless debugging if avoiding system edits.
- **Gate:** device confirmed; snapshot verified; baseline recorded; SDK/NDK/JDK/adb/target installed + versions recorded; no Hyprland/Omarchy config change.

### Phase 0.5 — Endpoint/lifecycle spike (1–2 days, before committing to Track A)
- On the operator's real device: install chosen companion (Ollama-under-Termux or Tellama) and verify **`/api/tags` and streaming `/api/chat`** from a host probe.
- Test lifecycle: screen off ≥30 min / backgrounded → summarize still works; verify battery-optimization whitelist, wake lock, phantom-process-killer setting, OEM lock. If it cannot survive reliably, **drop Track A** and go straight to Phase 1 dev path + Track B.
- **Gate:** endpoint contract satisfied AND 30-min background survival, or Track A formally dropped.

### Phase 1 — Mobile shell, dev path (3–5 days)
- `npm run tauri android init`; configure `bundle.android.minSdkVersion`/`versionCode` (or `tauri.android.conf.json`); **do not** add `"android"` to `bundle.targets`. Set Vite WebView target; add `vh` fallback / `visualViewport` for `dvh`.
- `AndroidManifest.xml`: `INTERNET`, `RECORD_AUDIO`, `POST_NOTIFICATIONS` (+ FGS types if used), `allowBackup="false"`, `dataExtractionRules`/`fullBackupContent`, share `intent-filter`. Runtime permission requests in Kotlin where needed. Tauri capabilities stay minimal ACL only. All HTTP via Rust commands.
- Feature/Cargo-gate desktop modules; replace data path with `app.path().app_data_dir()`.
- Responsive CSS: three panes → single column + bottom nav/drawer; ≥44px touch targets; keyboard-safe viewport.
- Dev inference via `adb reverse tcp:11434 tcp:11434` → PC Ollama; guard unchanged.
- Real-device `adb install`; exercise capture→autosave→summarize→history→export (export may be deferred — see Q4).
- **Gate:** APK builds/installs; full loop works; no desktop-only panic; backup config asserted; prior tests green.
- **Rollback:** restore snapshot; `android init` artifacts are additive.

### Phase 2 — Embedded local inference, Track B (2–4 weeks)
- Preflight: `cargo check --target aarch64-linux-android` with the chosen llama.cpp binding; verify FTS5/bundled SQLite cross-compile and 16KB-aligned `.so`. If the binding fails, fall back to a Tauri Kotlin plugin using a proven AAR (kmp-ai/Llamatik). **No adapter code before cross-compile succeeds.**
- Extend `Provider.kind` with `"local"`; add `model_path` in settings/new table; `ProviderView` stays secret-free.
- `llm::local_chat` matching `ChatRequest`/`ChatOutcome`: `use_mmap=true` (**reduces** dirty pages; KV/compute buffers remain dirty — measure), `gpu_layers=0` initially (CPU-only to de-risk Vulkan), temperature from request, stream via `on_token`, poll cancel, reuse cancellation patterns. Define single-context serialization, model load/unload RAM policy, background-generation policy (FGS or abort), disk-space check, first-token timeout tuning.
- Commands (≈5): `list_local_models`, `download_model` (progress events), `import_local_model` (SHA-256), `delete_local_model`, `set_local_model`. Pinned HTTPS manifest for hashes. No raw note text in logs/receipts; receipt records model id + quantization + prompt hash + latency.
- Models: Qwen2.5 1.5B Q4_K_M default (~1 GB), 0.5B Q4 low-RAM (~400 MB); verify Apache-2.0 license for chosen sizes before shipping.
- **Quality gate (new):** offline eval of the six prompts vs a hosted baseline on 0.5B/1.5B — `[needs receipt]` discipline may not survive small models. Do not assume prompt reuse is sufficient.
- **Gate:** unit tests for adapter config; real-device offline (airplane mode) summarization with imported GGUF; cancellation mid-stream; quality gate passed; all prior tests green.
- **Rollback:** feature flag off restores Phase 1; delete imported models; migration must not break desktop DB (add DB migration policy).

### Phase 3 — Platform seams (1 week, after shell works)
- Dictation: on-device `whisper.cpp` default (privacy); cloud `SpeechRecognizer` only opt-in with `supportsOnDeviceRecognition` check; same command signatures.
- Capture: Kotlin share-intent plugin (spike in Phase 1); keep "Save & Summarize". Quick Settings tile only if explicitly in scope (was in diagram but not scope — reconcile).
- Theme: system light/dark; hotkey/tray disabled/notifications on mobile.

### Phase 4 — Distribution & hardening (1 week)
- Android: signed AAB/APK, GitHub Releases + Obtainium; **generate and back up release keystore** (loss breaks sideload updates). Verify 16KB alignment of all `.so`.
- Privacy: backup exclusions asserted; no unexpected network; keys in app-private DB; no raw note text in receipts.
- iOS (separate, Mac-gated, Track B only): `tauri ios init`, signing, TestFlight, iCloud backup exclusion.
- **Gate:** signed artifact installs; backup/network smoke; receipt has no note text; quality gate re-run.

---

## 6. Risk register (audit-informed)

| Risk | Evidence | Mitigation |
|---|---|---|
| Companion server killed by Android | F1 verified | Phase 0.5 spike; `adb reverse` dev path; drop Track A if it fails |
| OS backup uploads keys | F2 | `allowBackup=false` + extraction rules; iOS backup exclusion; gate |
| Wrong permissions layer / runtime flows | F3 | Manifest + runtime requests; Rust-only HTTP |
| `cfg(unix)` true on Android; Cargo deps not gated | F4 | Target-gated Cargo tables; device verification |
| `dvh` unsupported on chrome105 | F5 verified | vh fallback / visualViewport; device WebView check |
| Toolchain/config omissions | F6 verified | JDK/licenses; `bundle.android`; NDK r28+/16KB; udev scope |
| LAN guard vs dev | F7 | `adb reverse`; DNS-rebinding-safe policy if ever changed |
| Cloud STT | F8 | whisper.cpp default; opt-in + label |
| Small-model quality / inference lifecycle | F9 | Offline eval gate; CPU-first; serialization/RAM/background policies |
| Export/capture understated | F10 | SAF/share spike; Kotlin plugin; scope reconciliation |
| mmap overclaim | F11 | "reduces dirty pages"; measure |
| Sequencing on unknown device | F12 | Confirm device before installs; iOS is Track B-only |

---

## 7. Non-goals (preserve DESIGN.md)

No cloud sync/accounts/telemetry; no collaborative editing; no auto-posting; `[needs receipt]` remains the operator's evidence discipline.

---

## 8. Open operator decisions (from audit questions)

1. Phone: OS, Android version, SoC, RAM, WebView version? *(gates everything)*
2. Shipping target: Track A companion or Track B self-contained? *(decide before Phase 1)*
3. Offline dictation required, or cloud STT with explicit consent acceptable?
4. Is export in v1 scope? *(drives SAF/share work)*
5. Keep LAN HTTP guard untouched in v1 (`adb reverse` for dev), or approve the narrow policy change now?
6. Trusted GGUF source + pinned hashes?
7. Sideload-only confirmed? *(16KB alignment still matters)*
8. Mac availability timeline for iOS — and acceptance that iOS is Track-B-only?

---

## 9. Execution receipt / audit trail

- Source snapshot: files under `~/projects/spark` read 2026-11-20; no edits to app source (planning only).
- Artifacts: `docs/SPARK-MOBILE-PLAN.md` (this plan, v2), `docs/SPARK-MOBILE-AUDIT.md` (verbatim audit), `docs/_audit_call.py` (audit harness; removable after archive).
- Audit command: `qwen/qwen4-max:free`, `reasoning_effort=xhigh`, endpoint `https://inference-api.nousresearch.com/v1/chat/completions`, max_tokens 40000. First attempt failed (12k budget consumed entirely by reasoning, no content) — retried with larger cap; second attempt returned 9,794 chars of findings, 12,317 reasoning tokens, cost 0 (free path).
- Verified claims: Tauri `bundle.android.minSdkVersion` (official docs); Android phantom-process/Doze killing (multiple primary guides); `dvh` Chrome 108+/Safari 15.4+ (web.dev/caniuse).
- Not verified: phone details; toolchain install success; llama.cpp binding cross-compile; third-party app claims (accepted as source-reported).
- Rollback: no app source changed; delete the two docs + harness to undo; snapshot still required before implementation.
