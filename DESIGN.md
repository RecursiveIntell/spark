# Spark — design specification

**A native Linux idea-capture + one-click LLM summarizer for Josh (Omarchy / Hyprland).**
Status: design + implementation. Author: Ares. Date: 2026-11-19.

---

## 1. The job to be done

Josh constantly generates fragments: a random idea, a half-formed experiment, a cluster of
technologies that might combine ("ESP32-S3 + LSTM + int4 + FreeRTOS"), a thread hook, a
benchmark claim, a TODO. Today these scatter across terminals, `~/projects/*.md`, and chat.

**Spark is one keyboard-first surface where he dumps raw thought, groups it, and presses one
button to get a clean LLM summary / structure / next-step — using a model of his choice,
free by default.** It must feel native to Omarchy (his exact palette + JetBrainsMono), be
fast, work offline via local Ollama, and never lose a thought.

### Acceptance conditions (the stop condition)
1. Type/paste anything → it autosaves instantly (no lost input on crash/quit).
2. One button (or `Ctrl+Enter`) summarizes the current buffer with the selected model, streaming tokens live into a side panel.
3. Model is selectable: local Ollama (zero-config default), NVIDIA NIM (preset `nvidia/nemotron-3.5-lightning-30b-a3b`), and generic OpenAI-compatible hosts.
4. Ideas can be grouped into **clusters**, tagged, searched full-text, and exported to Markdown.
5. Push-to-talk dictation records until stopped and transcribes locally with the configured voxtype/Parakeet Vulkan path.
6. The app follows the live Omarchy palette and JetBrainsMono.
7. A reversible Hyprland `Super+I` installer is available; the user config is never modified automatically.
8. Verified: unit tests, live Ollama end-to-end summary, native launch/layout, CLI capture, and STT record/stop/transcribe pipeline.

### Non-goals (v1)
- No cloud sync / accounts / telemetry. Local-first, single SQLite file.
- No collaborative editing, no mobile, no plugin marketplace.
- No auto-posting to social/public surfaces (publication stays a gated, separate act).
- Not a full PKM/Obsidian replacement — it is a *capture + distill* instrument.

---

## 2. Why this stack (evidence-led)

| Option | Verdict | Reason |
|---|---|---|
| **Tauri v2 (Rust) + vanilla TS** | **CHOSEN** | Josh already builds Tauri 2.11 here (`esp32-fleet-gui`); crates cached; webkit2gtk-4.1 + libsoup3 + jsc present; tiny binary; Rust backend gives typed SQLite + reqwest streaming + real tests. |
| Pure Python (GTK/PySide) | rejected | Heavier runtime, weaker streaming/typing story, no reuse of his Tauri muscle memory. |
| Electron | rejected | ~150MB+ runtime, RAM-heavy on a box already running many agents; against his resource-isolation discipline. |
| Pure Rust egui/iced | rejected | Less polished text editing / markdown rendering than a webview; more UI code for lower UX ceiling. |
| Next.js + Tauri (like fleet-gui) | rejected for v1 | Next 16 here has breaking changes; a dependency-light Vite + vanilla TS frontend builds faster and is fully controllable. |

Frontend: **Vite + TypeScript, no framework** (a few hundred lines of hand-rolled DOM +
CSS). This keeps the bundle tiny, the build deterministic, and the UX fully bespoke.
Markdown rendering via a small, audited renderer (`marked` + DOMPurify) — the only two
runtime JS deps.

Backend: **Rust** — `rusqlite` 0.41 with bundled SQLite/FTS5, `reqwest` (rustls, streaming), `tokio`, `serde`, `uuid`, and maintained `time` for UTC timestamps. Tauri commands are the typed contract between UI and core.

---

## 3. Domain model

```
Cluster  (a "group of things" — e.g. "edge-ai", "thread-ideas", "kv-codec")
  id, name, color, description, created_at, archived

Idea     (one captured buffer — the unit Josh writes into)
  id, cluster_id?, title?, body (raw markdown/text), tags[], pinned,
  created_at, updated_at, source ('app'|'hotkey'|'cli')

Summary  (an LLM distillation attached to an Idea; many per idea = history)
  id, idea_id, mode, provider, model, prompt_hash, content,
  tokens_in?, tokens_out?, latency_ms, created_at, status

Provider (a configured LLM endpoint)
  id, kind ('ollama'|'openai_compat'), name, base_url, api_key?,
  default_model, enabled

Settings (singleton)
  active_provider_id, active_model, active_cluster_id, theme ('omarchy'|...),
  summarize_mode_default, hotkey_enabled
```

SQLite schema with FTS5 over `idea.title/body/tags` (summaries are stored separately, not FTS-indexed).
WAL mode for crash-safety; autosave debounced 250ms; every mutation is a typed command.

### Summarize modes (tailored to Josh's work)
- **Distill** — tight summary: what it is, the core claim, key components. Default.
- **Structure** — turn a brain-dump into: Goal / Components / Open questions / Next step.
- **Cluster** — given several ideas, find the through-line and propose a project name +
  a one-paragraph pitch (his "groups of tech" → a coherent initiative).
- **Thread** — draft a technical thread hook + beats (his ESP32/32.59-tok/s style), with
  explicit "needs receipt" markers where a claim lacks evidence. *Never fabricates numbers.*
- **Critique** — hostile read: weakest assumption, missing proof, what would falsify it.
- **Next actions** — concrete, ordered, bounded next steps with a verification gate each.

Each mode is a versioned system prompt in `prompts.rs`; the prompt hash is stored on the
Summary so a result is reproducible/auditable (fits his evidence-led doctrine).

---

## 4. UX / layout

Three-pane, keyboard-first, flat Omarchy aesthetic:

```
┌──────────────────────────────────────────────────────────────────────────┐
│  ◆ spark            [search…  ⌘K]                 [model ▾] [⚙]            │  header
├───────────────┬──────────────────────────────────┬───────────────────────┤
│ CLUSTERS      │  EDITOR (raw capture)            │  DISTILLATION         │
│  + new        │  ┌────────────────────────────┐  │  [Distill ▾]          │
│  ▸ edge-ai  6 │  │ title (optional)           │  │  ┌─────────────────┐  │
│  ▸ threads  3 │  │                            │  │  │ streamed markdown│  │
│  ▸ kv-codec 2 │  │ body…  (autosaves)         │  │  │ summary here…    │  │
│  ▸ inbox   12 │  │                            │  │  │                  │  │
│               │  └────────────────────────────┘  │  └─────────────────┘  │
│ IDEAS (list)  │  tags: [esp32] [lstm] [+]        │  [Copy] [Save→Idea]   │
│  • idea a     │  ──────────────────────────────  │  [Export .md]         │
│  • idea b     │  [✨ Summarize  ⌃↵]  [mode ▾]    │  history: 3 runs ▾    │
└───────────────┴──────────────────────────────────┴───────────────────────┘
  status: saved · ollama/qwen3.5:0.8b · 1,204 ideas · FTS ready
```

- **Left rail**: clusters (collapsible) + idea list for the active cluster, with pin/archive.
- **Center**: the writing area. Big, calm, monospace. Optional title, free body, tag chips.
  Autosave indicator. `Ctrl+Enter` = summarize. `Ctrl+S` = force save. `Ctrl+N` = new idea.
- **Right**: the distillation panel. Mode dropdown, live-streamed markdown, copy/save/export,
  and a run-history selector (each run records provider/model/latency/prompt-hash).
- **Header**: fuzzy search (`Ctrl+K`), model/provider picker, settings.
- **Quick-capture** (global hotkey): a small centered window — just a textarea + Save +
  "Save & Summarize". `Esc` closes. Writes to the inbox cluster.
- **Empty states** are intentional and calm, never naggy.
- Micro-interactions: subtle 120ms transitions, focus rings in steel `#798186`, the
  summarize button pulses terracotta `#de6145` while streaming. Reduced-motion respected.

### Keyboard map
| Key | Action |
|---|---|
| `Ctrl+Enter` | Summarize current buffer |
| `Ctrl+N` | New idea |
| `Ctrl+K` | Focus search |
| `Ctrl+S` | Force save |
| `Ctrl+Shift+C` | Copy last summary |
| `Ctrl+1..6` | Switch summarize mode |
| `Esc` | Close quick-capture / dialogs |
| `Super+I` (global) | Open quick-capture from anywhere (optional Hyprland bind) |

### Push-to-talk dictation (reuses the existing Omarchy stack)
- The user's current `voxtype 1.2.2` configuration selects the Parakeet engine, `parakeet-ultra-Q4_K_M.gguf`, and `gguf_backend = "vulkan"`; its daemon runs as `voxtype-vulkan` on the AMD RADV GPU.
- Spark records with `pw-record --rate 16000 --channels 1 --format s16` until the user presses the mic button again; there is no app-level duration cutoff.
- Stop finalizes the WAV and invokes `voxtype transcribe <file>`. This reuses the configured model/backend, then deletes the temporary audio and appends the transcript to the current idea.
- No separate speech model, GPU settings, or voxtype config changes are introduced. If voxtype/pw-record are unavailable, the mic is disabled with a clear status.
- Longer-than-default recordings are designed for; the exact upper limit is disk space and the PipeWire process, not an application timer. The full audio is transient, not retained by Spark.

---

## 5. Provider adapters (free-first)

Two LLM adapter paths (Ollama NDJSON + OpenAI-compatible SSE) implemented as functions in `llm.rs`; there is no `LlmProvider` trait in the current implementation.

1. **Ollama** (default, zero-config, offline): `POST {base}/api/chat`, NDJSON stream,
   `GET /api/tags` to list installed models. Verified live on this box (`qwen3.5:0.8b`).
2. **OpenAI-compatible** (OpenRouter / Groq / Gemini / any): `POST {base}/v1/chat/completions`,
   SSE stream, `Authorization: Bearer <key>`. Model list fetched from `/v1/models` when
   available, else free-text. OpenRouter free models use the `:free` suffix.

Provider config is editable in Settings; keys stored in the local SQLite (file perms 0600),
never logged, never sent anywhere but the configured base_url. A "Test connection" button
does a 1-token smoke and reports latency. Default ordering: **Ollama → OpenRouter free →
Groq → Gemini** (local-first; hosted only if he adds a key).

Streaming is emitted to the frontend as Tauri events (`spark://token`, `spark://done`,
`spark://error`) so the UI renders tokens live and can cancel mid-flight.

---

## 6. Tailoring to Josh (from observed evidence)

- **Omarchy-native palette + font** read from his live theme; a "Follow Omarchy theme"
  toggle re-reads `~/.local/state/omarchy/current/theme/colors.toml` on demand.
- **Evidence discipline baked into prompts**: Thread/Critique modes mark unsupported claims
  as "needs receipt" and never invent benchmark numbers — mirrors his public-claim doctrine.
- **Project clustering** matches how he actually works (`edge-ai`, `kv-codec`, `threads`,
  `esp32`); Cluster mode turns scattered tech into a named initiative + pitch.
- **Export to Markdown** into `~/projects` or `~/Markdown` so captures flow into his repos.
- **CLI + hotkey capture** (`spark-cli "idea…"`) fits his terminal-heavy, agent-driven flow;
  agents can pipe ideas in too.
- **Local-first / offline** respects his resource-isolation and privacy posture; no telemetry.
- **Reproducible summaries** (prompt hash + model + latency stored) fit his receipts culture.

---

## 7. Architecture / file map

```
~/projects/spark/
  DESIGN.md                  this spec
  package.json               vite + ts + marked + dompurify + @tauri-apps/api
  vite.config.ts
  index.html
  src/                       frontend (vanilla TS)
    main.ts  state.ts  api.ts  ui/*.ts  styles.css  markdown.ts
  src-tauri/
    Cargo.toml  tauri.conf.json  build.rs  capabilities/default.json
    icons/…
    src/
      main.rs  lib.rs        app wiring, command registration, tray
      db.rs                  SQLite schema, migrations, FTS5, CRUD
      models.rs              typed structs (serde)
      llm.rs                 Ollama + OpenAI-compatible adapters + streaming
      prompts.rs             versioned mode prompts + hash
      commands.rs            Tauri command surface (typed contract)
      theme.rs               read Omarchy colors.toml
      capture.rs             quick-capture window + single-instance + CLI socket
  scripts/
    spark-cli                shell wrapper → unix socket → running app
    install-hotkey.sh        append Hyprland bind (idempotent, reversible)
```

### Verification plan
- `cargo test` (db CRUD + FTS, prompt hashing, provider URL/body building, theme parse).
- Live Ollama summarize smoke through the real `llm.rs` path (not a mock).
- `cargo build` → launch → `grim` screenshot → vision review → iterate on UX.
- Exercise `spark-cli` capture and confirm the idea lands in Inbox; the optional Hyprland hotkey installer remains operator-run and is not applied by the build.
- Final receipt: files, commands, checks passed/failed/skipped, rollback.

### Rollback
Everything lives in `~/projects/spark` + `~/.local/share/spark/spark.db` + one optional
Hyprland bind line. Remove the dir, the data dir, and the bind line to fully undo. No system
packages installed (all GUI libs already present). No commits/pushes without explicit ask.

---

## Deferred design candidate: Jev typed decisions (not part of v1)

The proposal is right about the **architectural boundary**—typed decisions belong in a separate lane, not in the chat/summarize adapter—and its no-mutation, explicit-action guardrails are worth preserving. I am **not adding Jev to v1**. The user’s stated job is capturing and grouping related technologies, not sorting a demonstrated flood of TODOs/questions/claims; the capture-kind triage priority assumes a burden we have not observed. Spark already has local clusters and a `Cluster` summary mode. If real use later shows that manually routing captures is friction, the better first experiment for this user is a user-triggered, post-save cluster-destination suggestion; consider capture-kind triage only if mixed work-item sorting becomes an observed problem.

Adopt these guardrails from the proposal for any future decision lane:
- Keep decisions separate from `llm.rs` chat/summarize providers; no `/chat/completions` shim or substitution with general-purpose Ollama.
- Require separate explicit hosted-decision opt-in and explicit action; disclose the exact text sent off-device, including any candidate snippets. Consent to NVIDIA NIM or another summarization host never transfers to a decision host; review provider retention/data-use terms before enabling. Save first, then request. No automatic move/tag/merge/delete, paid fallback, or truth/evidence certification.
- Bind any response to the hash of the saved text and reject stale or unknown option IDs. Show the returned distribution as an **uncalibrated model output**, not validated confidence. Start with an ephemeral suggestion; defer a receipt table and broader decision framework until a demonstrated use case justifies them. Any later receipt metadata stays separate from `Summary` and excludes raw note text by default.

**Contract correction:** the proposal's example request `questions` arrays with `options`/`question` fields are not the current official OpenCode System One wire format. The official OpenCode Console model documentation describes `questions` as an object keyed by question ID; each Choice uses `type`, `instructions`, and a keyed `criteria` map, while Score uses an ordered `criteria` array. Those proposal examples are normalized design examples only and must not be sent as wire requests. The official docs show `https://opencode.ai/inference/systemone/v1/systemone` and a paid `jev-1.13` example. Availability, authentication requirements, price/expiry, and limits for the proposal's `jev-1.13-free` route are not verified here; do not treat it as permanently free or silently fall back to paid service.

**Gate before implementation:** verify current official endpoint/model/auth/free-tier terms; create local request/response fixtures from the authoritative schema; implement strict typed validation and no-retry timeout behavior; then ask for explicit hosted-data opt-in before any personal note is sent. Until those gates and a later operator decision, Spark v1 remains Ollama/NVIDIA-NIM/OpenAI-compatible summarization plus local capture/FTS only.