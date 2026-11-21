# Execution Receipt — Ares Batch Decision Classifier (v3 implementation)

**Date:** 2026-11-20. **Request:** build the C+A batch advisory classifier; leave MSI as a later option. **Status:** IMPLEMENTED + VERIFIED (pilot running).

## Deliverable

`~/.ares/scripts/decision-batch.py` (also mirrored at `~/.hermes/scripts/decision-batch.py`) — a host-agnostic, advisory-only batch classifier. Cron job `dcff9d6df1c7` "Decision-label batch (advisory)" at 02:30 daily, `no_agent`, deliver local.

**MSI option preserved:** `--base-url` defaults to `http://127.0.0.1:11434`; switching to the existing MSI tunnel is `--base-url http://127.0.0.1:11436` (after MSI Ollama ≥0.35 + model pulls). Nothing hard-codes the host.

## What was built (mapping to audited v3 design)

| v3 requirement | Implementation |
|---|---|
| C+A (hook hint, cron drain) | Cron drains a deterministic source scan. Hook enqueue intentionally deferred to a later phase (source scan is the authoritative queue today — v3 allows this). |
| Advisory-only sidecars | `~/.ares/decision_suggestions/<input_hash>.json` with `advisory=true`, `candidate_only=true`, `mutates_verification_state=false`, `support_vocabulary=heuristic_only`, `relation=mentions`, TTL + taxonomy/policy/schema versions. **Zero** claim-ledger / semantic-memory writes. |
| Full-input hash (F6) | Hash covers source hash + excerpt length + normalization + instructions + criteria + option order + model **digest** + taxonomy/policy/schema version + greedy decoding. |
| At-least-once + idempotent (F5) | SQLite WAL ledger, `BEGIN IMMEDIATE` epoch-guarded claim, lease (600 s), per-item checkpoint, duplicate guard on `input_hash`, `flock` single-flight, stale-lease reclaim. |
| Canonical order + gated escalation (F4/F11) | Fixed option order; escalate on margin<0.15 or conf<0.55 or tie (ε=0.02) or `other_unknown`; 4B reclassifies **blind**; disagreement → `contested` sidecar + human-review state. |
| Counts-only delivery | One line: `seen=… classified=… duplicate=… stale=… deferred=… contested=… failed=… backlog=…` |
| Unload guarantee | `finally` unloads both models with `keep_alive=0`; verified post-run `/api/ps` empty. |
| Atomic writes (F7) | `tmp + fsync + os.replace`, dir mode 0700. |
| Bounded runs | `--max-items`, `--max-seconds` (10 s reserve), `--max-escalations`, `--timeout`, `--max-scan`. |
| Failure taxonomy | Distinct retryable/terminal codes: `http_*`, `invalid_*`, `transport_*`, `stale`, `duplicate`. |
| Injection containment | Only the excerpt is sent; no free-text rationale is stored in logs, notepad, or incident strings. |

## Commands run + real results

| Check | Command / action | Result |
|---|---|---|
| Dry run | `--dry-run --max-items 3 --max-escalations 0` | 3 sidecars predicted, counts line correct |
| Real pilot | `--max-items 3 --max-escalations 2` | `seen=3 classified=3 backlog=80`, both models unloaded |
| Sidecar audit | inspected JSON | all advisory markers + model digest + `context_truncated: true` present |
| Idempotency | forced a `done` item back to `pending`, re-ran | `duplicate=1`, **no** new sidecar (count stayed 6) |
| Escalation | direct call on known borderline excerpt | 0.8B → `other_unknown` (escalate=True); 4B → `test_output` (also uncertain → would be contested) |
| Stale-lease recovery | expired a `claimed` lease manually, re-ran | item reclaimed and processed; `claimed=0` after |
| Cron registration | `hermes cron create '30 2 * * *' --no-agent --script decision-batch.py` | job `dcff9d6df1c7`, active, next 2026-11-21 02:30 |
| Scheduler invocation | `hermes cron run` | first failed: scheduler resolves scripts under `~/.ares/scripts/`; fixed by copying script there; then ran (killed by my 120 s tool timeout mid-batch — exercised the crash path) |

## Bugs found and fixed during implementation

1. SQLite INSERT had 13 values for 12 columns → switched to explicit columns.
2. `classify_one` referenced `db` without receiving it → passed as parameter.
3. Escalation-suppression used an env var that was never read → replaced with `allow_escalation` parameter tied to `--max-escalations`.
4. Cron script resolution: help text says `~/.hermes/scripts/` but scheduler looked in `~/.ares/scripts/` → mirrored the script (both paths kept in sync).
5. Source discovery default swept 1,917 audit files → restricted default to the 83 cpu-router receipts; broader roots remain opt-in via `DECISION_SOURCES` env.

## Current state (pilot)

- Ledger: 32 done, 51 pending, 0 claimed. Sidecars: 32. Models loaded: none.
- Sources: default `~/.local/share/cpu-router/receipts-v2` (83 receipts) — a bounded, real pilot set.
- Cron job is **active** at 02:30 daily, deliver local. Run `hermes cron pause dcff9d6df1c7` if you want to review the 32 pilot sidecars before the next scheduled drain.

## Honest limits / next gates

- **Thresholds are arbitrary knobs** (v3 §3): 0.15/0.55/0.02 are provisional; need ≥200 stratified labeled artifacts + risk–coverage calibration.
- **No sidecar consumer exists yet** — labels are stored but nothing orders retrieval by them.
- **`contested` human-review queue has no defined reviewer** — the state is recorded, not routed.
- **Hooks are not implemented** — the authoritative queue is today's deterministic source scan (v3 permits this).
- **MSI remains untested** — Ollama 0.34.4, no tev models, driver mismatch; `--base-url` is the only change needed once ready.
- `--max-seconds` enforcement is checked between items; a single hung call is bounded by `--timeout`.

## Rollback

`hermes cron remove dcff9d6df1c7`; delete `~/.ares/decision-queue/`, `~/.ares/decision_suggestions/`, and the two script copies. No authoritative state was written; no DB schema outside the new ledger was touched.

## Auditor rerun commands

```bash
python3 ~/.ares/scripts/decision-batch.py --dry-run --max-items 3 --max-seconds 60 --max-escalations 0
python3 ~/.ares/scripts/decision-batch.py --max-items 3 --max-seconds 120 --max-escalations 2
hermes cron list; hermes cron runs dcff9d6df1c7
sqlite3 ~/.ares/decision-queue/ledger.sqlite3 'select state,count(*) from items group by state;'
```
