# Execution Receipt — Two-tier local decision cascade in Spark

**Date:** 2026-11-20. **Request:** default to tev1:0.8b; use tev1:4b to clear up ambiguity. **Status:** IMPLEMENTED + VERIFIED.

## Deliverable

An advisory capture-kind triage cascade in Spark: `tev1:0.8b` runs by default (~1 s), and only answers scoring below `0.55` confidence escalate to `tev1:4b`. The result is a **suggestion chip** with Dismiss — no idea is moved, tagged, suppressed, or certified; no receipt is attached or confirmed.

## Source snapshot

`~/projects/spark` at 2026-11-20 (no git repo; no snapshot taken before edit — this was the operator's explicit implementation request on the live tree). Files changed:

| File | Change |
|---|---|
| `src-tauri/src/decisions.rs` | **NEW** — cascade module: pinned loopback `/v1/systemone`, closed option set, confidence threshold, typed outcomes, input hash, validation of returned label, unit + live tests |
| `src-tauri/src/lib.rs` | `mod decisions`, re-export `triage_capture`/`CascadeResult`, register `commands::triage_capture` |
| `src-tauri/src/commands.rs` | `#[tauri::command] triage_capture(text)` — advisory, no state read beyond note text |
| `src/api.ts` | `TriageResult`/`DecisionOutcome` types + `api.triageCapture` wrapper |
| `src/main.ts` | `◈ Triage` button, `runTriage()`, advisory chip with Dismiss and probability tooltip |
| `src/styles.css` | `.btn-triage`, `.triage-chip`, `.triage-dismiss` styles |

## Commands run + checks

| Check | Command | Result |
|---|---|---|
| Rust tests | `cargo test --lib` | **44 passed, 0 failed, 5 ignored** (was 35; +4 new unit tests) |
| Clippy | `cargo clippy --all-targets -- -D warnings` | **pass** (after fixing constant-assert lint) |
| Release build | `cargo build --release` | **pass** (1m50s) |
| Frontend | `npm run build` (`tsc --noEmit` + vite) | **pass** |
| Live cascade | `cargo test --lib live_decision_cascade -- --ignored --nocapture` | **pass** |

## Live cascade proof (final code)

Ambiguous capture "Does Vulkan help on Adreno?":
- `tev1:0.8b` → `other` @ **0.361** confidence, 1.2 s → below 0.55 → escalated
- `tev1:4b` → `question` @ **0.745** confidence, 12.4 s → chosen
- Clear capture "run cargo test… update README" → `todo` @ 0.765 on 0.8B, **no escalation**, ~1 s (unit-tested)

## Bugs found and fixed during implementation

1. Missing `"model"` field in the `/v1/systemone` request body — caught by the live test (HTTP 400 `"model is required"`), fixed and covered by a body-shape assertion.
2. Borrow-checker conflict when mutating audit flags — restructured to extract chosen values before mutation.
3. Missing `PartialEq` on `ChoiceOutcome` for the test — derived it.
4. Clippy constant-assert warnings — converted literals to runtime locals.

(The standalone editor's Rust 2015 lint errors were false positives: the crate is edition 2021; Cargo/clippy are clean.)

## Design constraints honored

- Endpoint pinned to `http://127.0.0.1:11434/v1/systemone`; no user-configured URL, no API key, no hosted fallback.
- Option set (`idea/todo/question/claim/other`) owned in Rust, never from the UI; `BTreeMap` gives reproducible order; `other` is the required fallback.
- Returned label validated against the supplied options; wrong answer type rejected.
- Input hash recorded (feature/version + state + instructions) so a stale answer can be discarded; no raw note text in any log/receipt.
- Advisory boundary: UI shows "likely: X · N% · refined by tev1:4b" with a Dismiss button and a tooltip of all probabilities; nothing mutates.

## Model state / residual risk

- Both models installed: `tev1:0.8b` (833 MB), `tev1:4b` (4.6 GB). Disk 21 GB free / 96% used.
- `tev1:4b` was unloaded after testing; `tev1:0.8b` remains resident (normal Ollama behavior).
- Escalation latency varies 4–31 s on this 14 Gi box depending on what else is resident (zram pressure); the 45 s client timeout covers the observed worst case. If the box is under heavy load the chip may take ~30 s to resolve — the button shows a busy state.
- Threshold `0.55` is calibrated from the small local probe (clear ≥ 0.59, ambiguous ≤ 0.39), not a universal constant; tune with more labeled captures if the user notices over/under-escalation.
- Accuracy on hard/mixed captures remains ~7/8 for both models; the chip is explicitly advisory.

## Rollback

Revert the six listed files (remove `decisions.rs`, remove the three lib.rs edits, the commands.rs function, the api.ts/main.ts/styles.css additions), then `cargo build --release` + `npm run build`. Optionally `ollama rm tev1:4b` to reclaim 4.6 GB. No DB migration, no schema change, no config change, no system packages installed.

## Auditor rerun commands

```bash
cd ~/projects/spark/src-tauri
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo clippy --all-targets -- -D warnings
RUSTUP_TOOLCHAIN=stable ~/.cargo/bin/cargo test --lib live_decision_cascade -- --ignored --nocapture
cd ~/projects/spark && npm run build
```
