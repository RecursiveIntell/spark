# Advisory: Practical Uses for a Local Decision Classifier in Ares

**Date:** 2026-11-20. **Author:** Ares. **Status:** advisory + one live demonstration.
**Scope:** `tev1:0.8b` (~1–2 s, 63.5% benchmark) and `tev1:4b` (~5–30 s depending on load, 73.3%) via Ollama `/v1/systemone`.
**Grounding:** inspected your actual Ares seams — `~/.ares/agent-hooks/kr-classify.py` (existing knowledge-router classifier hook), `~/.ares/semantic-memory.db/claim_ledger.jsonl` (support-state events), `claim-fit-passport-orchestration` skill step 2 (claim classification), claim-ledger MCP tools (`sm_judge_support` writes authoritative support states), one cron job, your receipt directories. Also read `~/Coding/ClaimLedger/docs/EVIDENCE_REQUIREMENTS.md` and `AGENTS.md`, which define the native safe boundary: "Source-span presence proves only that text was mentioned or anchored. It is not support"; deterministic exports default source-span-only claims to `heuristic_only`, never `supported`; **advisory-only output must show purple**.

---

## 0. Verdict

Yes — there are several genuinely useful, low-risk jobs for these models in Ares, and the strongest one is exactly what you suggested: **pre-labeling receipts/claims for later retrieval**. The safe pattern is always the same: the model *suggests* a label with a probability; Ares code validates the label against a closed set and stores it in a **separate advisory field**; a human or a deterministic gate records anything authoritative. Never let a 63–73% classifier write `support_state`, approve a claim, or change authority.

The 0.8B/4B pair maps cleanly onto your existing two-tier pattern: 0.8B for the bulk, escalate to 4B only when confidence is low (<0.55, the threshold already proven in Spark).

---

## 1. Live demonstration on your actual use case (receipt classification)

I ran one `/v1/systemone` request with three typed questions against a representative note:
`state = {"note": "Claim: qwen3.5 0.8b hits 32 tok/s on S3. Evidence: llama-bench log 2026-11-19, sha256 abc123."}`

| Question | Type | 0.8B (1.99 s) | 4B (28 s under load, ~5 s clean) |
|---|---|---|---|
| Claim kind | choice (6 options) | `score_use` @ 0.589 conf, 0.51 | `score_use` @ **0.846** conf, 0.82 |
| Receipt present? | noul | `0.518` (barely above chance) | **`0.898`** |
| Freshness | score (3 levels) | 0.89 level @ 0.10 conf | 1.57 level @ 0.35 conf |

This is the exact profile that justifies the two-model design: **0.8B got the label right but was nearly useless on "is there a receipt?" (0.52); 4B was decisive (0.90).** A 0.55 threshold would escalate this case. Note it still would *not* prove a receipt exists — the model only judged text that *names* one. The actual file/hash check must stay deterministic.

---

## 2. Ranked opportunities for Ares (all advisory)

### 1. Receipt / evidence-artifact pre-labeling — **best fit** (matches your idea)
**Where:** a `pre_llm_call` or post-capture hook next to `kr-classify.py`, or an explicit `/triage` command.
**State:** a compact JSON object: `{title, excerpt, source_path, has_file_hash, timestamps, related_claim_ids}` — not the whole corpus.
**Questions (one request):**
- `artifact_kind` (choice): `benchmark_log`, `source_commit`, `documentation`, `external_source`, `chat_excerpt`, `config_snapshot`, `other`.
- `claims_support_kind` (choice): `direct_measurement`, `tool_output`, `third_party_statement`, `inference`, `none`.
- `looks_stale` (noul) or `freshness` (score): undated / dated-recent / dated-old.
- `review_priority` (score): `routine` → `should_review` → `review_first`.
**Safe:** write a `decision_suggestion` sidecar keyed by content hash (label, probabilities, model, latency); use it to *order* a retrieval list or flag items for your attention. **Unsafe:** writing `support_state=supported` into the claim ledger, setting provenance confidence, or deleting/reclassifying artifacts. `sm_judge_support` and `sm_set_provenance` are authoritative — never call them from this path.
**Gate:** if a deterministic check can answer the question (file hash present, date parseable, path exists), use that instead; the model only labels what deterministic code cannot.

**Recommended suggestion fields (per ClaimLedger's own evidence requirements):**
- `artifact_identity`: stable ID, schema/version, kind (`evidence_bundle`, `source_document`, `retrieval_receipt`, `export_receipt`, `support_admission_receipt`), locator, content digest, digest semantics.
- `claim_and_scope`: candidate claim IDs, atomic claim text, source/span IDs, quoted text, bundle/namespace/jurisdiction scope.
- `candidate_relation`: `mentions`, `supports`, `partially_supports`, `contradicts`, `source_span_anchor_only`, `retrieved_with` — **not interchangeable**. ClaimLedger explicitly says a source-span mention/anchor is not support; deterministic exports default anchor-only to `heuristic_only`.
- `candidate_support_assessment`: suggested relation/state, brief rationale, cited evidence/counterevidence spans, omitted evidence, explicit `unknown/abstain`.
- `provenance_of_classification`: model id/version, prompt/policy version, taxonomy version, inference time, input digests, human/rule check flag. W3C PROV-O (Entity/Activity/Agent) is a sound pattern.
- `time_and_freshness`: source-valid time, recorded time, retrieval time, model time — keep separate; model may *flag* time sensitivity, but dates/validity are deterministic.
- `receipt_execution_facts`: operation, input/output refs+digests, attempt ID, status, degradation, digest semantics — do NOT let model rewrite these.

### 2. Claim-type classification for Claim-Fit Passports — **high value, already a manual step**
**Where:** `claim-fit-passport-orchestration` skill, step 2 currently says "Classify the claim: descriptive, comparative/inferential, score-use, mechanism/human-comparative, protocol/harness, or data-lineage." My live test above used exactly those six options and 0.8B chose `score_use` correctly.
**Safe:** propose the claim type + probabilities so the orchestrator can pre-select which reviewers would be required; the operator confirms. **Unsafe:** skipping a required reviewer or releasing a Passport based on the model's type.
**Gate:** 4B or human confirmation when 0.8B confidence < 0.55 (in my test it was 0.51 → would escalate).

### 3. Query/route pre-classification (extends `kr-classify.py`)
**Where:** the existing hook already writes a route plan to `~/.ares/kr-last-route.json` and is fail-open. A decision model could add a typed `route` (choice: `lookup`, `reasoning`, `code`, `public_claim`, `personal_data`) to help `sm-recall` select graph vs vector vs no retrieval.
**Safe:** advisory route hint, fail-open on timeout/error (the current hook's behavior), never blocks the LLM call.
**Unsafe:** silencing recall, choosing a credential-bearing profile/route, or overriding an explicit operator model choice. Hermes docs warn profile routes inherit credentials/skills/terminal policy — a model must never select those.

### 4. Task / inbox / goal triage
**Where:** sessions/inbox items, cron outputs (e.g. Mention Radar), backlog notes.
**Choice:** `commitment`, `follow_up`, `idea`, `question`, `noise`; **Score:** urgency.
**Safe:** sort/display and "recommend review"; human confirms. **Unsafe:** archive, delete, suppress, or auto-promote a goal.

### 5. Edit-risk hint (complements `cea_graph_predict`)
**State:** compact diff summary: paths touched, operation type, protected-path flags, test names.
**Choice:** `routine`, `review-needed`, `high-risk`, `unknown`.
**Safe:** add a review label / prioritize tests. **Unsafe:** auto-authorize, merge, publish, or waive a required check because the model said "routine." Deterministic policy must independently flag protected paths and destructive ops (your `cea-pre-edit.py` already exists for that).

### 6. Captured-note triage in Spark — **already implemented**
The `decisions.rs` cascade you just approved is the reference implementation of all the above: closed options owned by code, pinned loopback endpoint, input hash, confidence threshold, advisory chip with Dismiss. Reuse that pattern, not a new one.

---

## 3. The hard boundary (do not cross)

| Layer | Who owns it |
|---|---|
| **Suggest** a label, probability, priority | Decision model (0.8B → 4B on ambiguity) |
| **Validate** label ∈ closed set; discard stale answers by content hash | Deterministic code |
| **Record** `support_state`, provenance, authority, publication/readiness gates | Existing governed tools (claim ledger / semantic memory / operator) |
| **Decide** truth, correctness, whether a receipt *really* exists | Deterministic evidence check + human |

A schema-valid answer or high `confidence` is **not** authority. Ollama explicitly says confidence measures distribution concentration, not likelihood of correctness.

**Use ClaimLedger's own vocabulary for the suggestion.** A classifier suggestion maps to `heuristic_only` — never `supported`. If you surface it in a UI, follow the project's color contract: unknown = gray, stale = yellow, **advisory-only = purple**. Store suggestions in a separate `decision_suggestion` namespace with `relation="mentions"` semantics (an anchor to text, not a support judgment).

**ClaimLedger's authority boundary is concrete, not a threshold.** In the Rust crate, candidate discovery is explicitly non-authoritative: `SimilarClaimCandidateV1` must be `candidate_only`, exact-reranked, and `mutates_verification_state: false`; proof packets require verified evidence refs before passing their verification gate. The crate README says the library is not an authorization engine, and candidate discovery does not mutate verification state. The support-state vocabulary preserves `unknown` and `heuristic_only`; `supported`/`partially_supported` are the strong states. In Python ClaimLedger, strong-state admissions require method-specific proof payload or an explicit proof-debt waiver; admission creates a new judgment and transition receipts, rather than silently changing the previous judgment. A hash or valid signature protects/binds bytes under its stated scheme; it does not establish that the artifact's real-world claims are true (RFC 3161 timestamps prove existence, not truth). The semantic-memory MCP exposes `sm_judge_support` with caller-supplied `supported/unsupported/contested/heuristic_only` — this vocabulary differs from ClaimLedger's (`partially_supported`, `contradicted`), and the schema does not enforce evidence refs. An integration must enforce authorization, evidence binding, state mapping, and append/receipt policy around that operation; it must not let a classifier convert its prediction into an authoritative call.

**Use ClaimLedger's own vocabulary for the suggestion.** A classifier suggestion maps to `heuristic_only` — never `supported`. If you surface it in a UI, follow the project's color contract: unknown = gray, stale = yellow, **advisory-only = purple**. Store suggestions in a separate `decision_suggestion` namespace with `relation="mentions"` semantics (an anchor to text, not a support judgment).

## 4. Concrete failure modes if you pre-label evidence with a 63–73% classifier

1. **False "receipt present":** at 0.52 from 0.8B, a note that merely *mentions* a benchmark gets labeled as having evidence; later retrieval surfaces it as backed when it is not. Mitigation: never infer presence from prose; verify path/hash deterministically.
2. **Stale-state confidence:** a suggestion computed before a note is edited remains on the old content. Mitigation: content hash binding and discard-on-change (as in `decisions.rs`).
3. **First-option bias / order sensitivity:** reorder options and test; use a fixed ordering from the canonical enum.
4. **Prompt injection in retrieved notes:** treat `state` as data (Ollama template already instructs this), but verify deterministically; Together has not fully tested injection behavior.
5. **Confusion of confidence with correctness:** a 0.9-confident wrong label is still wrong; keep the human confirmation step for anything consequential.
6. **Automation drift:** once a label is stored, downstream code may treat it as truth. Keep suggestions in a separate `decision_suggestion` namespace with an explicit `advisory` marker and expiry.

---

## 4b. Threshold and rollout policy (from full research brief)

- **Do not treat raw confidence as correctness.** Ollama explicitly distinguishes distribution concentration from probability of being right. For `noul`, a value near 0.5 is an ambiguous answer, not a proof-quality score.
- **Escalate on close competing probabilities, not just low top confidence.** If `claim=0.40`, `idea=0.38` (a near-tie), escalate even if the top value looks acceptable — this is a stronger ambiguity signal than confidence alone (selective-classification risk/coverage research supports this framing).
- **Calibrate per task/model/prompt/option set.** On held-out operator-labeled examples measure error among accepted predictions vs coverage and pick thresholds for a stated risk target. Until that exists, the 0.55 threshold is a provisional default; keep everything advisory.
- **Escalate consequential actions regardless of confidence.** High-impact goals, protected paths, external effects, and any `unknown/none` or out-of-catalog answer go to human review — the 4B is a second-pass reviewer for ambiguous *low-risk* cases, never an authority upgrade.
- **Treat artifact/inbox text as untrusted input.** Prompt-injection resistance is unverified; embedded instructions must never alter the option set, policy, or execution path.
- **Hermes hook integration:** plugins can register `pre_tool_call` hooks; hooks can block or request the existing human-approval gate. Use that surface for edit-risk/pre-flight *suggestions*, but keep deterministic policy as the actual gate.

## 5. What I would build first (smallest useful slice)

A **receipt pre-label hook** in Ares that mirrors the Spark cascade:
1. On capture/autocapture of a note or receipt, build compact state (title, 400-char excerpt, path, hash, dates, related claim ids).
2. Ask 3 questions in one `/v1/systemone` call (artifact kind, support kind, review priority) using 0.8B; escalate any <0.55 answer to 4B.
3. Write `~/.ares/decision_suggestions/<sha256>.json` with `{labels, probabilities, model, latency, created_at, advisory: true}` — **never** into the claim ledger.
4. A future retrieval step may *sort by* review_priority; the operator confirms before any support-state write.
5. Verify with a labeled set of ~20 of your real receipts before trusting the labels for ordering.

## 6. Evidence / receipt

- **Observed locally:** `/v1/systemone` multi-question responses for both models; claim-ledger event shape (`support_state: supported`, `method: agent_judgment`); `sm_judge_support` authoritative description; `kr-classify.py` fail-open pattern; claim-fit step 2; one active cron job.
- **Source-reported:** Ollama confidence semantics, Tev1 accuracy, injected-content caveats (Ollama/Together docs); NIST AI RMF / human-AI interaction, W3C PROV-O, RFC 3161, selective-classification risk/coverage research, and Hermes hook/approval docs surfaced by the research workers (general support for threshold-based escalation and hook surfaces, not a direct Ares measurement).
- **Proposed:** all six use cases and the receipt pre-label hook; no code written for Ares in this task (the Spark cascade remains the only implemented artifact).
- **Rollback:** advisory only; no Ares source or data changed.
