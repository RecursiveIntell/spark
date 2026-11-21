# Advisory: Batch / Idle-Time Architecture for Local Decision Classification in Ares

**Date:** 2026-11-20. **Author:** Ares. **Status:** advisory, grounded in live measurements.
**Question answered:** should classification run per-item or in batches / during downtime, and what is the best design for your use cases?

---

## 0. Verdict

Yes — a **background batch job** is the right shape, and I found a decisive measurement that changes how to build it:

> **Packing more questions into one `/v1/systemone` request gives NO amortization.** Measured on `tev1:0.8b`: 1 question = 0.71 s, 8 = 3.73 s, 32 = 17.24 s, 64 = 31.11 s — strictly linear at ~0.5–0.7 s per question. Input tokens grew linearly too (160 → 10,358). The endpoint scores every question against the full state; it does not share prefill across questions.

So "batch" must mean **a scheduled worker that walks a queue of items one at a time**, not one fat request. This is good news: it is simple, resumable, and naturally idles when there is no work.

**Recommended shape:** a durable queue of candidate artifacts + an idempotent worker + a scheduler that runs it on idle/low-load, with a hard budget per run and append-only advisory suggestions. Never write to the claim ledger from this path.

---

## 1. Sizing: how much work is actually queued?

| Source | Files | Note |
|---|---|---|
| `~/.local/share/cpu-router/receipts-v2/` | 83 | all dated 2026-09-06, historical (from prior worker audit) |
| `~/.ares/context-governor/` | 1,588 | mostly receipt-index internals — **exclude** from classification |
| `~/.ares/audits/` | 437 | candidate |
| `~/.ares/plans/` | 644 | candidate |
| `~/.ares/handoffs/` | 30 | candidate |
| decision-relevant `.jsonl`/receipt JSON (filtered) | 31 | good seed set |

**A sensible first batch is ~50–150 real artifacts**, not thousands. At ~0.7 s/item on 0.8B that is **35–105 s** total — one short background run. Even 1,000 items is only ~12 minutes at 1x. The 4B escalation is the expensive part (~5 s clean, up to 30 s under memory pressure), so **the escalation rate is the real cost driver**, not batch size.

---

## 2. The architecture I recommend

```
                +-------------------------------------------+
                |  Candidate discovery (deterministic)      |
                |  - scan allowlisted dirs, dedupe by hash  |
                |  - skip already-classified digests        |
                +--------------------+----------------------+
                                     | append {id, path, hash}
                                     v
                +-------------------------------------------+
                |  Durable queue  (~/.ares/decision-queue/) |
                |  SQLite or JSONL: pending/done/skipped    |
                |  + content hash, attempt count, timestamps|
                +--------------------+----------------------+
                                     | pull N items (budget)
                                     v
                +-------------------------------------------+
                |  Batch worker (idle-time)                 |
                |  1 item -> 1 /v1/systemone call (0.8B)    |
                |  - validate label in closed set           |
                |  - near-tie / low conf -> 4B escalation   |
                |  - write advisory suggestion sidecar      |
                |  - checkpoint after EVERY item            |
                +--------------------+----------------------+
                                     |
                    +----------------+----------------+
                    |                                 |
           +--------v--------+             +----------v-----------+
           | advisory jsonl  |             | review queue (only  |
           | model, probs,   |             | low-conf / conflict)|
           | hash, expiry    |             | surfaced to operator|
           +-----------------+             +---------------------+
```

### Invariants (non-negotiable)
1. **Deterministic discovery, advisory classification.** The scanner decides *what* to classify; the model only suggests labels.
2. **Idempotency by content hash.** Re-running never duplicates; edit → new hash → old suggestion discarded.
3. **Checkpoint per item.** Crash at item 400 keeps items 1–399. This is the whole reason for a queue rather than a loop over a glob.
4. **Budgeted runs.** `--max-items N`, `--max-seconds S`, `--max-escalations E`. A batch job must be bounded and cancellable.
5. **Advisory-only storage.** `~/.ares/decision_suggestions/` with `"advisory": true`, `heuristic_only` vocabulary, `mentions` semantics. **Never** `sm_judge_support` / `sm_set_provenance` / claim-ledger writes.
6. **Fail-open, never fail-closed.** Model down / timeout / malformed answer → mark `skipped`, leave the artifact untouched.

---

## 3. Scheduling options (ranked for your setup)

### Option A — Hermes cron, scheduled off-hours — **recommended first**
You already have a working cron scheduler (`Mention Radar`, Mondays 08:00) and a `notepad` primitive for durable KV across runs. Create a job like:

```
name: Decision-label batch (advisory)
schedule: 30 2 * * *          # 02:30 daily, off-hours
prompt: Run the decision batch worker with --max-items 100 --max-seconds 300 --max-escalations 10.
        Persist cursor/state in the job notepad. Report counts only; never write claim-ledger state.
```

**Why it fits:** durable execution attempts, incidents, notepad, and one active job proves the scheduler works here. Uses the same infrastructure you already trust.
**Caveat:** 02:30 assumes the machine is awake; cron doesn't detect idle, it just runs at a fixed time.

### Option B — True idle-triggered (lowest load, more setup)
Wrap the worker in a systemd user timer with `ConditionACPower=true` + load guard, or a small daemon that watches `/proc/loadavg` and `upower`:
```
run only when: load1 < 4 AND on AC AND no active Hermes/Ares foreground session
```
**Why:** your box currently shows load ~12 on 16 cores with 9.5 Gi used — a real "downtime" gate matters. The measured 4B worst case (30 s) was caused exactly by running under memory pressure.
**Cost:** more moving parts; not needed until the cron version proves itself.

### Option C — Piggyback on existing hooks (event-driven, small batches)
`kr-classify.py` already runs `pre_llm_call` and is fail-open. Add a *separate* buffered hook that appends candidate artifacts to the queue but **does not classify inline**; the cron worker drains it later.
**Why:** captures items as they appear without adding latency to your actual work — which is the real answer to "not individually."
**Rule:** hook writes to queue only, never calls the model.

**Best combination:** **C + A** — hooks enqueue cheaply, cron drains on a budget. Add B later only if you observe interference.

---

## 4. Per-item request design (what actually goes to the model)

Keep state compact and structured; do **not** send whole files:
```json
{
  "artifact_id": "sha256:...",
  "kind_hint": "file_path suffix",
  "title": "...",
  "excerpt": "first 400 chars",
  "has_digest": true,
  "has_timestamp": true,
  "related_claim_ids": ["..."]
}
```
**Questions (one call per item, 0.8B):**
- `artifact_kind` choice: `execution_receipt`, `test_output`, `source_snapshot`, `plan`, `diagnostic_log`, `other_unknown`
- `retrieval_value` score: `low`, `medium`, `high`
- `needs_review` noul: "Is this artifact's provenance unclear or conflicting?"

**Escalation triggers** (any one → 4B second pass, then human if still ambiguous):
- top choice confidence < **0.55**, OR gap between top two probabilities < **0.15**, OR
- `other_unknown` selected, OR noul ∈ [0.35, 0.65], OR score confidence < 0.2.

These combine the measured separation from your Spark probe (clear ≥0.59, ambiguous ≤0.39) with the research finding that **near-ties are a stronger ambiguity signal than confidence alone**.

---

## 5. Existing things I would reuse (not rebuild)

| You already have | Use it for |
|---|---|
| `hermes cron` + `notepad` + incidents + durable runs | scheduling, cursor, audit trail |
| `~/.ares/agent-hooks/kr-classify.py` (fail-open pattern) | enqueue-only capture hook |
| `decisions.rs` cascade in Spark | exact escalation/validation logic to port |
| `~/.ares/decision_suggestions/` (new, advisory namespace) | purple/heuristic_only sidecars |
| ClaimLedger `candidate_only`, `mutates_verification_state: false`, `heuristic_only` | the vocabulary your suggestions map to |

---

## 6. Practical risks specific to batch mode

1. **Model residency / memory.** Ollama currently keeps `lfm3:1.7b` and `tev1:0.8b` loaded (~2.5 Gi). A batch that loads 4B repeatedly can force evictions and slow everything. Mitigation: **one escalation pass per run**, `keep_alive` short, and run off-hours; unload explicitly after the batch.
2. **Run interference.** A 100-item batch with 20 escalations ≈ 70 s + 100 s = ~3 min; with 30 s escalations under load it can hit 10+ min. Budget and check load before starting.
3. **Queue staleness.** Artifacts edited after enqueue must be re-hashed; skip if digest changed. Use inode+mtime as a cheap pre-check.
4. **Automation bias at scale.** A thousand prefilled "advisory" labels eventually get treated as truth. Mitigation: expiry (`suggestion_expires_at`), purple/advisory marker in every consumer, and never let a suggestion satisfy a required review.
5. **Prompt injection in artifact text.** Treat all content as data; the option set and policy come from code. Never let a batch item change the questions.

---

## 7. Recommended first implementation (smallest safe slice)

1. **Enqueue-only hook** (or a one-off scan script) that writes ~31–150 candidate artifacts into `~/.ares/decision-queue/pending.jsonl`, keyed by hash. No model calls.
2. **Worker script** `~/.ares/scripts/decision-batch.py`:
   - args `--max-items 100 --max-seconds 300 --max-escalations 10 --dry-run`
   - 0.8B one call/item; near-tie/low-conf → 4B; write `~/.ares/decision_suggestions/<hash>.json`
   - checkpoint cursor in the cron notepad; print counts only.
3. **Cron job** at 02:30 daily with the notepad cursor and a "counts only" report.
4. **Pilot:** run `--dry-run` first on 20 items, inspect suggestions, confirm zero claim-ledger writes, then enable.
5. **Acceptance:** crash/restart resumes correctly; re-run dedupes; no suggestion older than N days is consumed; 4B unloaded after run; no unexpected network.

## 8. Evidence / receipt

- **Measured locally:** `/v1/systemone` question-scaling times (1/2/4/8/16/32/64 questions), input-token growth, backlog counts, current Ollama residency, load (12.10 on 16 cores), disk (16 GB free / 97% used), working `hermes cron` with one active job.
- **Source-reported:** Hermes cron notepad/durable runs/incidents; hook fail-open pattern; NIST AI RMF automation-bias guidance; selective-classification risk/coverage framing (from research briefs).
- **Proposed:** the queue + worker + cron design; no Ares source/data changed; the only implemented artifact remains Spark's `decisions.rs` cascade.
- **Rollback:** delete the queue/suggestion dirs and cron job; nothing authoritative was written.
