# Hostile Audit Report — Spark

**Target:** `/home/sikmindz/projects/spark` (not a git worktree; audited working tree)
**Scope:** entire app — Rust backend (`src-tauri/src/*.rs`), TypeScript frontend (`src/*.ts`), CSS, shell scripts, Tauri config/capabilities, dependency surface.
**Surfaces:** correctness, security, data-loss, privacy, architecture, maintenance.
**Depth:** deep — source review + live runtime observation + build/test evidence + dependency scan.
**Date:** 2026-11-19.
**Method:** independent read-only worker pass + controller line-by-line verification of every finding against current source; live reproduction of the reported user error. No fixes applied (read-only audit contract).

## Baseline
- Build: **pass** (Tauri release, `cargo` 1.100 / edition 2021).
- Tests: **20 passed, 0 failed, 3 ignored** (`cargo test --lib`). Live Ollama full-pipeline and STT record/stop/transcribe tests passed separately.
- Frontend: `tsc --noEmit` clean; Vite build pass.
- `npm audit`: **0 vulnerabilities** (prod and dev).
- `cargo-audit`: **not installed** — RustSec advisory scan is a coverage gap (see Not Audited).
- Hardcoded secrets: none. `unsafe`: none. Shell injection (`shell=True`/`os.system`/`eval`): none. World-writable files: none.
- CSP present: `default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' ipc: http://ipc.localhost`.
- reqwest uses `rustls-tls` (no OpenSSL system dependency).

## Findings summary

| ID | Severity | Surface | Summary |
|----|----------|---------|---------|
| F-01 | **high** | correctness/data-loss | Stale idea reference → "summarize failed: idea not found"; silent no-op autosave/export on a missing idea |
| F-02 | **high** | correctness/data-loss | Autosave loses edits made while a save is in flight (unconditional `dirty=false`) |
| F-03 | **high** | correctness | Stop does not cancel a stalled stream (cancel flag only checked after a chunk arrives) |
| F-04 | **high** | privacy | Quitting during dictation leaves `pw-record` running and recording (no `Drop` cleanup) |
| F-05 | medium | correctness | Truncated provider stream stored as a successful summary (no terminal-marker requirement) |
| F-06 | medium | privacy | Transcriber spawn failure leaves the plaintext WAV on disk (`?` before cleanup) |
| F-07 | medium | correctness | Archiving the active cluster leaves it as the new-idea destination (hidden cluster) |
| F-08 | medium | correctness | Deleting the active provider leaves settings dangling → "provider not found" |
| F-09 | medium | data-loss | Markdown export filename collision overwrites prior exports (second precision + truncating write) |
| F-10 | low | security/DoS | Capture socket `read_line` is unbounded (local memory-exhaustion vector) |
| F-11 | low | correctness | FTS snippet `[`/`]`→`<mark>` replacement can mangle literal brackets / emit stray tags |
| F-12 | low | security | API key sent to any user-configured `base_url` with no scheme/host validation |
| F-13 | informational | maintenance | No automated frontend tests; `cargo-audit` absent; several `unwrap()` on mutex/JSON paths |

---

## F-01 — Stale idea reference breaks summarize/autosave/export (the reported error)
**Severity:** high · **Surface:** correctness / data-loss
**File:** `src/main.ts:326-339` (`openIdea`), `361-386` (`flushSave`), `src-tauri/src/commands.rs:197,312,335`
**Evidence (live):** DB contains only idea `1df15879…`; the UI was displaying idea `eb2c4663…` ("Audit CLI summarize dedupe"), which no longer exists (`SELECT COUNT(*) … WHERE id='eb2c4663…'` → 0). Pressing Summarize calls `summarize` → `get_idea` → `None` → `Err("idea not found")` → toast "summarize failed: idea not found". Reproduced on the running release (PID 60733).
**Root cause:** The in-memory `S.current` is never reconciled with the store. Any path that removes the open idea out from under the UI (external DB edit, or a future multi-window/delete race) leaves a dangling reference. `openIdea` does `if (!idea) return;` (line 329) — a silent no-op that keeps the stale editor. `flushSave`'s `updateIdea` then affects 0 rows but still reports "saved"; export returns "idea not found".
**Consequence:** User-visible hard failure on the primary action; autosave silently persists nothing while showing "saved"; potential loss of whatever is typed into the orphaned buffer.
**Trigger note:** In this session the dangling reference was produced by the auditor deleting test rows directly in SQLite while the app ran. The app has no in-UI path that deletes the *currently open* idea without immediately opening another, so normal single-window use is less likely to hit it — but the app is not resilient to it, and the error message is unactionable.
**Fix direction:** On `get_idea → None` (and on `updateIdea` affecting 0 rows), clear/recover `S.current`: reload the idea list, open the newest idea or create a fresh draft, and surface a clear "this idea no longer exists — started a new draft" notice. Never report "saved" when the update matched no row.
**Acceptance test:** Delete the open idea's row externally, then click Summarize → app recovers to a valid draft (no "idea not found"), and typing autosaves to a real row. `updateIdea` returns/propagates rows-affected so a 0-row update is treated as failure.
**Rollback:** read-only finding; no change made.

## F-02 — Autosave drops edits made during an in-flight save
**Severity:** high · **Surface:** correctness / data-loss
**File:** `src/main.ts:353-386`
**Evidence:** `scheduleSave` sets `S.dirty=true` and a 300ms debounce. `flushSave` snapshots the editor, `await api.updateIdea(...)`, then unconditionally `S.dirty=false` (line 372). If the user types while the request is pending, the new debounce fires `flushSave`, but the earlier resolution sets `dirty=false`, so the newer edit is skipped.
**Consequence:** Silent loss of the most recent keystrokes under normal fast typing + slow IPC/disk.
**Fix direction:** Track a save generation/sequence or re-check dirty after await; only clear `dirty` if no newer edit arrived (compare a monotonically increasing edit counter captured before the await). Re-flush if still dirty.
**Acceptance test:** Hold `updateIdea` pending, edit again, resolve first save, reload idea → second edit present.
**Rollback:** n/a.

## F-03 — Stop cannot cancel a stalled stream
**Severity:** high · **Surface:** correctness
**File:** `src-tauri/src/llm.rs:114-117, 209-212`; `src/main.ts:391-394`
**Evidence:** Both adapters `while let Some(chunk) = stream.next().await { if cancel() {…} }`. The cancel flag is only inspected after a chunk arrives. `startSummarize`'s Stop branch only sets the flag via `cancelSummarize`; it does not end the UI stream. If the provider pauses after a token, generation and the Stop state persist until another chunk or the 300s client timeout.
**Consequence:** Stop appears broken on a slow/hung provider; UI stuck in streaming up to 5 minutes.
**Fix direction:** Race the stream against a cancellation signal (e.g. `tokio::select!` on a `Notify`/watch channel, or abort the request task) so Stop returns promptly; end the UI stream immediately on Stop.
**Acceptance test:** Fixture server emits one token then holds the connection; click Stop → cancellation reported within ~1s, UI returns to idle.
**Rollback:** n/a.

## F-04 — Quit during dictation leaves the microphone recording
**Severity:** high · **Surface:** privacy
**File:** `src-tauri/src/stt.rs:16-20` (`Recording` has no `Drop`); `src-tauri/src/lib.rs:140` (`"quit" => app.exit(0)`)
**Evidence:** `Recording` wraps `std::process::Child`; dropping a `Child` does not kill it. The tray Quit handler calls `app.exit(0)` without `cancel_dictation` (the kill/wait cleanup at `commands.rs:394-401`). Quitting mid-recording leaves `pw-record` capturing audio and writing the WAV after Spark exits.
**Consequence:** Microphone keeps recording after the user believes the app is closed; plaintext audio accumulates on disk. Privacy-relevant.
**Fix direction:** Implement `Drop for Recording` (kill+wait child, remove WAV) and/or call `cancel_dictation` in the quit handler and on window close.
**Acceptance test:** Start dictation, tray Quit → no `pw-record` child remains and no WAV is left in `~/.local/share/spark/dictation/`.
**Rollback:** n/a.

## F-05 — Truncated stream saved as a complete summary
**Severity:** medium · **Surface:** correctness
**File:** `src-tauri/src/llm.rs:134-143, 220-242`; `src-tauri/src/commands.rs:252-270`
**Evidence:** Ollama adapter never requires `done:true`; OpenAI adapter `continue`s on `[DONE]` and returns `Ok` at EOF regardless. `summarize` stores any `Ok` with `status:"ok"`. A cleanly truncated response becomes a saved, apparently complete summary.
**Consequence:** Partial summaries presented as finished; misleading distillation history.
**Fix direction:** Require the terminal marker (`done:true` / `[DONE]`) or a finish_reason; on EOF without it, mark the summary `status:"truncated"` (or return an error) and surface that in the UI.
**Acceptance test:** Fixture sends partial response then closes without terminal marker → summary is flagged truncated, not "ok".
**Rollback:** n/a.

## F-06 — Transcriber spawn failure leaves the WAV behind
**Severity:** medium · **Surface:** privacy
**File:** `src-tauri/src/stt.rs:98-108`
**Evidence:** `output().await.map_err(…)?` (line 105) returns before the cleanup at line 108. A missing/invalid `SPARK_VOXTYPE_BIN` (or spawn error) leaves the plaintext recording in the dictation dir.
**Consequence:** Sensitive audio persists after a failed transcription.
**Fix direction:** Remove the WAV on all exit paths (guard/`Drop`, or cleanup before the `?`).
**Acceptance test:** Record, set `SPARK_VOXTYPE_BIN` to a nonexistent path, stop → no WAV remains.
**Rollback:** n/a.

## F-07 — Archived active cluster still receives new ideas
**Severity:** medium · **Surface:** correctness
**File:** `src/main.ts:182-190` (archive), `341-345` (`newIdea`); `src-tauri/src/db.rs:194-198`
**Evidence:** Archive handler refreshes the visible list but never clears `S.activeCluster`. `newIdea` uses `S.activeCluster ?? "inbox"`. Archived clusters are omitted from `list_clusters`, so new ideas land in a hidden cluster.
**Consequence:** Ideas silently filed into an invisible cluster; user can't find them.
**Fix direction:** On archive, if `S.activeCluster===id`, reset to `null`/`inbox` and persist the setting.
**Acceptance test:** Select non-Inbox cluster, archive it, create idea → `cluster_id` is inbox/null, not the archived id.
**Rollback:** n/a.

## F-08 — Deleting the active provider dangles settings
**Severity:** medium · **Surface:** correctness
**File:** `src-tauri/src/db.rs:399-403`; `src-tauri/src/commands.rs:141-143,195-198`; `src/main.ts:628-633`
**Evidence:** `delete_provider` removes the row (except ollama) without repairing `active_provider_id`. UI allows deleting any non-Ollama provider. Summarize then resolves the stale id → "provider not found".
**Consequence:** Primary action breaks after a routine settings operation until the user manually re-picks a provider.
**Fix direction:** On delete, if the deleted id is active, reset `active_provider_id` to `ollama` (and clear/repair `active_model`).
**Acceptance test:** Make NIM active, delete NIM, summarize → falls back to Ollama, no "provider not found".
**Rollback:** n/a.

## F-09 — Markdown export overwrites prior files
**Severity:** medium · **Surface:** data-loss
**File:** `src-tauri/src/commands.rs:327-330`
**Evidence:** Filename = title slug + `%Y%m%d-%H%M%S` (second precision); `std::fs::write` truncates. Two same-titled ideas exported within one second (or repeated export of one idea) replace the earlier file.
**Consequence:** Silent loss of a previously exported note.
**Fix direction:** Add a uniqueness suffix (idea-id short hash, counter, or sub-second timestamp) and/or use create-new semantics; never truncate an existing export.
**Acceptance test:** Export two same-titled ideas within one second → two distinct files, both intact.
**Rollback:** n/a.

## F-10 — Unbounded capture-socket read
**Severity:** low · **Surface:** security / DoS
**File:** `src-tauri/src/capture.rs:92-99`
**Evidence:** `reader.read_line(&mut line)` with no size cap. The socket is owner-only (0600), so only the local user can connect, but a runaway/buggy local client can send an arbitrarily large line and exhaust memory.
**Fix direction:** Cap the read (e.g. `BufReader::take(MAX_BYTES)`) and reject oversized captures.
**Acceptance test:** Send a >N-MB line → rejected without unbounded allocation.
**Rollback:** n/a.

## F-11 — Search snippet mark substitution can mangle text
**Severity:** low · **Surface:** correctness
**File:** `src/main.ts` (`runSearch`, snippet rendering)
**Evidence:** Snippet is `escapeHtml`'d then `.replace(/\[/g,"<mark>").replace(/\]/g,"</mark>")`. FTS uses `[`/`]` as highlight delimiters, but literal brackets in note text also become marks; unmatched brackets emit stray `<mark>`/`</mark>`.
**Consequence:** Cosmetic corruption of search snippets; not a security hole (input is escaped first).
**Fix direction:** Use a delimiter unlikely to appear in text, or parse FTS snippet markers structurally.
**Acceptance test:** Search a note containing literal `[foo]` → snippet renders brackets literally, highlight only on matched terms.
**Rollback:** n/a.

## F-12 — API key sent to arbitrary configured base_url
**Severity:** low · **Surface:** security
**File:** `src-tauri/src/commands.rs:128-138` (`upsert_provider`), `llm.rs` (bearer auth)
**Evidence:** `base_url` is accepted verbatim (no scheme/host allowlist); the stored key is sent as a Bearer token to whatever URL is configured. A typo or malicious paste exfiltrates the key. Mitigated by: user-entered, local-only, disclosed in settings UI.
**Fix direction:** Validate `https://` (or explicit localhost http) and warn on non-standard hosts; optionally pin known provider hosts.
**Acceptance test:** Entering a non-https/non-localhost URL is rejected or clearly warned before a key is stored/sent.
**Rollback:** n/a.

## F-13 — Maintenance / coverage notes
**Severity:** informational
- No automated frontend tests; all UI behavior verified manually. Regression risk on the async paths above.
- `cargo-audit` not installed → RustSec advisories for the Rust tree not scanned this pass.
- Several `.unwrap()` on mutex locks and `serde_json` paths (`commands.rs`, `db.rs`); a poisoned mutex or malformed internal JSON would panic. Low likelihood, but a hostile input path should not panic the app.
- `lib.rs:123` `app.default_window_icon().unwrap()` — panics if no default icon is configured (currently present).

---

## Critical paths verified sound
- Run-ID correlation: UI assigns the id before invoking summarize (`main.ts:405-420`); Rust registers the cancel flag before network awaits (`commands.rs:213-219`). The earlier streaming race is fixed.
- SQL: all statements use bound parameters; foreign keys ON; summary cascade on idea delete; FTS triggers cover insert/update/delete (`db.rs`). `PRAGMA integrity_check` = ok; no orphan summaries observed.
- Storage permissions: data dir 0700, DB 0600, capture socket 0600 (`db.rs:28-39`, `capture.rs:72`).
- Markdown rendering sanitizes generated HTML with DOMPurify before insertion (`src/markdown.ts:7-11`); note fields escaped via `escapeHtml` before `innerHTML`.
- No hardcoded secrets, no `unsafe`, no shell injection, CSP set, reqwest on rustls.
- CLI `--summarize` produces exactly one summary (duplicate-listener fix verified live).

## Not audited / coverage gaps
- Long-duration dictation accuracy/limits (only short real recordings exercised).
- NIM credentials are configured and the Settings UI displayed `Test connection: ok`; no audit note was summarized through NIM. The Rust/OpenAI-compatible provider behavior was exercised with Ollama and local fixtures, not a user note sent to NIM.
- Frontend concurrency fault injection for F-02 (the generation/serialized-save logic is in place, but no deterministic delayed-IPC browser test harness exists yet).
- RustSec advisory scan completed: zero vulnerabilities after upgrading bundled SQLite; 6 transitive/optional maintenance/unsoundness warnings remain (chrono optional lock entry, proc-macro-error, zbus_names, zvariant, zvariant_derive, glib 0.18.5 via Tauri/GTK). See remediation addendum.
- Hyprland hotkey installer not executed (user config untouched); `spark --capture` IPC tested.

## Auditor handoff — rerun commands
```
cd ~/projects/spark/src-tauri
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib live_full_pipeline -- --ignored --nocapture
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib live_record_stop_transcribe -- --ignored --nocapture
cd ~/projects/spark && npx tsc --noEmit && npm run build && npm audit
```
**Rollback:** the original audit pass was read-only. The subsequent remediation phase changed source, Cargo.lock, and build artifacts; see the addendum below. The F-01 live error was triggered when the earlier audit cleanup directly deleted its own test row while Spark remained open. The user's GPT-model note was preserved; final DB integrity verified `ok`.

## Remediation addendum (2026-11-19)

| Finding(s) | Status | Evidence |
|---|---|---|
| F-01 stale idea / "idea not found" | **Fixed + isolated live repro passed** | Backend update returns missing-row error; UI checks before summarize and re-homes orphaned text. In isolated XDG DB, delete the open row, Ctrl+Enter → new row recovered and summary saved. |
| F-02 autosave race | **Fixed; stress-test gap remains** | Writes serialized; edit generation guards in-flight saves; pin edits increment generation; delete waits for pending saves. No deterministic browser/IPC delay injection yet. |
| F-03 stalled Stop | **Fixed + unit tested** | Cancellation polled during request/headers and every 150ms during stream; tests cover pending request and silent stream. UI Stop returns immediately. |
| F-04 quit/hide while recording | **Fixed; live Drop test passed** | `Recording::Drop` kills/reaps and removes WAV; Quit releases recording; window close/Escape blocked while recording. Live child-stop/WAV-removal test passed. |
| F-05 truncated stream | **Fixed + local SSE fixture tests** | Ollama `done:true`, OpenAI `[DONE]`/finish_reason tracked; `length` marked incomplete; UI visibly warns. Partial SSE fixture => truncated; complete SSE fixture => complete. |
| F-06 spawn failure leaves WAV | **Fixed + regression test** | Transcription helper removes WAV on success and spawn failure; test uses nonexistent transcriber and confirms file removal. |
| F-07 archived cluster destination | **Fixed in UI** | Archiving active cluster resets active cluster to All and persists setting before refresh. |
| F-08 active provider deletion | **Fixed transactionally + DB test** | DB delete resets active provider to Ollama and clears model in the same transaction; regression test passes. |
| F-09 export overwrite | **Fixed + regression test** | UTC millisecond filename + idea-id prefix + `create_new`/collision counter; prior file never truncated. |
| F-10 capture socket size | **Fixed + tests** | 1 MiB bounded read; valid message and oversized-line tests pass. |
| F-11 snippet bracket mangling | **Fixed + DB test** | FTS uses rare `⸢ ⸥` delimiters; literal `[brackets]` preserved and hit markers tested. |
| F-12 credential URL validation | **Fixed + tests** | HTTPS required; HTTP restricted to loopback; rejects plain-HTTP remote and unsupported schemes. |

**Final verification after remediation:** `cargo test --lib`: **35 passed, 0 failed, 4 ignored**; `cargo clippy --all-targets -- -D warnings`: pass; `npx tsc --noEmit` + `npm run build`: pass; `npm audit`: 0 vulnerabilities; optimized Tauri release build: pass. Live Ollama stream/full pipeline, Parakeet Vulkan record/stop, Drop cleanup, and isolated F-01 recovery all passed.

**RustSec dependency result:** `cargo-audit` scanned 522 lockfile dependencies: **0 vulnerabilities** after upgrading `rusqlite` to 0.41.1 / `libsqlite3-sys` 0.39.1 (patched SQLite 3.54.1; declared Rust floor raised to 1.89). Six warnings remain: unmaintained `proc-macro-error`, `zbus_names`, `zvariant`, `zvariant_derive`; `glib 0.18.5` unsound iterator advisory transitively via Tauri/GTK; `chrono` appears only as an optional lockfile dependency via `serde_with` (not in the current target's `cargo tree`). No direct chrono use remains. These are not reported as exploitable app defects; they remain dependency/upstream maintenance risk.

**Remaining acceptance debt:** no deterministic browser test that injects a delayed `update_idea` response to stress F-02; long-duration dictation accuracy was not benchmarked. NIM is configured and its Settings UI test previously showed `OK`, but no audit note was sent through NIM. Hyprland config was not modified; the optional key binding remains operator-installable. Temporary audit test rows were removed; the real user note remains present and SQLite integrity is clean.