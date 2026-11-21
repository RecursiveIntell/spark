# Draft v3 — Batch Decision Classification for Ares (audited)

**Date:** 2026-11-20. **Author:** Ares. **Status:** design draft, adversarial-audited.
**Supersedes:** the "Definitive Design" v2, which the audit found overclaimed.
**Audit:** `qwen/qwen4-max:free` @ high effort via Nous Portal → `docs/ARES-BATCH-DESIGN-AUDIT.md` (**CONDITIONAL**, F1–F14). All 14 findings addressed below or explicitly deferred as open questions.
**Naming correction:** not "definitive" — several thresholds and host claims remain **unvalidated knobs/hypotheses**.

---

## 0. Verdict

Use a **cron-drained queue** (C+A: hook enqueues hints, cron drains on budget) of advisory classifications. Keep 0.8B as first pass; escalate **gated** cases to independent 4B reclassification; store advisory-only sidecars; never write authority. The authority boundary is sound per the audit; the empirical claims in v2 were partly wrong and are corrected here.

### Corrected empirical basis (F1, F2)
- **Question packing is sublinear, not "strictly linear":** 1 q = 0.71 s; 8 = 3.73 s (0.47 s/q); 64 = 31.11 s (0.486 s/q) — ~1.46× amortization at 64; all 64 answers verified present (no truncation). Packing is still **not** the default because it couples independent decisions and complicates per-item gating/checkpointing — **not** because of throughput.
- **The 4B verification experiment is a hypothesis, not a finding:** the 0.49–0.67 `noul` values are model outputs, not measured accuracy (n=3, no labels). Independent reclassification stays a *design preference* (cross-model anchoring risk per Stechly), to be validated on ≥100 labeled cases (see §5).
- **Option-order sensitivity is real (measured):** 5 rotations of the same 5 options gave 3 distinct labels on a borderline case; the "clear claim" flipped once. I subsequently measured the margins: on the flipped rotation the top probability was 0.36 and the top-two margin 0.081. **My 0.15 margin gate would have caught it** — F3's concern is resolved with data, but see the audit-sample addition below.

---

## 1. Host placement (corrected per F8, F9)

**Measured:** local desktop 16 cores, load ~12, 9.5 Gi used, 14 Gi total, 16 GB disk free. MSI: `i7-6700HQ` (2015, 8 threads, 2.6 GHz), 31 Gi RAM (22 Gi free), 21 Gi disk, Ollama **0.34.4** (<0.35 → no `/v1/systemone`), no tev models, `nvidia-smi` driver/library mismatch (GTX 1070 = Pascal CC 6.1, 8 GB). SSH tunnel exists at `127.0.0.1:11436 → msi:11434`.

**Corrections:**
- Do **not** assume MSI is faster: 22 Gi free RAM removes contention but says nothing about tokens/s; an i7-6700HQ may be slower than the 16-core desktop. Mark all latency claims **unmeasured** until benchmarked on MSI (cold+warm, 0.8B+4B).
- Do **not** assume GPU path: verify Ollama's current CUDA compute-capability floor before expecting GTX 1070 acceleration; CPU fallback is the safe assumption.
- **If** MSI is chosen, run the timer **on MSI** with a systemd unit; a desktop 02:30 cron driving an MSI tunnel still requires the desktop awake — defeating the point. Watch lid-close/suspend/battery/thermal.
- **The "30 s spikes" attribution is untested** (F9): queueing behind agents, keep_alive expiry+4.6 GB reload, or GPU contention are equally plausible. Before asserting causation, capture `/api/ps`, load/unload events, and concurrent request counts during a spike.
- **Build host-agnostic** with `--base-url`; pilot locally at `http://127.0.0.1:11434`.

### Disk audit (read-only; nothing deleted)
- Local: `~/.ares/runs` true usage **116 GB** via single `du -sx` (v2's per-dir sum 112 GB was not double-counted, but **33,603 hardlinked files** mean archival recovery depends on sharing). Top dirs: rsi-tranche 51 G, rsi-remaining 26 G, finish-six 16 G, context-governor-repair 14 G. Plus a 4.6 G emergency DB backup. Per-directory sign-off required — some may be unmerged work.
- MSI: `~/.cache/huggingface` 22 G, largest: Nemotron-9B GGUF 6.1 G, SmolLM2-1.7B 3.2 G, Qwen2.5-1.5B 2.9 G, Qwen3.5-4B-OBLITERATED 2.6 G, TinyLlama 2.1 G, Qwen2.5 0.5B duplicates ~1.9 G. Regenerable by re-download **if unused** (verify against `ollama list`/services first). MSI has 21 G free — no urgency for the 4.6 G tev1:4b pull.

---

## 2. Core design

### 2.1 Enqueue — hook as hint only (F14)
- Enqueue from a **post-turn / out-of-process spool watcher**, not `pre_llm_call` (which can fail closed; "return None" doesn't protect against an exception). If a hook is used, `post_tool_call` return is ignored and safe.
- **Atomic file-per-event** (`write tmp` + `rename`) or `flock` + size-capped single-line writes; `O_APPEND` of multi-KB JSONL is not guaranteed atomic across processes. Add rotation/compaction.
- `id = hash(source_id, content_hash, taxonomy_version)` — content-only ids orphan pending entries on edit; path-only ids collide.
- Filter classifier/cron/advisory-derived sessions; count drops; periodic source reconciliation is the authoritative queue.

### 2.2 Classify — question design and escalation (F4, F10, F11, F12)
- `choice` for exclusive categories with short distinguishing descriptions + explicit `other_unknown`; `noul` only for narrow binary propositions (never "is the claim true"); `score` only for genuinely ordered levels, inspect probabilities not just the average.
- **Canonical option order in production** (comparable/cacheable). For **gated low-margin items**, run a small fixed rotation set as an **instability diagnostic**, mapping each output back to the canonical semantic label. Aggregate **rotation-mean probabilities + per-order label vector + entropy** — not majority vote (a 5×5 rotation is a Latin square; rotation-averaging debiases position, majority vote can amplify a correlated modal bias). Drop the "benchmark-supported majority vote" claim; Pezeshkpour & Hruschka document sensitivity, Zhao et al. is about affine calibration, and the "+8 points/10 orders" figure needs a table cite (open question to auditor — accepted as unverified).
- **Add a 5–10% random audit sample of high-margin items** through full rotation to estimate the gate's false-negative rate (the "clear claim flipped once" case had margin 0.08 — caught by the 0.15 gate, but we need a measured FN rate).
- **Exact/near-exact tie (margin ≤ ε, ε to be calibrated)** → **abstain/escalate**; never accept the API argmax (canonical order + order tie-break = systematic first-listed bias).
- **Escalation triggers:** margin < 0.15 OR confidence < 0.55 OR order instability on gated set OR `other_unknown` OR tie. Escalation = **independent 4B reclassification, blind to the 0.8B answer**. If 4B disagrees → **contested → human review**; never silently promote.
- **These thresholds are arbitrary knobs until calibrated** (F12): Guo et al. predates modern calibration; raw option softmax isn't a correctness probability. AutoMix uses self-verification so it does *not* support rejecting verification — treat it as a motivating question. Require temperature scaling/ECE + risk–coverage curves before thresholds mean anything.

### 2.2a Advisory storage (F6, F7, F10)
Hash **exactly the bytes sent to the model** plus: model **digest** (not mutable tag), Ollama/runtime version, prompt/template version, decoding params (temperature/seed/top_k), permutation-set id + aggregation policy, gate thresholds/policy version, truncation length + text normalization. Resolve excerpt-vs-full-text: classify the **400-char excerpt** and store `context_truncated: true`; hash what was sent.
**Sidecar fields (replacing stale `vote:3/3`):**
```json
{"advisory":true,"candidate_only":true,"mutates_verification_state":false,
 "support_vocabulary":"heuristic_only","relation":"mentions",
 "label":"execution_receipt","order_labels":[...],"rotation_mean_probs":{...},
 "margin":0.08,"gate_reason":"low_margin","confidence":0.36,
 "models":["tev1:0.8b@sha256:..."],"escalation":null,
 "input_hash":"...","taxonomy_version":"v1","schema_version":1,
 "context_truncated":true,"created_at":"...","expires_at":"..."}
```
Atomic write: `tmp + fsync + rename`; dir mode 0700. **Consumers must** recompute current hash, compare `taxonomy_version`/`policy_version` to live constants, and treat mismatch as **absent**; a GC sweep + index table handles stale files (TTL alone does not expire on taxonomy change).

### 2.4 Drain — cron + concurrency (F5, missing items)
- `no_agent` script job with fixed counts-only line: `seen=… classified=… abstained=… duplicate=… stale=… deferred=… contested=… failed=… backlog=…`; invariant `seen = classified+abstained+duplicate+stale+deferred+failed`. Empty tick = no output; nonzero exit = failure.
- **SQLite work ledger** with queued/claimed/completed/retryable/terminal + attempt/last-error; **keyset pagination** (not offsets) + periodic source reconcile. Cursor and outputs in the **same DB** so one transaction suffices; Hermes notepad is only a small resume/debug hint (no cross-store transaction).
- **At-least-once + idempotent keyed upsert** — never claim exactly-once. Claim with `BEGIN IMMEDIATE` + owner/epoch; lease **≥ p99 item time × safety factor** with heartbeat/renewal; write-back guarded by epoch; **keep-first / monotonic revision** on conflict (never last-writer-wins label flips); `flock` single-flight guard against cron/manual overlap; stale-lease reclaim policy.
- **Per-call connect/read timeouts**; check clock between calls with reserve for commit+unload. Stale-lease recovery; dead-letter table; retry policy (attempts/backoff/jitter, retryable vs terminal taxonomy); alerts on backlog/contested-queue growth.
- **Unload guarantee:** `keep_alive=0` in `finally`/`atexit`/SIGTERM handler + post-run `/api/ps` assertion (SIGKILL leaves 4B resident — a known acceptance limitation).
- **Output validation:** distinct terminal/retryable codes for label ∉ closed set, missing/non-normalized probabilities, truncated JSON, HTTP 404 (MSI 0.34.4), tunnel refused vs timeout.
- Prompt-injection containment: excerpt is untrusted; no free-text model rationale reaches prompts/notepad/incident strings (sanitize errors to codes).
- Deletion/tombstone handling: keyset+reconcile on (mtime,id) misses in-place edits preserving mtime and deletions → orphan sidecars; add content re-check.

### 2.5 Advisory influence (missing item)
Labels may **order** retrieval only: never filter/exclude; tie-break only among already-eligible items; capped rank delta; log every rank influence; kill switch consumers honor. Preserve uncertainty and provenance; audit samples **without showing the label** (automation bias: Skitka 1999, Sauer et al. 2008).

---

## 3. Open questions from the audit (unresolved — do not claim validated)

1. Per-rotation margins recorded where needed; "clear claim" flip had margin 0.081 → gate catches it; need full FN-rate sample.
2. 64-question call verified 64/64 answers — amortization real.
3. Classify the 400-char excerpt (documented) with `context_truncated: true`.
4. Model digest / decoding params: **not yet pinned** (need `ollama show` digest + set greedy decoding).
5. MSI CPU = i7-6700HQ 8 threads; tokens/s **unmeasured**; 02:30 job target (desktop vs MSI) undecided.
6. `/v1/systemone` 0.35 minimum: from Ollama docs (tev1 page) — accepted; "+8 pts/10 orders" table cite not verified.
7. "Independent 4B = 0.90": from my earlier probe (1 labeled example) — **not a validated accuracy**.
8. Human reviewer for `contested`, expected volume, and ignored-queue policy — undefined.
9. Sidecar consumers that check hash+taxonomy+TTL — none yet; must be built.
10. Calibration corpus: need **≥200 stratified-by-margin labeled artifacts**, annotator agreement, risk–coverage curve — 20 is insufficient.

---

## 4. Deliverables / acceptance (v3)
- `~/.ares/scripts/decision-batch.py` with `--base-url`, `--max-items`, `--max-seconds`, `--max-escalations`, `--dry-run`, `flock` guard, SIGTERM unload.
- `no_agent` cron job; advisory sidecars; SQLite ledger.
- Acceptance: crash/resume; concurrent-worker safety; lease expiry mid-classify; taxonomy invalidation; tunnel-down; SIGTERM unload; tie→abstain; corrupt JSONL line; 4B unloaded; zero authority writes; all counts reconcile.

## 5. Evidence / receipt
- **Measured locally:** sublinear question-scaling (verified 64/64 answers); option-order rotations + margins; 4B `noul` outputs (hypothesis); MSI hardware/tunnel/Ollama version/driver mismatch; true `du -sx` 116 G + 33,603 hardlinks; desktop load/backlog counts.
- **Audited:** `qwen/qwen4-max:free` @ high effort, CONDITIONAL F1–F14, all addressed above or in open questions.
- **Source-reported:** option-order bias, calibration, selective classification, self-consistency caveats, AutoMix/Stechly (as motivating questions not support), Temporal/AWS/SQLite idempotency, Hermes cron/hooks/notepad docs, automation bias, concept drift.
- **Proposed:** all design choices. No Ares source/data changed. Spark `decisions.rs` cascade remains the only implemented artifact.
- **Rollback:** delete queue/suggestions/ledger/cron job; nothing authoritative written.
