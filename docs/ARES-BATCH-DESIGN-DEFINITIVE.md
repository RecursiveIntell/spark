# Definitive Design: Batch Decision Classification for Ares (with MSI offload option)

**Date:** 2026-11-20. **Author:** Ares. **Status:** advisory + empirical experiments.
**Audience:** Josh. This supersedes the earlier batch advisory with hard-won design evidence.
**Audit:** `qwen/qwen4-max:free` @ high effort via Nous Portal → `docs/ARES-BATCH-DESIGN-AUDIT.md` (**CONDITIONAL**, F1–F14). **Superseded by `docs/ARES-BATCH-DESIGN-V3.md`**, which applies all audit corrections; read v3 instead. This document's empirical claims (F1/F2) were partly wrong.

---

## 0. Verdict — the design, not just the use cases

You asked for the *best way* to use these models, not just what to use them on. Three empirical findings determine it:

1. **No request-level amortization.** `/v1/systemone` is strictly linear in questions (1=0.71 s, 64=31 s). Batching means a queue drained item-by-item, never one fat request.
2. **Option order materially changes answers.** Across 5 rotations of the same 5 options, a borderline case produced 3 *different* labels (`question`/`idea`/`claim`), and even a "clear" claim flipped to `other` once. **A single unpermuted call is not trustworthy.**
3. **Verification-style escalation behaves differently from reclassification.** Asking 4B "is the 0.8B label supported?" produced `noul` ≈ 0.49–0.67 — near chance on exactly the ambiguous cases. Independent 4B reclassification earlier gave decisive answers (0.90). So the 4B tier should **re-classify independently**, not validate the 0.8B answer.

**Therefore the best design is:** a cron-drained queue where each item gets a **canonical-order** 0.8B classification; **low-margin cases only** get a small fixed permutation set as an instability diagnostic (mapping outputs back to canonical semantic labels before aggregation); ambiguity (low confidence, near-tie, or order instability) triggers **independent 4B re-classification**; results are advisory sidecars; and if the MSI is made ready, the classifier tier moves there as a dedicated host.

**Self-correction:** an earlier draft of this document proposed permuting every item 3×. Research + my own experiment show that is the wrong default: stable cases stayed stable across 5 rotations; borderline cases flipped. Permutation is a *diagnostic for low-margin cases*, not a universal tax.

---

## 1. The MSI finding (your out-of-band addition)

Observed live:
- MSI is already tunneled: `ssh -L 127.0.0.1:11436:127.0.0.1:11434 msi` → local port 11436 reaches its Ollama. `Host msi → 192.168.50.69, user jstevenson`.
- MSI Ollama = **0.34.4** — below the **0.35 minimum** for `/v1/systemone`. It has **no tev models**.
- MSI hardware: **31 Gi RAM (22 Gi available)**, 21 Gi disk free, GTX 1070.
- `nvidia-smi` currently fails with **driver/library version mismatch** (NVML 580.196); this is a real blocker for GPU inference but not for CPU fallback.

**What this means:** the MSI is the *right* host for a background classifier — dedicated RAM, separate from the 16-core/9.5-Gi-used desktop that caused the 30 s 4B spikes. But three prerequisites: upgrade Ollama ≥0.35, resolve the driver mismatch (or accept CPU-only), and pull the tev models onto it (0.8B ~833 MB; 4B ~4.6 GB — 21 Gi disk is enough).

**Decision rule I recommend:** use the MSI if and only if you want the classifier to be *always available and non-interfering*. If you want zero new setup, the local desktop chain works — just schedule off-hours and budget escalations.

---

## 2. The core design (host-agnostic)

### 2.1 Enqueue (option C) — hook as wake-up hint, not source of truth
A fail-open hook (pattern from your `kr-classify.py`) appends a **bounded record** to `~/.ares/decision-queue/pending.jsonl`. **Return `None` / ignore hook return** — never inject labels into the turn; `pre_llm_call` is a behavior-affecting policy hook that can fail closed, so keep it to a fast `put_nowait`/spool handoff with no model/network call or lock wait. `post_tool_call` return is ignored — use it only for allowlisted successful source tools. Treat the hook as a **wake-up hint**: count drops, filter out classifier/cron sessions and advisory-derived events (no feedback loops), and let the periodic source scan be the authoritative queue.
```json
{"id":"sha256:...","path":"...","excerpt":"first 400 chars","kind_hint":"...","has_digest":true,"has_timestamp":true,"related_claim_ids":[],"enqueued_at":"..."}
```
**No model call in the hook.** Treat artifact text as untrusted data; never let it alter the option set.

### 2.2 Classify each item — the *how* that matters

**Question design:**
- Prefer `choice` for category, with a **closed set + explicit `other_unknown`** and short descriptions.
- Use `noul` only for narrow, explicitly-represented binary questions ("does the state record a digest?"). Never for "is the claim true."
- Use `score` only with ordered, labeled levels and treat the numeric output as a hint, not a category.
- One decision per call; do not pack questions for speed (measured: no benefit).

**Canonicalize the production option order; permute only for diagnosis.** Use a stable, documented order so repeated inputs are comparable and cacheable. Run a small fixed permutation set **only on low-margin cases** and map each output back to the canonical semantic label before aggregation. Majority vote across orders is a *benchmark-supported* robustness technique (Pezeshkpour & Hruschka, NAACL Findings 2024: up to +8 points with 10 orders; Zhao et al., ICML 2021), but it costs calls and agreement can still be confidently wrong — it is an instability diagnostic, not a correctness certificate. Treat a tie/near-tie as uncertainty: the API resolves exact ties by option order, an operational tie-break, not evidence for the first-listed label. This replaces my draft's "permute every item 3×" idea.

**Escalation triggers (any one → independent 4B re-classification, blind to the 0.8B answer):**
- low-margin case producing order instability across the diagnostic permutations, OR top-choice confidence < 0.55, OR top-two probability gap < 0.15, OR `other_unknown` selected.
- Do **not** ask 4B "was 0.8B right?" — measured ~0.49–0.67 acceptance probability on ambiguous cases (near chance), and candidate-aware verification can anchor the verifier (Stechly et al. 2024). If 4B disagrees with 0.8B, mark the item **contested → human review**; never silently promote 4B to truth.
- **Validate escalation by conditional correction value**, not aggregate accuracy: on labeled data measure how often, among gated cases, the 4B is right where 0.8B was wrong vs the reverse. Compare small-only / large-only / selective baselines before trusting the gate (AutoMix, NeurIPS 2024, supports confidence cascades in a different domain).

### 2.2a Disk (your out-of-band request — read-only audit, nothing deleted)
- **Local desktop:** `~/.ares/runs` = **112 GB** across 61 run dirs; top four: `rsi-tranche-20261112` 51 G, `rsi-remaining-20261112` 26 G, `finish-six-20261031` 16 G, `context-governor-repair-20261120` 14 G. Also `state.db.pre-update-emergency-2026-11-13...bak` = **4.6 G**, scratch 3 G, cache 914 M. These are old run clones/DB backups — candidates to archive off-host, **not** delete blindly: some may be unre-merged work (your AGENTS.md says worktrees/dirty trees are intentional). Need your explicit sign-off per directory.
- **MSI:** `~/.cache/huggingface` = **22 G**: Nemotron-9B GGUF 6.1 G, SmolLM2-1.7B 3.2 G, Qwen2.5-1.5B 2.9 G, Qwen3.5-4B-OBLITERATED 2.6 G, TinyLlama 2.1 G, plus several Qwen2.5 0.5B duplicates (~1.9 G). HF models are **regenerable by re-download** and are the lowest-risk cleanup target *if* those models are not actively used; verify against `ollama list`/running services first. Playwright cache 641 M, go-build 225 M also regenerable.
- **Recommendation:** I did not delete anything. If you want space for `tev1:4b` on the MSI (4.6 G, it has 21 G free so no urgency), the safest first candidate is *unused* HF model snapshots after a usage check. On the local box, archiving old `runs/` dirs off-host would recover tens of GB but requires your review of which runs are still live.

### 2.3 Store advisory results
`~/.ares/decision_suggestions/<sha256>.json` where the hash covers the **full decision input** — source text + question text + option descriptions + canonical option order + model id + taxonomy/policy version (a source-text-only hash is insufficient: a question or taxonomy change would otherwise silently reuse stale output). Record queued/claimed/completed/retryable/terminal state, attempts, and last error in SQLite WAL.
```json
{"advisory":true,"support_vocabulary":"heuristic_only","relation":"mentions",
 "label":"execution_receipt","probabilities":{...},"models":["tev1:0.8b"],
 "vote":"3/3","confidence":0.82,"input_hash":"sha256:...","taxonomy_version":"v1",
 "created_at":"...","expires_at":"...","escalation":null}
```
Content-hash keyed → idempotent. TTL + taxonomy version → stale labels expire on taxonomy change. Purple/advisory marker in every consumer; labels may **order** retrieval, never satisfy a review gate.

### 2.4 Drain (option A) — Hermes cron
Use a **`no_agent` script job** (stdout delivered verbatim, empty = silent, nonzero exit = failure recorded). Run the classifier in the script against `--base-url`; keep checkpoints in the **worker-owned SQLite store**, with the Hermes per-job notepad (SQLite KV, ~16 KB/value, injected into prompt) as a **small resume hint only** — no untrusted source text or secrets in it. There is no cross-store transaction between notepad and worker store.

**Checkpoint protocol (order matters):**
1. Work ledger = queue table with stable source IDs and **keyset pagination**, not page offsets; periodically reconcile from source (a cursor alone misses late arrivals behind it).
2. Claim bounded batch with a lease → classify **outside** the DB transaction → transactionally upsert advisory output + mark done/retry/abstain.
3. Advance cursor **only after** outputs and per-item status are durable (crash after commit-before-cursor is safe; cursor-first silently skips work).
4. Treat Hermes `unknown` execution attempts as audit records, not automatic retries — worker idempotency is what makes replay safe.

**Counts-only delivery (one fixed line, no labels/IDs/text):**
```
seen=… classified=… abstained=… duplicate=… stale=… deferred=… failed=… backlog=…
```
Emit nothing on an empty tick; reserve nonzero exit for operational failure (Hermes records incidents). Audit trail = `hermes cron runs` / `incidents`, not the message.

Job at 02:30 daily: `--max-items 50 --max-seconds 300 --max-escalations 5`. Zero claim-ledger/semantic-memory authority writes — ever.

---

## 3. Host placement decision matrix

| | Local desktop (today) | MSI (after setup) |
|---|---|---|
| Latency 0.8B | ~0.7 s (2 s with 3-vote) | unknown; likely similar CPU, faster only if GPU path works |
| 4B under load | 5–30 s (measured spikes from RAM pressure) | 22 Gi free RAM → likely stable ~5 s, no interference |
| Availability | competes with your active agents | dedicated, always there via tunnel |
| Setup cost | zero | Ollama ≥0.35, driver fix or CPU fallback, pull ~5.4 GB models |
| Failure mode | slows your work during batch | SSH tunnel must stay up (already has ControlMaster/keepalive settings) |

**Recommendation:** build host-agnostic with a `--base-url` argument (default `http://127.0.0.1:11434`). Pilot locally. If the MSI setup is worth it to you, switch one flag to `http://127.0.0.1:11436` after upgrading Ollama. Do not block the design on the MSI.

---

## 4. Anti-patterns at scale (baked into the design)

1. **Single-order answers** → fixed by permutation vote.
2. **Verifier-style escalation** → rejected by experiment (near-chance signal).
3. **Automation bias** → advisory-only namespace, purple marker, expiry, labels order-not-decide.
4. **Stale labels** → hash + TTL + taxonomy version; re-classify on edit.
5. **Feedback loops** → hook enqueues only; classification output never re-enqueued and never a model input for other items.
6. **Runaway batches** → per-run item/time/escalation budgets; 4B unloaded after each run.
7. **Model as authority** → never call `sm_judge_support`, `sm_set_provenance`, or claim-ledger writes from this path.

---

## 5. Risks / unknowns

- 3-vote protocol triples 0.8B calls; calibration of the 0.55/0.15 thresholds on *your* real labels is still needed (provisional defaults from the Spark probe).
- 4B rotation behavior measured on one case only; use 1 canonical 4B call initially, then evaluate whether permutation helps there too.
- MSI driver mismatch unresolved; GPU acceleration is not assumed. CPU-only on MSI still fine for background work.
- Qwen4-Max audit of this document may find errors — §9 will record them.

---

## 6. Deliverables / acceptance

- `~/.ares/scripts/decision-batch.py` with `--base-url`, `--max-items`, `--max-seconds`, `--max-escalations`, `--dry-run`.
- Cron job with notepad cursor, counts-only report.
- Advisory sidecars; pilot on 20 labeled real artifacts before trusting for ordering.
- Acceptance: crash/resume correct; re-run dedupes; no authority writes; no stale labels consumed; 4B unloaded; deterministic enqueue only.

## 7. Evidence / receipt

- **Measured locally (this session):** question-scaling times; 5-rotation option-order experiment (3 distinct labels on borderline, clear case flipped once); verification-style 4B `noul` 0.49–0.67; MSI Ollama 0.34.4/no tev/driver mismatch/31 Gi RAM/21 Gi disk; tunnel at 11436; local backlog counts; load ~12/16.
- **Prior verified:** Spark cascade 44 tests/clippy/live pass; no request amortization; near-ties as ambiguity signal (research brief).
- **Source-reported (verified by research workers):** Ollama System One semantics; option-order bias (Pezeshkpour & Hruschka NAACL 2024; Zhao et al. ICML 2021); calibration (Guo et al. ICML 2017); selective classification (Geifman & El-Yaniv NeurIPS 2017); self-consistency caveats (Wang et al. ICLR 2023); conditional-correction cascades (AutoMix NeurIPS 2024); verification caveats (Stechly et al. 2024); idempotency/checkpointing (Temporal, AWS outbox/idempotency, SQLite WAL); Hermes cron/notepad/hook semantics (official docs); automation bias (Skitka 1999; Sauer et al. 2008); concept drift (Gama et al.). These support design *choices*, not a validated threshold for this exact workload.
- **Proposed:** all design choices; no Ares source/data changed.
- **Rollback:** advisory only; delete queue/suggestions/cron job.

## 8. Experiments appendix (raw output preserved in `docs/_batch_design_exp.py`)

Option-order experiment (0.8B, 5 rotations):
```
Vague/borderline   -> question, idea, question, idea, claim   (3 distinct labels)
Mixed todo+claim   -> todo, todo, question, todo, todo        (2 distinct)
Short ambiguous    -> other x5                                (1 distinct)
Clear claim        -> claim, claim, other, claim, claim       (flipped once)
```
Verification-style 4B accept probability: 0.496 / 0.667 / 0.492 — near chance on ambiguity.

## 9. Qwen4-Max audit (pending)
