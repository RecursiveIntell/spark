// Spark — main application. Vanilla TS, no framework.
import { api, onToken, onDone, onError, onCaptured, onDictationCloseBlocked, onDictationHotkeyStarted, onDictationHotkeyTranscribing, onDictationHotkeyStopped, onDictationHotkeyError, onWakeWordRecordingStarted, onWakeWordTranscribing, onWakeWordTranscribed, onWakeWordError, type Cluster, type Idea, type IdeaListItem, type Summary, type ProviderView, type Settings, type ModelInfo, type ThemePalette } from "./api";
import { renderMarkdown, escapeHtml } from "./markdown";
import { runWithMissingSummaryRecovery, saveRetryTarget, singleFlightByKey } from "./summary-recovery";
import { onQuitRequested, onQuitCancelled } from "./api";

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------
const S = {
  clusters: [] as Cluster[],
  ideas: [] as IdeaListItem[],
  activeCluster: null as string | null, // null = all ideas
  current: null as Idea | null,
  summaries: [] as Summary[],
  shownSummaryIdx: 0,
  providers: [] as ProviderView[],
  models: [] as ModelInfo[],
  settings: null as Settings | null,
  modes: [] as [string, string][],
  mode: "distill",
  streaming: false,
  deleting: false,
  runId: null as string | null,
  ignoredRuns: new Set<string>(),
  streamText: "",
  recording: false,
  dictationBusy: false,
  dictationSession: null as string | null,
  dictationTarget: null as string | null,
  pendingDictation: new Map<string, Set<string>>(),
  recStart: 0,
  recTimer: 0 as unknown as ReturnType<typeof setInterval>,
  saveTimer: 0 as unknown as ReturnType<typeof setTimeout>,
  dirty: false,
  editGen: 0,
  saveInFlight: null as Promise<string> | null,
  ideaCount: 0,
};

const $ = <T extends HTMLElement = HTMLElement>(sel: string) => document.querySelector(sel) as T;

// ---------------------------------------------------------------------------
// theme
// ---------------------------------------------------------------------------
async function applyTheme() {
  try {
    const t: ThemePalette = await api.getTheme();
    const r = document.documentElement.style;
    r.setProperty("--bg", t.background);
    r.setProperty("--bg-darker", t.darker_background);
    r.setProperty("--bg-lighter", t.lighter_background);
    r.setProperty("--fg", t.foreground);
    r.setProperty("--fg-bright", t.bright_foreground);
    r.setProperty("--accent", t.accent);
    r.setProperty("--highlight", t.highlight);
    r.setProperty("--selection", t.selection);
    r.setProperty("--muted", t.muted);
  } catch { /* keep defaults */ }
}

// ---------------------------------------------------------------------------
// toast + live region announcer
// ---------------------------------------------------------------------------
function announce(msg: string) {
  const region = document.getElementById("status-announcer");
  if (region) { region.textContent = msg; }
}

function toast(msg: string, err = false) {
  announce(msg);
  let wrap = document.querySelector(".toast-wrap") as HTMLElement;
  if (!wrap) {
    wrap = document.createElement("div");
    wrap.className = "toast-wrap";
    document.body.appendChild(wrap);
  }
  const el = document.createElement("div");
  el.className = "toast" + (err ? " err" : "");
  el.textContent = msg;
  el.setAttribute("role", "alert");
  wrap.appendChild(el);
  setTimeout(() => el.remove(), 3200);
}

// ---------------------------------------------------------------------------
// main layout
// ---------------------------------------------------------------------------
function buildMainLayout() {
  $("#app").innerHTML = `
    <div class="header">
      <div class="brand"><span class="spark-glyph">✦</span> spark</div>
      <input class="search" id="search-box" placeholder="search ideas…  (Ctrl+K)" readonly />
      <div class="spacer"></div>
      <div class="model-picker">
        <select id="provider-select" title="LLM provider"></select>
        <select id="model-select" title="model"></select>
        <button class="ghost icon" id="btn-settings" title="Settings">⚙</button>
      </div>
    </div>
    <div class="body">
      <div class="rail">
        <div class="rail-section-title">clusters <button class="ghost icon" id="btn-new-cluster" title="New cluster">+</button></div>
        <div class="cluster-list" id="cluster-list"></div>
        <div class="rail-section-title">ideas <button class="ghost icon" id="btn-new-idea" title="New idea (Ctrl+N)">+</button></div>
        <div class="idea-list" id="idea-list"></div>
      </div>
      <div class="editor-pane">
        <input class="editor-title" id="editor-title" placeholder="title (optional)" />
        <textarea class="editor-body" id="editor-body" placeholder="Dump the idea here. Raw is fine — fragments, tech clusters, half-thoughts.&#10;&#10;Ctrl+Enter to distill · mic to dictate"></textarea>
        <div class="tag-row" id="tag-row"></div>
        <div class="editor-toolbar">
          <button class="primary btn-summarize" id="btn-summarize">✦ Summarize <span class="kbd-hint" style="opacity:.7;font-weight:400">⌃↵</span></button>
          <button class="ghost btn-triage" id="btn-triage" title="Request a local, advisory capture-kind suggestion">Suggest kind</button>
          <select id="mode-select" title="summarize mode"></select>
          <button class="icon btn-mic" id="btn-mic" title="Dictate (parakeet on your GPU)">🎙</button>
          <span class="rec-timer" id="rec-timer"></span>
          <button class="ghost icon" id="btn-pin" title="Pin idea">📌</button>
          <button class="ghost icon" id="btn-delete" title="Delete idea">🗑</button>
          <span class="save-state" id="save-state"></span>
        </div>
        <div class="triage-result" id="triage-result" role="status" aria-live="polite" hidden></div>
      </div>
      <div class="distill-pane">
        <div class="distill-header">
          <span class="distill-title">distillation</span>
          <select id="history-select" title="run history"></select>
        </div>
        <div class="distill-body" id="distill-body"></div>
        <div class="distill-footer">
          <span class="run-meta" id="run-meta"></span>
          <button class="ghost" id="btn-copy-summary">Copy</button>
          <button class="ghost" id="btn-export-md">Export .md</button>
        </div>
      </div>
    </div>
    <div class="statusbar">
      <span><span class="dot" id="status-dot"></span><span id="status-provider">…</span></span>
      <span id="status-count"></span>
      <div class="right">
        <span id="status-dictation"></span>
        <span>local-first · no telemetry</span>
      </div>
    </div>
    <div class="overlay hidden" id="search-overlay">
      <div class="dialog">
        <input class="search-input" id="search-input" placeholder="Search ideas… (Esc to close)" />
        <div class="search-results" id="search-results"></div>
      </div>
    </div>
    <div class="overlay hidden" id="settings-overlay">
      <div class="dialog">
        <div class="dialog-header"><span>Settings</span><button class="ghost icon" id="settings-close">✕</button></div>
        <div class="dialog-body" id="settings-body"></div>
        <div class="dialog-footer"><button id="settings-done">Done</button></div>
      </div>
    </div>
    <div class="overlay hidden" id="cluster-overlay">
      <div class="dialog" style="width:min(420px,92vw)">
        <div class="dialog-header"><span id="cluster-dialog-title">New cluster</span><button class="ghost icon" id="cluster-close">✕</button></div>
        <div class="dialog-body">
          <div class="settings-row"><label style="width:80px">Name</label><input id="cluster-name" style="flex:1" placeholder="e.g. edge-ai" /></div>
          <div class="settings-row"><label style="width:80px">Color</label><input id="cluster-color" type="color" value="#798186" style="width:60px;padding:2px" /></div>
          <div class="settings-row"><label style="width:80px">About</label><input id="cluster-desc" style="flex:1" placeholder="optional description" /></div>
        </div>
        <div class="dialog-footer"><button class="primary" id="cluster-save">Create</button></div>
      </div>
    </div>
  `;
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------
function renderClusters() {
  const el = $("#cluster-list");
  const allActive = S.activeCluster === null;
  let html = `<div class="cluster-item ${allActive ? "active" : ""}" data-cluster="">
    <span class="cluster-dot" style="background:var(--accent)"></span>
    <span class="cluster-name">All ideas</span><span class="cluster-count">${S.ideaCount}</span></div>`;
  for (const c of S.clusters) {
    html += `<div class="cluster-item ${S.activeCluster === c.id ? "active" : ""}" data-cluster="${c.id}" title="${escapeHtml(c.description)}">
      <span class="cluster-dot" style="background:${escapeHtml(c.color)}"></span>
      <span class="cluster-name">${escapeHtml(c.name)}</span>
      <span class="cluster-count">${c.idea_count}</span></div>`;
  }
  el.innerHTML = html;
  el.querySelectorAll(".cluster-item").forEach((item) => {
    item.addEventListener("click", () => {
      const id = (item as HTMLElement).dataset.cluster || null;
      S.activeCluster = id;
      void api.setSetting("active_cluster_id", id ?? "");
      void loadIdeas();
      renderClusters();
    });
    item.addEventListener("contextmenu", (ev) => {
      ev.preventDefault();
      const id = (item as HTMLElement).dataset.cluster;
      if (!id || id === "inbox") return;
      const c = S.clusters.find((x) => x.id === id);
      if (!c) return;
      if (confirm(`Archive cluster "${c.name}"? (ideas are kept, moved to All)`)) {
        void api.archiveCluster(id).then(async () => {
          // F-07: never keep an archived cluster as the new-idea destination.
          if (S.activeCluster === id) {
            S.activeCluster = null;
            await api.setSetting("active_cluster_id", "");
            await loadIdeas();
          }
          await refreshClusters();
        });
      }
    });
  });
}

function renderIdeas() {
  const el = $("#idea-list");
  if (S.ideas.length === 0) {
    el.innerHTML = `<div class="distill-empty" style="padding:18px 8px">No ideas yet.<br>Ctrl+N to capture one.</div>`;
    return;
  }
  el.innerHTML = S.ideas.map((i) => {
    const title = i.title || i.preview.slice(0, 40) || "Untitled";
    const tags = i.tags.slice(0, 3).map((t) => `<span class="tag-mini">${escapeHtml(t)}</span>`).join("");
    const sum = i.summary_count > 0 ? `<span class="sum-badge">✦${i.summary_count}</span>` : "";
    return `<div class="idea-item ${S.current?.id === i.id ? "active" : ""}" data-idea="${i.id}">
      <div class="idea-title">${i.pinned ? '<span class="pin">📌</span>' : ""}${escapeHtml(title)}</div>
      <div class="idea-preview">${escapeHtml(i.preview)}</div>
      <div class="idea-meta">${tags}${sum}</div>
    </div>`;
  }).join("");
  el.querySelectorAll(".idea-item").forEach((item) => {
    item.addEventListener("click", () => void openIdea((item as HTMLElement).dataset.idea!));
  });
}

function renderTags() {
  const row = $("#tag-row");
  const tags = S.current?.tags ?? [];
  row.innerHTML = tags.map((t, i) =>
    `<span class="tag-chip">${escapeHtml(t)}<span class="tag-x" data-tag="${i}">✕</span></span>`
  ).join("") + `<input class="tag-input" id="tag-input" placeholder="+ tag" />`;
  row.querySelectorAll(".tag-x").forEach((x) => {
    x.addEventListener("click", () => {
      if (!S.current) return;
      S.current.tags.splice(Number((x as HTMLElement).dataset.tag), 1);
      renderTags();
      scheduleSave();
    });
  });
  const inp = $("#tag-input") as HTMLInputElement;
  inp.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && inp.value.trim()) {
      ev.preventDefault();
      if (!S.current) return;
      const t = inp.value.trim().replace(/^#/, "");
      if (!S.current.tags.includes(t)) S.current.tags.push(t);
      renderTags();
      scheduleSave();
      ($("#tag-input") as HTMLInputElement).focus();
    }
  });
}

function renderModes() {
  const sel = $("#mode-select") as HTMLSelectElement;
  sel.innerHTML = S.modes.map(([id, label]) => `<option value="${id}">${label}</option>`).join("");
  sel.value = S.mode;
}

function renderProviderPicker() {
  const psel = $("#provider-select") as HTMLSelectElement;
  psel.innerHTML = S.providers.map((p) =>
    `<option value="${escapeHtml(p.id)}">${escapeHtml(p.name)}${p.kind === "openai_compat" && !p.has_key ? " (no key)" : ""}</option>`
  ).join("");
  if (S.settings) psel.value = S.settings.active_provider_id;
  renderModelPicker();
}

function renderModelPicker() {
  const msel = $("#model-select") as HTMLSelectElement;
  const active = S.settings?.active_model ?? "";
  if (S.models.length === 0) {
    msel.innerHTML = `<option value="${escapeHtml(active)}">${escapeHtml(active || "default model")}</option>`;
    return;
  }
  msel.innerHTML = S.models.map((m) => `<option value="${escapeHtml(m.id)}">${escapeHtml(m.label)}</option>`).join("");
  if (active && S.models.some((m) => m.id === active)) msel.value = active;
}

function renderDistill() {
  const body = $("#distill-body");
  const meta = $("#run-meta");
  const hist = $("#history-select") as HTMLSelectElement;

  if (S.streaming) {
    hist.innerHTML = `<option>streaming…</option>`;
    body.innerHTML = `<div class="md md-cursor">${renderMarkdown(S.streamText || "…")}</div>`;
    body.scrollTop = body.scrollHeight;
    meta.textContent = "streaming";
    return;
  }
  if (S.summaries.length === 0) {
    hist.innerHTML = `<option>no runs yet</option>`;
    body.innerHTML = `<div class="distill-empty"><span class="glyph">✦</span>Press <b>Summarize</b> (or Ctrl+Enter)<br>to distill this idea with your model.<br><br>Dictate with 🎙 — transcribed locally<br>on your GPU via parakeet.</div>`;
    meta.textContent = "";
    return;
  }
  hist.innerHTML = S.summaries.map((s, i) =>
    `<option value="${i}">${s.mode} · ${new Date(s.created_at).toLocaleString()} </option>`
  ).join("");
  hist.value = String(S.shownSummaryIdx);
  const s = S.summaries[S.shownSummaryIdx];
  body.innerHTML = `<div class="md">${renderMarkdown(s.content)}</div>`;
  const tok = s.tokens_out != null ? ` · ${s.tokens_out} tok` : "";
  const incomplete = s.status === "truncated" ? "⚠ INCOMPLETE · " : "";
  meta.textContent = `${incomplete}${s.provider}/${s.model} · ${(s.latency_ms / 1000).toFixed(1)}s${tok} · ${s.prompt_hash}`;
}

function renderStatus() {
  const p = S.providers.find((x) => x.id === S.settings?.active_provider_id);
  const m = S.settings?.active_model || "(auto)";
  $("#status-provider").textContent = p ? `${p.name} · ${m}` : "no provider";
  $("#status-count").textContent = `${S.ideaCount} ideas · FTS ready`;
}

function setSaveState(state: "saved" | "saving" | "dirty" | "") {
  const el = $("#save-state");
  el.className = "save-state " + (state === "saving" ? "saving" : state === "saved" ? "saved" : "");
  el.textContent = state === "saved" ? "saved" : state === "saving" ? "saving…" : state === "dirty" ? "unsaved" : "";
}

// ---------------------------------------------------------------------------
// data loading
// ---------------------------------------------------------------------------
async function refreshClusters() {
  S.clusters = await api.listClusters();
  S.ideaCount = await api.countIdeas();
  renderClusters();
  renderStatus();
}

let listGeneration = 0;
async function loadIdeas() {
  const generation = ++listGeneration;
  const ideas = await api.listIdeas(S.activeCluster);
  if (generation !== listGeneration) return;
  S.ideas = ideas;
  renderIdeas();
}

let selectionGeneration = 0;
async function openIdea(id: string) {
  if (S.dictationBusy || S.streaming || S.deleting) { toast("Finish the active operation before switching ideas.", true); return; }
  const generation = ++selectionGeneration;
  invalidateTriageResult();
  const editGeneration = S.editGen;
  await flushSave();
  if (S.dirty || generation !== selectionGeneration) return;
  const idea = await api.getIdea(id);
  if (generation !== selectionGeneration || S.dirty || S.dictationBusy || S.streaming || S.deleting || editGeneration !== S.editGen) return;
  if (!idea) {
    toast("Idea no longer exists; current editor retained.", true);
    return;
  }
  const summaries = await api.listSummaries(idea.id);
  if (generation !== selectionGeneration || S.dirty || S.dictationBusy || S.streaming || S.deleting || editGeneration !== S.editGen) return;
  S.current = idea;
  S.summaries = summaries;
  S.shownSummaryIdx = 0;
  ($("#editor-title") as HTMLInputElement).value = idea.title;
  ($("#editor-body") as HTMLTextAreaElement).value = idea.body;
  renderTags();
  renderIdeas();
  renderDistill();
  setSaveState("saved");
}

async function newIdea() {
  if (S.dictationBusy || S.streaming || S.deleting) { toast("Finish the active operation before creating an idea.", true); return; }
  await flushSave();
  if (S.dirty) return;
  const idea = await api.createIdea({ cluster_id: S.activeCluster ?? "inbox", source: "app" });
  await refreshClusters();
  await loadIdeas();
  await openIdea(idea.id);
  ($("#editor-body") as HTMLTextAreaElement).focus();
}

// ---------------------------------------------------------------------------
// autosave
// ---------------------------------------------------------------------------
function scheduleSave() {
  if (!S.current) return;
  S.dirty = true;
  S.editGen++; // F-02: any edit during an in-flight save must survive
  setSaveState("dirty");
  clearTimeout(S.saveTimer);
  S.saveTimer = setTimeout(() => void flushSave(), 300);
}

let triageRequestSerial = 0;

function invalidateTriageResult() {
  triageRequestSerial++;
  const button = document.querySelector("#btn-triage") as HTMLButtonElement | null;
  if (button) button.disabled = false;
  const result = document.querySelector("#triage-result") as HTMLElement | null;
  if (result) {
    result.hidden = true;
    result.replaceChildren();
  }
}

async function suggestCurrentKind() {
  const result = $("#triage-result");
  const button = $("#btn-triage") as HTMLButtonElement;
  if (!S.current) {
    result.textContent = "Select an idea before requesting a suggestion.";
    result.hidden = false;
    return;
  }

  const serial = ++triageRequestSerial;
  const ideaId = S.current.id;
  const editGeneration = S.editGen;
  button.disabled = true;
  result.textContent = "Saving note before local suggestion…";
  result.hidden = false;

  try {
    await flushSave();
    if (serial !== triageRequestSerial || S.current?.id !== ideaId) return;
    if (S.dirty) {
      result.textContent = "The note could not be saved; no suggestion was requested.";
      return;
    }
    const saved = await api.getIdea(ideaId);
    if (!saved) {
      result.textContent = "This idea no longer exists. Reopen or recover it before requesting a suggestion.";
      return;
    }
    const snapshot = { title: saved.title, body: saved.body };
    const text = snapshot.title.trim() ? `${snapshot.title}\n\n${snapshot.body}` : snapshot.body;
    if (!text.trim()) {
      result.textContent = "Add some note text before requesting a suggestion.";
      return;
    }

    result.textContent = "Asking the local decision model…";
    const suggestion = await api.triageCapture(ideaId, saved.updated_at);
    const editorTitle = ($("#editor-title") as HTMLInputElement).value;
    const editorBody = ($("#editor-body") as HTMLTextAreaElement).value;
    if (serial !== triageRequestSerial || S.current?.id !== ideaId) return;
    if (S.editGen !== editGeneration || editorTitle !== snapshot.title || editorBody !== snapshot.body) {
      result.textContent = "The note changed while the suggestion was running. Request a fresh suggestion.";
      return;
    }

    const heading = document.createElement("strong");
    heading.textContent = suggestion.abstained ? "No reliable suggestion" : `Suggested kind: ${suggestion.choice}`;
    const details = document.createElement("span");
    details.textContent = suggestion.escalation_failed ? "Local advisory · escalation unavailable" : suggestion.second ? `Local advisory · ${suggestion.first.model}: ${suggestion.first.choice} · ${suggestion.second.model}: ${suggestion.second.choice}` : `Local advisory · uncalibrated model output · ${suggestion.model_used}`;
    const dismiss = document.createElement("button");
    dismiss.type = "button";
    dismiss.className = "ghost icon triage-dismiss";
    dismiss.textContent = "Dismiss";
    dismiss.addEventListener("click", invalidateTriageResult, { once: true });
    result.replaceChildren(heading, details, dismiss);
  } catch (error) {
    if (serial === triageRequestSerial) {
      result.textContent = `Local suggestion unavailable: ${String(error)}`;
    }
  } finally {
    if (serial === triageRequestSerial) button.disabled = false;
  }
}

async function flushSave(): Promise<void> {
  // Serialize writes. A caller that needs a stable state (switch/delete/export)
  // waits for the current write, then drains any newer dirty generation.
  if (S.saveInFlight) {
    const inFlight = S.saveInFlight;
    try {
      await inFlight;
      await Promise.resolve(); // allow the owning flush to publish the committed revision
    } catch {
      // The owning flush reports the failure. A waiter must not create an
      // unhandled rejection or turn a failed write into an immediate retry loop.
      return;
    }
    if (S.dirty) return flushSave();
    return;
  }
  if (!S.current || !S.dirty) return;
  const idea = S.current;
  const gen = S.editGen;
  const snapshot = {
    id: idea.id,
    title: ($("#editor-title") as HTMLInputElement).value,
    body: ($("#editor-body") as HTMLTextAreaElement).value,
    tags: [...idea.tags],
    cluster_id: idea.cluster_id,
    pinned: idea.pinned,
    expected_updated_at: idea.updated_at,
    dictation_sessions: [...(S.pendingDictation.get(idea.id) ?? [])],
  };
  idea.title = snapshot.title;
  idea.body = snapshot.body;
  setSaveState("saving");
  const write = api.updateIdea(snapshot);
  S.saveInFlight = write;
  let recoveredId: string | undefined;
  try {
    idea.updated_at = await write;
    const pending = S.pendingDictation.get(idea.id);
    for (const session of snapshot.dictation_sessions) pending?.delete(session);
    if (pending?.size === 0) S.pendingDictation.delete(idea.id);
    const idx = S.ideas.findIndex((i) => i.id === snapshot.id);
    if (idx >= 0) {
      S.ideas[idx].title = snapshot.title;
      S.ideas[idx].preview = snapshot.body.split(/\s+/).join(" ").slice(0, 120);
      S.ideas[idx].pinned = snapshot.pinned;
      renderIdeas();
    }
    if (S.editGen === gen && S.current?.id === snapshot.id) {
      S.dirty = false;
      setSaveState("saved");
    } else {
      S.dirty = true;
      setSaveState("dirty");
    }
  } catch (err) {
    const msg = String(err);
    if (msg.includes("idea not found")) {
      const recovered = await recoverMissingIdea(idea);
      if (recovered && S.current?.id === recovered.id) recoveredId = recovered.id;
    } else {
      S.dirty = true;
      setSaveState("dirty");
      toast(`save failed: ${msg}`, true);
    }
  } finally {
    if (S.saveInFlight === write) S.saveInFlight = null;
  }
  const retryId = saveRetryTarget(
    snapshot.id,
    S.current?.id,
    S.editGen !== gen,
    recoveredId,
  );
  if (S.dirty && retryId && S.current?.id === retryId) return flushSave();
}

/// F-01: re-home an orphaned buffer into a new idea so nothing typed is lost.
const recoverMissingIdeaOnce = singleFlightByKey(
  async (_ideaId: string, orphan?: Idea): Promise<Idea | null> => {
    if (!orphan) return null;
    return recoverMissingIdeaInner(orphan);
  },
);

async function recoverMissingIdea(orphan: Idea): Promise<Idea | null> {
  if (S.current?.id !== orphan.id) return null;
  return recoverMissingIdeaOnce(orphan.id, orphan);
}

async function recoverMissingIdeaInner(orphan: Idea): Promise<Idea | null> {
  if (S.current?.id !== orphan.id) return null;
  const editGen = S.editGen;
  const title = ($("#editor-title") as HTMLInputElement).value;
  const body = ($("#editor-body") as HTMLTextAreaElement).value;
  let fresh: Idea;
  try {
    fresh = await api.createIdea({
      cluster_id: orphan.cluster_id ?? S.activeCluster ?? "inbox",
      title, body, tags: orphan.tags, source: "app", dictation_sessions: [...(S.pendingDictation.get(orphan.id) ?? [])],
    });
  } catch (err2) {
    setSaveState("dirty");
    toast(`recovery failed: ${err2}`, true);
    return null;
  }

  S.pendingDictation.delete(orphan.id);
  const canAdopt = S.current?.id === orphan.id;
  if (canAdopt) {
    S.current = fresh;
    S.dirty = S.editGen !== editGen;
    S.summaries = [];
    S.shownSummaryIdx = 0;
    setSaveState(S.dirty ? "dirty" : "saved");
  }
  try {
    await refreshClusters();
    await loadIdeas();
    renderIdeas();
    if (canAdopt) renderDistill();
  } catch (err2) {
    toast(`idea recovered, but refreshing the list failed: ${err2}`, true);
  }
  if (canAdopt) {
    toast("the previous idea no longer existed — your text was saved to a new idea");
  } else {
    toast("the previous idea no longer existed — your text was saved separately; the current selection was left unchanged");
  }
  return fresh;
}

// ---------------------------------------------------------------------------
// summarize
// ---------------------------------------------------------------------------
async function startSummarize() {
  return startSummarizeAttempt(false);
}

async function startSummarizeAttempt(recoveryAttempted: boolean) {
  if (S.streaming) {
    // F-03: return the UI to idle immediately; tell the backend to stop.
    const rid = S.runId;
    if (rid) {
      S.ignoredRuns.add(rid);
      // Bound the set if a provider never emits a terminal event.
      setTimeout(() => S.ignoredRuns.delete(rid), 60_000);
    }
    endStream();
    renderDistill();
    if (rid) void api.cancelSummarize(rid).catch(() => {});
    return;
  }
  if (!S.current) { await newIdea(); }
  await flushSave();
  if (!S.current || S.dirty) return;

  // Snapshot the selected identity and editor text before the first async call.
  // The backend lookup is authoritative; a UI preflight would only add another
  // check/use race and cannot prevent deletion between commands.
  const requestedIdea: Idea = { ...S.current, tags: [...S.current.tags] };
  const title = ($("#editor-title") as HTMLInputElement).value;
  const body = ($("#editor-body") as HTMLTextAreaElement).value;
  const text = title.trim() ? `${title}\n\n${body}` : body;
  if (!text.trim()) {
    toast("nothing to summarize — write or dictate something first", true);
    return;
  }

  const result = await runWithMissingSummaryRecovery({
    requestIdeaId: requestedIdea.id,
    selectedIdeaId: () => S.current?.id,
    alreadyRecovered: recoveryAttempted,
    recover: () => recoverMissingIdea(requestedIdea),
    getIdeaId: (idea) => idea.id,
    run: async (ideaId) => {
      if (!S.current || S.current.id !== ideaId) {
        throw new Error("the selected idea changed before summarization started");
      }
      const currentTitle = $("#editor-title") as HTMLInputElement;
      const currentBody = $("#editor-body") as HTMLTextAreaElement;
      const currentText = currentTitle.value.trim()
        ? `${currentTitle.value}\n\n${currentBody.value}`
        : currentBody.value;
      if (!currentText.trim()) throw new Error("nothing to summarize — the buffer is empty");

      S.streaming = true;
      S.streamText = "";
      // Generate the id before invoke: stream events may arrive during await.
      const runId = crypto.randomUUID();
      S.runId = runId;
      const btn = $("#btn-summarize");
      btn.classList.add("streaming");
      btn.innerHTML = "◼ Stop";
      renderDistill();
      try {
        await api.summarize({
          idea_id: ideaId,
          text: currentText,
          mode: S.mode,
          provider_id: S.settings?.active_provider_id,
          model: ($("#model-select") as HTMLSelectElement).value || undefined,
          run_id: runId,
        });
      } catch (error) {
        S.ignoredRuns.add(runId);
        setTimeout(() => S.ignoredRuns.delete(runId), 60_000);
        if (S.runId === runId) { endStream(); renderDistill(); }
        throw error;
      }
    },
  });

  switch (result.kind) {
    case "completed":
    case "recovered":
      return;
    case "selection-changed":
      toast("your idea was recovered, but the current selection changed; select the recovered idea to summarize it", true);
      return;
    case "recovery-failed":
      if (result.recoveryError !== undefined) {
        toast(`recovery failed: ${result.recoveryError}`, true);
      } else if (S.current?.id !== requestedIdea.id) {
        toast(`summarize failed for the previous selection: ${result.error}`, true);
      }
      // A create failure is already surfaced by recoverMissingIdea.
      return;
    case "failed":
      toast(`summarize failed: ${result.error}`, true);
      return;
  }
}

function endStream() {
  S.streaming = false;
  S.runId = null;
  const btn = $("#btn-summarize");
  btn.classList.remove("streaming");
  btn.innerHTML = `✦ Summarize <span class="kbd-hint" style="opacity:.7;font-weight:400">⌃↵</span>`;
}

// ---------------------------------------------------------------------------
// dictation
// ---------------------------------------------------------------------------
async function appendDictation(text: string, target: string | null, sessionId: string) {
  if (!text.trim()) return;
  if (!target || S.current?.id !== target) {
    await api.createIdea({ cluster_id: "inbox", body: text, source: "dictation-recovery", dictation_sessions: [sessionId] });
    await refreshClusters();
    await loadIdeas();
    toast("Dictation preserved in Inbox; original target unavailable.");
    return;
  }
  const ta = $("#editor-body") as HTMLTextAreaElement;
  const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
  ta.value += sep + text;
  const pending = S.pendingDictation.get(target) ?? new Set<string>();
  pending.add(sessionId);
  S.pendingDictation.set(target,pending);
  scheduleSave();
  await flushSave();
}
async function toggleDictation() {
  if (S.recording && S.dictationSession) {
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording");
    btn.textContent = "🎙";
    btn.disabled = true;
    $("#status-dictation").textContent = "transcribing on GPU…";
    try {
      const res = await api.stopDictation(S.dictationSession);
      await appendDictation(res.text,S.dictationTarget,res.session_id);
      if (!res.text) toast("no speech detected");
    } catch (err) {
      toast(`dictation failed: ${err}`, true);
    } finally {
      S.dictationBusy = false;
      S.dictationSession = null;
      S.dictationTarget = null;
      btn.disabled = false;
      $("#status-dictation").textContent = "";
    }
    return;
  }
  // start
  if (S.dictationBusy) return;
  if (!S.current) await newIdea();
  S.dictationBusy = true;
  S.dictationTarget = S.current?.id ?? null;
  selectionGeneration++;
  try {
    const session = await api.startDictation();
    S.dictationSession = session.session_id;
    S.recording = true;
    S.recStart = Date.now();
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.add("recording");
    btn.textContent = "◼";
    S.recTimer = setInterval(() => {
      const s = Math.floor((Date.now() - S.recStart) / 1000);
      $("#rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
    }, 500);
    $("#status-dictation").textContent = "● recording — press 🎙 again to stop";
  } catch (err) {
    S.dictationBusy = false;
    S.dictationSession = null;
    S.dictationTarget = null;
    toast(`cannot record: ${err}`, true);
  }
}

// ---------------------------------------------------------------------------
// search palette
// ---------------------------------------------------------------------------
let searchHits: { id: string }[] = [];
let searchSel = 0;

function openSearch() {
  $("#search-overlay").classList.remove("hidden");
  const inp = $("#search-input") as HTMLInputElement;
  inp.value = "";
  $("#search-results").innerHTML = `<div class="search-empty">Type to search titles, bodies, and tags.</div>`;
  inp.focus();
}
function closeSearch() { $("#search-overlay").classList.add("hidden"); }

let searchGeneration = 0;
async function runSearch(q: string) {
  const generation = ++searchGeneration;
  const box = $("#search-results");
  if (!q.trim()) {
    box.innerHTML = `<div class="search-empty">Type to search titles, bodies, and tags.</div>`;
    searchHits = [];
    return;
  }
  const hits = await api.search(q);
  if (generation !== searchGeneration) return;
  searchHits = hits.map((h) => ({ id: h.idea.id }));
  searchSel = 0;
  if (hits.length === 0) {
    box.innerHTML = `<div class="search-empty">No matches.</div>`;
    return;
  }
  box.innerHTML = hits.map((h, i) => {
    const snip = escapeHtml(h.snippet).replace(/⸢/g, "<mark>").replace(/⸥/g, "</mark>");
    return `<div class="search-hit ${i === 0 ? "selected" : ""}" data-idx="${i}">
      <div class="hit-title">${escapeHtml(h.idea.title || h.idea.preview.slice(0, 50) || "Untitled")}</div>
      <div class="hit-snippet">${snip}</div></div>`;
  }).join("");
  box.querySelectorAll(".search-hit").forEach((el) => {
    el.addEventListener("click", () => {
      const idx = Number((el as HTMLElement).dataset.idx);
      void openIdea(searchHits[idx].id);
      closeSearch();
    });
  });
}

// ---------------------------------------------------------------------------
// settings
// ---------------------------------------------------------------------------
async function openSettings() {
  $("#settings-overlay").classList.remove("hidden");
  S.settings = await api.getSettings(); // always re-read persisted settings
  await renderSettings();
}
function closeSettings() { $("#settings-overlay").classList.add("hidden"); }

async function renderSettings() {
  const body = $("#settings-body");
  const providers = await api.listProviders();
  S.providers = providers;
  const cards = providers.map((p) => `
    <div class="provider-card" data-provider="${escapeHtml(p.id)}">
      <div class="p-head">
        <span class="p-name">${escapeHtml(p.name)}</span>
        ${p.legacy_key ? '<span class="p-kind">Legacy key: Save to migrate</span>' : ""}
        <span class="p-kind">${p.kind === "ollama" ? "local" : "openai-compatible"}</span>
        <span class="spacer"></span>
        ${p.id !== "ollama" ? `<button class="ghost icon p-delete" title="Remove provider">🗑</button>` : ""}
      </div>
      <div class="provider-grid">
        <label>Base URL</label><input class="p-url" value="${escapeHtml(p.base_url)}" />
        <label>Model</label><input class="p-model" value="${escapeHtml(p.default_model)}" placeholder="default model id" />
        ${p.kind === "openai_compat" ? `<label>API key</label><input class="p-key" type="password" placeholder="${p.has_key ? "•••••••• (stored — leave blank to keep)" : "paste key"}" />` : ""}
      </div>
      <div class="provider-actions">
        <button class="p-save">Save</button>
        ${p.has_key ? '<button class="p-clear-key">Clear stored key</button>' : ''}
        <button class="p-test">Test connection</button>
        <span class="test-result"></span>
      </div>
    </div>`).join("");

  body.innerHTML = `
    <div class="settings-section">
      <h3>LLM providers</h3>
      <label><input type="checkbox" id="allow-remote-inference" ${S.settings?.allow_remote_inference ? "checked" : ""}> Allow requests to providers outside explicit loopback IP addresses</label>
      <p style="font-size:11px;color:var(--muted)">Hosted inference can transmit note content and provider credentials to the configured service. This is disabled by default. For local inference use 127.0.0.1 or [::1].</p>
      ${cards}
      <button id="add-provider">+ Add OpenAI-compatible provider</button>
      <button id="retry-secret-cleanup">Retry retired key cleanup</button>
      <div style="font-size:11px;color:var(--muted);margin-top:8px">
        Presets: NVIDIA NIM (integrate.api.nvidia.com/v1), OpenRouter (openrouter.ai/api/v1, use :free models),
        Groq (api.groq.com/openai/v1), Gemini (generativelanguage.googleapis.com/v1beta/openai).
        New keys are stored in Linux Secret Service (install secret-tool and unlock your keyring). Save existing providers to migrate legacy keys. Old backups may still contain historical keys; rotate those keys if necessary.
      </div>
    </div>
    <div class="settings-section">
      <h3>Appearance</h3>
      <div class="settings-row">
        <input type="checkbox" id="follow-theme" ${S.settings?.follow_omarchy_theme ? "checked" : ""} />
        <label for="follow-theme">Follow Omarchy theme (reads live colors.toml)</label>
        <button class="ghost" id="reload-theme">Reload now</button>
      </div>
    </div>
    <div class="settings-section">
      <h3>Dictation</h3>
      <div style="font-size:12px;color:var(--fg-bright)" id="dictation-info">checking…</div>
    </div>
    <div class="settings-section">
      <h3>Wake word</h3>
      <div class="settings-row">
        <label>Status</label>
        <span id="ww-status" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
      </div>
      <div class="settings-row">
        <input disabled type="checkbox" id="ww-enabled" ${S.settings?.wake_word_enabled ? "checked" : ""} />
        <label for="ww-enabled">Enable "Hey Spark" wake-word detection</label>
      </div>
      <div class="settings-row">
        <label>Enrolled model</label>
        <span id="ww-model" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
      </div>
      <div class="settings-row">
        <button class="ghost" id="ww-enroll" disabled>Enroll "Hey Spark" (record 3-8 samples)…</button>
      </div>
      <div class="settings-row">
        <button class="ghost" id="ww-start" disabled>Start listener</button>
        <button class="ghost" id="ww-stop">Stop listener</button>
      </div>
      <div style="font-size:11px;color:var(--muted)">Unavailable: the previous implementation detects audio energy, not the phrase. Activation and enrollment are disabled until a real phrase detector is verified.</div>
    </div>
    <div class="settings-section">
      <h3>Global shortcuts</h3>
      <div class="settings-row">
        <label>Quick Capture</label>
        <span id="sc-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-sc">Change…</button>
      </div>
      <div class="settings-row">
        <label>Dictation (hold)</label>
        <span id="dh-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-dh">Change…</button>
      </div>
      <div class="settings-row">
        <label>Dictation (toggle)</label>
        <span id="dt-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-dt">Change…</button>
      </div>
      <div class="settings-row">
        <label for="dictation-hotkey-mode">Dictation behavior</label>
        <select id="dictation-hotkey-mode">
          <option value="hold" ${S.settings?.dictation_hotkey_mode !== "toggle" ? "selected" : ""}>Hold to talk (press to record, release to transcribe)</option>
          <option value="toggle" ${S.settings?.dictation_hotkey_mode === "toggle" ? "selected" : ""}>Toggle to talk (press to start, press again to stop)</option>
        </select>
      </div>
      <div style="font-size:11px;color:var(--muted)">The desktop portal asks you to choose a key. It is active only while this Spark process runs; click Change again after restarting Spark. Spark does not edit Hyprland bindings.</div>
    </div>
    <div class="settings-section">
      <h3>Trash</h3>
      <p>Restore deleted ideas, or permanently purge their stored revisions and summaries.</p>
      <div id="trash-list">Loading…</div>
    </div>
    <div class="settings-section kbd-help">
      <h3>Keyboard</h3>
      <table>
        <tr><td><kbd>Ctrl+Enter</kbd></td><td>Summarize / stop stream</td></tr>
        <tr><td><kbd>Ctrl+N</kbd></td><td>New idea</td></tr>
        <tr><td><kbd>Ctrl+K</kbd></td><td>Search</td></tr>
        <tr><td><kbd>Ctrl+S</kbd></td><td>Force save</td></tr>
        <tr><td><kbd>Ctrl+Shift+C</kbd></td><td>Copy summary</td></tr>
        <tr><td><kbd>Ctrl+1…6</kbd></td><td>Switch mode</td></tr>
        <tr><td><kbd>Super+I</kbd></td><td>Quick capture (portal)</td></tr>
        <tr><td><kbd>Super+Shift+D</kbd></td><td>Dictation hold (portal)</td></tr>
        <tr><td><kbd>Super+Alt+D</kbd></td><td>Dictation toggle (portal)</td></tr>
      </table>
    </div>`;

  const trash = body.querySelector("#trash-list") as HTMLElement;
  try {
    const entries = await api.listTrash();
    trash.replaceChildren();
    if (!entries.length) trash.textContent = "Trash is empty.";
    for (const [id,title,deletedAt] of entries) {
      const row = document.createElement("div");
      row.className = "settings-row";
      const label = document.createElement("span");
      label.textContent = (title || "Untitled idea") + " · " + new Date(deletedAt).toLocaleString();
      const restore = document.createElement("button");
      restore.textContent = "Restore";
      restore.onclick = async () => {
        try { await api.restoreIdea(id); await refreshClusters(); await loadIdeas(); await renderSettings(); }
        catch (err) { toast("Restore failed: " + String(err),true); }
      };
      const purge = document.createElement("button");
      purge.textContent = "Purge";
      purge.onclick = async () => {
        if (!confirm("Permanently purge this idea, revisions and summaries? Existing backup copies are unaffected.")) return;
        try { await api.purgeIdea(id); await renderSettings(); }
        catch (err) { toast("Purge failed: " + String(err),true); }
      };
      row.append(label,restore,purge);
      trash.appendChild(row);
    }
  } catch (err) { trash.textContent = "Trash unavailable: " + String(err); }

  const remote = body.querySelector<HTMLInputElement>("#allow-remote-inference")!;
  remote.addEventListener("change", async () => {
    const desired = remote.checked;
    if (desired && !confirm("Allow Spark to send note content and credentials to configured remote providers?")) {
      remote.checked = false;
      return;
    }
    remote.disabled = true;
    try {
      await api.setSetting("allow_remote_inference", desired ? "1" : "0");
      S.settings = await api.getSettings();
      await loadModelsForActive();
    } catch (err) {
      remote.checked = S.settings?.allow_remote_inference ?? false;
      toast("Could not save remote inference setting: " + String(err));
    } finally {
      remote.disabled = false;
    }
  });

  body.querySelector("#retry-secret-cleanup")?.addEventListener("click", async () => {
    try { toast(await api.retrySecretCleanup() ? "No pending retired keys" : "Some detached keys remain in the keyring; unlock it and retry.", false); }
    catch (err) { toast("Keyring cleanup failed: "+String(err),true); }
  });
  // wire provider cards
  body.querySelectorAll(".provider-card").forEach((card) => {
    const id = (card as HTMLElement).dataset.provider!;
    const p = providers.find((x) => x.id === id)!;
    const result = card.querySelector(".test-result") as HTMLElement;
    card.querySelector(".p-save")!.addEventListener("click", async () => {
      const url = (card.querySelector(".p-url") as HTMLInputElement).value.trim();
      const model = (card.querySelector(".p-model") as HTMLInputElement).value.trim();
      const keyEl = card.querySelector(".p-key") as HTMLInputElement | null;
      const key = keyEl?.value.trim() || undefined;
      try {
        if (url.replace(/\/+$/, "") !== p.base_url.replace(/\/+$/, "") && p.has_key && !key && !confirm("Changing the endpoint removes the old stored key. Continue?")) return;
        await api.upsertProvider({ id, kind: p.kind, name: p.name, base_url: url, default_model: model, api_key: key, enabled: p.enabled });
        toast(`${p.name} saved`);
        await refreshProviders();
        await renderSettings();
      } catch (err) { toast(`save failed: ${err}`, true); }
    });
    card.querySelector(".p-clear-key")?.addEventListener("click", async () => {
      if (!confirm("Remove the stored API key?")) return;
      try { toast(await api.clearProviderKey(id)); await refreshProviders(); await renderSettings(); }
      catch (err) { toast("Could not clear key: " + String(err), true); }
    });
    card.querySelector(".p-test")!.addEventListener("click", async () => {
      result.className = "test-result";
      result.textContent = "testing…";
      try {
        const model = (card.querySelector(".p-model") as HTMLInputElement).value.trim() || undefined;
        const msg = await api.testProvider(id, model);
        result.textContent = msg;
      } catch (err) {
        result.className = "test-result err";
        result.textContent = String(err);
      }
    });
    card.querySelector(".p-delete")?.addEventListener("click", async () => {
      if (!confirm(`Remove provider "${p.name}"?`)) return;
      try { toast(await api.deleteProvider(id)); } catch (err) { toast("Provider removal failed: "+String(err),true); return; }
      await refreshProviders();
      await renderSettings();
    });
  });

  body.querySelector("#add-provider")!.addEventListener("click", async () => {
    const name = prompt("Provider name (e.g. OpenRouter, Groq, Gemini):");
    if (!name) return;
    const url = prompt("Base URL (OpenAI-compatible, ending in /v1):", "https://openrouter.ai/api/v1");
    if (!url) return;
    await api.upsertProvider({ kind: "openai_compat", name, base_url: url });
    await refreshProviders();
    await renderSettings();
  });

  const follow = body.querySelector("#follow-theme") as HTMLInputElement;
  follow.addEventListener("change", async () => {
    await api.setSetting("follow_omarchy_theme", follow.checked ? "1" : "0");
    S.settings = await api.getSettings();
    await applyTheme();
  });
  body.querySelector("#reload-theme")!.addEventListener("click", async () => {
    await applyTheme();
    toast("theme reloaded from Omarchy");
  });

  const di = body.querySelector("#dictation-info") as HTMLElement;
  try {
    const st = await api.dictationStatus();
    di.innerHTML = st.recorder_available && st.transcriber_available
      ? `Ready: <b>pw-record</b> → <b>voxtype transcribe</b> (your configured model on the Vulkan GPU).<br>
         Press 🎙 to record (maximum 5 minutes); press again to stop & transcribe.`
      : `Unavailable: recorder=${st.recorder_available}, transcriber=${st.transcriber_available}. Install pipewire + voxtype.`;
  } catch { di.textContent = "status check failed"; }

  // Global shortcuts status
  async function updateShortcutTriggers() {
    try {
      const bindings = await api.globalShortcutsStatus();
      const map = Object.fromEntries(bindings);
      const scEl = body.querySelector("#sc-trigger") as HTMLElement;
      const dhEl = body.querySelector("#dh-trigger") as HTMLElement;
      const dtEl = body.querySelector("#dt-trigger") as HTMLElement;
      scEl.textContent = map["quick-capture"] || "not bound";
      dhEl.textContent = map["dictation-hold"] || "not bound";
      dtEl.textContent = map["dictation-toggle"] || "not bound";
    } catch { /* ignore */ }
  }
  await updateShortcutTriggers();

  const hotkeyMode = body.querySelector("#dictation-hotkey-mode") as HTMLSelectElement;
  hotkeyMode.addEventListener("change", async () => {
    const value = hotkeyMode.value === "toggle" ? "toggle" : "hold";
    try {
      await api.setSetting("dictation_hotkey_mode", value);
      if (S.settings) S.settings.dictation_hotkey_mode = value;
      toast(`dictation shortcut: ${value === "hold" ? "hold to talk" : "toggle to talk"}`);
    } catch (err) { toast(`could not save shortcut mode: ${err}`, true); }
  });

  // Configure buttons
  const wireConfigure = (buttonId: string, action: string) => {
    const btn = body.querySelector(`#${buttonId}`) as HTMLButtonElement;
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      try {
        const msg = await api.configureGlobalShortcut(action);
        await updateShortcutTriggers();
        toast(msg);
      } catch (err) {
        toast(`shortcut setup failed: ${err}`, true);
      } finally { btn.disabled = false; }
    });
  };
  wireConfigure("configure-sc", "quick-capture");
  wireConfigure("configure-dh", "dictation-hold");
  wireConfigure("configure-dt", "dictation-toggle");

  // Wake word UI wiring
  const wwEnabled = body.querySelector("#ww-enabled") as HTMLInputElement;
  wwEnabled.addEventListener("change", async () => {
    try {
      // Persist via the plain settings key AND sync the live manager.
      await api.setSetting("wake_word_enabled", wwEnabled.checked ? "1" : "0");
      const current = await api.wakeWordStatus();
      await api.wakeWordSetConfig({ ...current, enabled: wwEnabled.checked });
      // Re-read from DB so the checkbox reflects persisted truth, not hope.
      S.settings = await api.getSettings();
      wwEnabled.checked = !!S.settings.wake_word_enabled;
      toast(`wake word ${S.settings.wake_word_enabled ? "enabled" : "disabled"}`);
      await updateWakeWordStatus();
    } catch (err) {
      S.settings = await api.getSettings().catch(() => S.settings);
      wwEnabled.checked = !!S.settings?.wake_word_enabled;
      toast(`could not save wake word setting: ${err}`, true);
    }
  });

  body.querySelector("#ww-enroll")!.addEventListener("click", async () => {
    const btn = body.querySelector("#ww-enroll") as HTMLButtonElement;
    btn.disabled = true;
    try {
      toast("Recording 5 samples of 'Hey Spark' (2.5s each)… say it now!");
      const msg = await api.wakeWordEnrollRecord(5, "Hey Spark");
      toast(msg);
      S.settings = await api.getSettings();
      await updateWakeWordStatus();
    } catch (err) {
      toast(`enrollment failed: ${err}`, true);
    } finally { btn.disabled = false; }
  });

  body.querySelector("#ww-start")!.addEventListener("click", async () => {
    const btn = body.querySelector("#ww-start") as HTMLButtonElement;
    btn.disabled = true;
    try {
      const msg = await api.wakeWordStart();
      toast(msg);
      await updateWakeWordStatus();
    } catch (err) {
      toast(`start failed: ${err}`, true);
    } finally { btn.disabled = false; }
  });

  body.querySelector("#ww-stop")!.addEventListener("click", async () => {
    const btn = body.querySelector("#ww-stop") as HTMLButtonElement;
    btn.disabled = true;
    try {
      const msg = await api.wakeWordStop();
      toast(msg);
      await updateWakeWordStatus();
    } catch (err) {
      toast(`stop failed: ${err}`, true);
    } finally { btn.disabled = false; }
  });

  async function updateWakeWordStatus() {
    try {
      const status = await api.wakeWordStatus();
      const statusEl = body.querySelector("#ww-status") as HTMLElement;
      const modelEl = body.querySelector("#ww-model") as HTMLElement;
      const enabledEl = body.querySelector("#ww-enabled") as HTMLInputElement;
      statusEl.textContent = status.state;
      modelEl.textContent = status.has_model 
        ? (status.model_path ? status.model_path.split("/").pop()! : "enrolled") 
        : "not enrolled";
      // Only sync the checkbox from the persisted setting, never from manager state.
      if (S.settings) enabledEl.checked = !!S.settings.wake_word_enabled;
    } catch { /* ignore */ }
  }

  await updateWakeWordStatus();
}

async function refreshProviders() {
  S.providers = await api.listProviders();
  S.settings = await api.getSettings();
  renderProviderPicker();
  renderStatus();
  void loadModelsForActive();
}

let modelGeneration = 0;
async function loadModelsForActive() {
  const generation = ++modelGeneration;
  const pid = S.settings?.active_provider_id;
  if (!pid) return;
  try {
    const models = await api.listModels(pid);
    if (generation !== modelGeneration || pid !== S.settings?.active_provider_id) return;
    S.models = models;
  } catch (error) {
    if (generation !== modelGeneration) return;
    S.models = [];
    toast("Model discovery unavailable: " + String(error), true);
  }
  renderModelPicker();
}

// ---------------------------------------------------------------------------
// capture window mode
// ---------------------------------------------------------------------------
function buildCaptureLayout() {
  document.body.classList.add("capture-mode");
  $("#app").innerHTML = `
    <div class="capture-wrap">
      <div class="capture-head" data-tauri-drag-region>
        <div class="brand"><span class="spark-glyph">✦</span> quick capture</div>
        <span class="hint">Esc closes · saves to Inbox</span>
      </div>
      <textarea class="capture-body" id="capture-text" placeholder="Say it or type it — Ctrl+Enter saves & distills…"></textarea>
      <div class="capture-actions">
        <button class="icon btn-mic" id="cap-mic" title="Dictate">🎙</button>
        <span class="rec-timer" id="cap-rec-timer"></span>
        <span class="capture-status" id="cap-status"></span>
        <span class="spacer"></span>
        <button id="cap-save">Save</button>
        <button class="primary" id="cap-save-summarize">Save & Summarize ⌃↵</button>
      </div>
    </div>`;

  const ta = $("#capture-text") as HTMLTextAreaElement;
  ta.focus();


  let captureSaving = false;
  let captureGeneration = 0;
  const pendingCaptureDictation = new Set<string>();
  ta.addEventListener("input", () => { captureGeneration++; });
  async function saveCapture(andSummarize: boolean) {
    if (captureSaving) return;
    const text = ta.value.trim();
    if (!text) { void api.hideCapture(); return; }
    if (capRecording || capTranscribing) { toast("Stop dictation before saving.", true); return; }
    captureSaving = true;
    const generation = captureGeneration;
    const sessions = [...pendingCaptureDictation];
    const saveButtons = [$("#cap-save"), $("#cap-save-summarize")] as HTMLButtonElement[];
    saveButtons.forEach(button => button.disabled = true);
    try {
      let id = ta.dataset.ideaId;
      if (id) {
        const existing = await api.getIdea(id);
        if (!existing || existing.updated_at !== ta.dataset.ideaRevision) {
          toast("Captured idea changed; preserving your text as a separate idea.");
          id = undefined;
        } else {
          await api.updateIdea({ id, title: existing.title, body: text, tags: existing.tags, cluster_id: existing.cluster_id, pinned: existing.pinned, expected_updated_at: existing.updated_at, dictation_sessions:sessions });
        }
      }
      if (!id) {
        const idea = await api.createIdea({ cluster_id: "inbox", body: text, source: "hotkey", dictation_sessions:sessions });
        id = idea.id;
      }
      for (const session of sessions) pendingCaptureDictation.delete(session);
      if (generation === captureGeneration) {
        ta.value = "";
        delete ta.dataset.ideaId;
        delete ta.dataset.ideaRevision;
        await api.hideCapture();
      } else {
        delete ta.dataset.ideaId;
        delete ta.dataset.ideaRevision;
        toast("Saved previous text; newer edits retained.");
      }
      if (andSummarize) {
        const settings = await api.getSettings();
        void api.summarize({ idea_id: id, mode: settings.summarize_mode_default || "distill", run_id: crypto.randomUUID() }).catch(err => toast("saved, but summarize failed: " + String(err), true));
        await api.focusMain();
      }
    } catch (err) {
      toast("Capture not saved: " + String(err), true);
    } finally {
      captureSaving = false;
      saveButtons.forEach(button => button.disabled = false);
    }
  }

  $("#cap-save").addEventListener("click", () => void saveCapture(false));
  $("#cap-save-summarize").addEventListener("click", () => void saveCapture(true));

  // capture-mode dictation (independent of main window state)
  let capRecording = false;
  let capTranscribing = false;
  let capSession: string | null = null;
  let capStart = 0;
  let capTimer: ReturnType<typeof setInterval>;
  void onDictationHotkeyStarted(sessionId => {
    if (capRecording) return;
    capSession = sessionId;
    capRecording = true;
    capStart = Date.now();
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.add("recording"); btn.textContent = "◼";
    capTimer = setInterval(() => {
      const s = Math.floor((Date.now() - capStart) / 1000);
      $("#cap-rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
    }, 500);
    $("#cap-status").textContent = "● recording — release shortcut to transcribe";
  });
  void onDictationHotkeyTranscribing(() => {
    capTranscribing = true;
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = true;
    $("#cap-status").textContent = "transcribing on GPU…";
  });
  void onDictationHotkeyStopped((result) => {
    capTranscribing = false;
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#cap-status").textContent = "";
    if (result.session_id !== capSession) return;
    capSession = null;
    if (result.text) {
      const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
      ta.value += sep + result.text;
      pendingCaptureDictation.add(result.session_id);
      captureGeneration++;
      toast(`dictated ${result.duration_secs.toFixed(0)}s → ${result.text.length} chars`);
    } else toast("no speech detected");
  });
  void onDictationHotkeyError((message) => {
    capTranscribing = false;
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#cap-status").textContent = "";
    toast(`dictation shortcut: ${message}`, true);
  });
  $("#cap-mic").addEventListener("click", async () => {
    const btn = $("#cap-mic") as HTMLButtonElement;
    if (capRecording && capSession) {
      capTranscribing = true;
      capRecording = false;
      clearInterval(capTimer);
      $("#cap-rec-timer").textContent = "";
      btn.classList.remove("recording");
      btn.textContent = "🎙";
      btn.disabled = true;
      $("#cap-status").textContent = "transcribing on GPU…";
      try {
        const res = await api.stopDictation(capSession);
        if (res.text) {
          const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
          ta.value += sep + res.text;
          pendingCaptureDictation.add(res.session_id);
          captureGeneration++;
        }
      } catch (err) { toast(`dictation failed: ${err}`, true); }
      capTranscribing = false;
      capSession = null;
      btn.disabled = false;
      $("#cap-status").textContent = "";
      ta.focus();
      return;
    }
    if (capTranscribing) return;
    capTranscribing = true;
    try {
      const session = await api.startDictation();
      capSession = session.session_id;
      capRecording = true;
      capStart = Date.now();
      btn.classList.add("recording");
      btn.textContent = "◼";
      capTimer = setInterval(() => {
        const s = Math.floor((Date.now() - capStart) / 1000);
        $("#cap-rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
      }, 500);
      $("#cap-status").textContent = "● recording";
    } catch (err) { toast(`cannot record: ${err}`, true); }
    finally { capTranscribing = false; }
  });

  void onDictationCloseBlocked(() => toast("Dictation/transcription is still active; wait before closing quick capture.", true));

  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      if (capRecording || capTranscribing || captureSaving) { toast("Finish dictation or saving before closing quick capture.", true); return; }
      void api.hideCapture();
    }
    if (ev.ctrlKey && ev.key === "Enter") { ev.preventDefault(); void saveCapture(true); }
    if (ev.ctrlKey && ev.key.toLowerCase() === "s") { ev.preventDefault(); void saveCapture(false); }
  });

  void onQuitRequested(async id => {
    $("#app").inert = true;
    try {
      if (!capRecording && !capTranscribing && !captureSaving && ta.value.trim()) await saveCapture(false);
      await api.approveQuit(id, !ta.value.trim() && !capRecording && !capTranscribing && !captureSaving);
    } catch (error) { $("#app").inert = false; toast("Quit blocked: " + String(error),true); }
  });
  void onQuitCancelled(() => { $("#app").inert = false; });

  // Mirror incoming CLI captures into this window when it is shown. The main
  // window owns CLI-triggered summarization; doing it here too would duplicate
  // summaries because Tauri broadcasts the event to every window.
  void onCaptured(async (d) => {
    if (!d.show || captureSaving || capRecording || capTranscribing || ta.value.trim()) return;
    const generation = captureGeneration;
    const idea = await api.getIdea(d.idea_id);
    if (idea && generation === captureGeneration && !ta.value.trim()) {
      ta.value = idea.body;
      ta.dataset.ideaId = idea.id;
      ta.dataset.ideaRevision = idea.updated_at;
      captureGeneration++;
      ta.focus();
    }
  });
}

// ---------------------------------------------------------------------------
// main init
// ---------------------------------------------------------------------------
async function initMain() {
  buildMainLayout();
  await applyTheme();

  S.modes = await api.listModes();
  S.settings = await api.getSettings();
  S.mode = S.settings.summarize_mode_default || "distill";
  S.activeCluster = S.settings.active_cluster_id || null;

  await refreshProviders();
  await refreshClusters();
  if (S.activeCluster && !S.clusters.some(cluster => cluster.id === S.activeCluster)) {
    S.activeCluster = null;
    await api.setSetting("active_cluster_id","");
    renderClusters();
  }
  await loadIdeas();
  renderModes();

  // Open most recent idea, or create a fresh one.
  if (S.ideas.length > 0) {
    await openIdea(S.ideas[0].id);
  } else {
    await newIdea();
  }

  void onDictationCloseBlocked(() => toast("Dictation/transcription is still active; wait before closing Spark.", true));
  void onDictationHotkeyStarted(sessionId => {
    if (S.recording) return;
    S.dictationBusy = true;
    S.dictationSession = sessionId;
    S.dictationTarget = S.current?.id ?? null;
    selectionGeneration++;
    S.recording = true;
    S.recStart = Date.now();
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.add("recording");
    btn.textContent = "◼";
    S.recTimer = setInterval(() => {
      const s = Math.floor((Date.now() - S.recStart) / 1000);
      $("#rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
    }, 500);
    $("#status-dictation").textContent = "● recording — release shortcut to transcribe";
  });
  void onDictationHotkeyTranscribing(() => {
    S.recording = false; clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = true;
    $("#status-dictation").textContent = "transcribing on GPU…";
  });
  void onDictationHotkeyStopped(async (result) => {
    if (result.session_id !== S.dictationSession) return;
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#status-dictation").textContent = "";
    try {
      await appendDictation(result.text,S.dictationTarget,result.session_id);
      if (!result.text) toast("no speech detected");
    } catch (error) { toast("Dictation save failed: " + String(error),true); }
    finally { S.dictationBusy = false; S.dictationSession = null; S.dictationTarget = null; }
  });
  void onDictationHotkeyError((message) => {
    S.dictationBusy = false;
    S.dictationSession = null;
    S.dictationTarget = null;
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#status-dictation").textContent = "";
    toast(`dictation shortcut: ${message}`, true);
  });
  void onWakeWordRecordingStarted(() => {
    toast("wake word heard — recording…");
    $("#status-dictation").textContent = "● wake-word recording";
  });
  void onWakeWordTranscribing(() => {
    $("#status-dictation").textContent = "transcribing on GPU…";
  });
  void onWakeWordTranscribed((text) => {
    $("#status-dictation").textContent = "";
    if (text.trim() && S.current) {
      const ta = $("#editor-body") as HTMLTextAreaElement;
      const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
      ta.value += sep + text;
      scheduleSave();
      toast(`wake-word dictated ${text.length} chars`);
    } else if (!text.trim()) {
      toast("wake word heard, but no speech detected");
    }
  });
  void onWakeWordError((message) => {
    $("#status-dictation").textContent = "";
    toast(`wake word: ${message}`, true);
  });

  // streaming events
  let streamFramePending = false;
  void onToken((t) => {
    if (S.ignoredRuns.has(t.run_id) || t.idea_id !== S.current?.id) return;
    if (S.streaming && t.run_id === S.runId) {
      S.streamText += t.delta;
      if (!streamFramePending) {
        streamFramePending = true;
        requestAnimationFrame(() => { streamFramePending = false; renderDistill(); });
      }
      return;
    }
    // Idle main window: adopt a foreign run (quick capture) for live display.
    if (!S.streaming) {
      S.streaming = true;
      S.runId = t.run_id;
      S.streamText = t.delta;
      const btn = $("#btn-summarize");
      btn.classList.add("streaming");
      btn.innerHTML = "◼ Stop";
      renderDistill();
    }
  });
  void onDone(async (d) => {
    if (S.ignoredRuns.delete(d.run_id)) return;
    if (S.runId && d.run_id === S.runId) {
      // Our own run finished.
      endStream();
      if (S.current && d.summary.idea_id === S.current.id) {
        S.summaries = await api.listSummaries(S.current.id);
        S.shownSummaryIdx = 0;
      }
      renderDistill();
      await loadIdeas();
      toast(d.summary.status === "truncated" ? "provider stream ended early — summary may be incomplete" : "distillation complete", d.summary.status === "truncated");
      return;
    }
    if (S.streaming) return; // a different run is active in this window; ignore foreign completion
    // Foreign run (e.g. quick-capture "Save & Summarize"): follow it so the
    // result is actually visible in the main window.
    await refreshClusters();
    await loadIdeas();
    if (S.current?.id === d.summary.idea_id) {
      const summaries = await api.listSummaries(d.summary.idea_id);
      if (S.current?.id === d.summary.idea_id) { S.summaries = summaries; S.shownSummaryIdx = 0; renderDistill(); }
    }
    toast(d.summary.status === "truncated" ? "provider stream ended early — summary may be incomplete" : "distillation complete", d.summary.status === "truncated");
  });
  void onError((d) => {
    if (S.ignoredRuns.delete(d.run_id)) return;
    // Only end the stream this window is displaying; foreign errors are
    // surfaced as a toast without touching our state.
    if (S.runId === d.run_id) {
      // The matching summarize() invocation will render its rejection. Mark
      // this run so a later/delayed event cannot create a duplicate toast.
      S.ignoredRuns.add(d.run_id);
      setTimeout(() => S.ignoredRuns.delete(d.run_id), 60_000);
      endStream();
      renderDistill();
      return;
    }
    if (d.message !== "cancelled") toast(`stream error: ${d.message}`, true);
  });
  void onCaptured(async (d) => {
    await refreshClusters();
    await loadIdeas();
    if (d.show) await openIdea(d.idea_id);
    toast("captured to Inbox");
    if (d.summarize) {
      const settings = await api.getSettings();
      void api.summarize({ idea_id: d.idea_id, mode: settings.summarize_mode_default || "distill", run_id: crypto.randomUUID() }).catch(err => toast("Capture saved, summarize failed: " + String(err), true));
    }
  });

  // editor events
  $("#editor-title").addEventListener("input", scheduleSave);
  $("#editor-body").addEventListener("input", scheduleSave);
  $("#editor-title").addEventListener("input", invalidateTriageResult);
  $("#editor-body").addEventListener("input", invalidateTriageResult);
  $("#btn-triage").addEventListener("click", () => void suggestCurrentKind());
  $("#btn-summarize").addEventListener("click", () => void startSummarize());
  $("#btn-mic").addEventListener("click", () => void toggleDictation());
  $("#btn-new-idea").addEventListener("click", () => void newIdea());
  $("#btn-new-cluster").addEventListener("click", () => {
    $("#cluster-overlay").classList.remove("hidden");
    ($("#cluster-name") as HTMLInputElement).value = "";
    ($("#cluster-desc") as HTMLInputElement).value = "";
    ($("#cluster-name") as HTMLInputElement).focus();
  });
  $("#cluster-close").addEventListener("click", () => $("#cluster-overlay").classList.add("hidden"));
  $("#cluster-save").addEventListener("click", async () => {
    const name = ($("#cluster-name") as HTMLInputElement).value.trim();
    if (!name) return;
    const color = ($("#cluster-color") as HTMLInputElement).value;
    const desc = ($("#cluster-desc") as HTMLInputElement).value.trim();
    const c = await api.createCluster(name, color, desc);
    $("#cluster-overlay").classList.add("hidden");
    S.activeCluster = c.id;
    await refreshClusters();
    await loadIdeas();
  });
  $("#btn-pin").addEventListener("click", async () => {
    if (!S.current) return;
    S.current.pinned = !S.current.pinned;
    S.dirty = true;
    S.editGen++;
    await flushSave();
    await loadIdeas();
  });
  $("#btn-delete").addEventListener("click", async () => {
    if (!S.current || S.dictationBusy || S.streaming || S.deleting) return;
    const requestedId = S.current.id;
    if (!confirm("Move this idea and its summaries to Trash?")) return;
    S.deleting = true;
    selectionGeneration++;
    const title = $("#editor-title") as HTMLInputElement;
    const body = $("#editor-body") as HTMLTextAreaElement;
    title.readOnly = true; body.readOnly = true;
    try {
      await flushSave();
      if (!S.current || S.dirty || S.current.id !== requestedId) return;
      await api.deleteIdea(requestedId,S.current.updated_at);
      S.current = null;
      S.dirty = false;
      title.value = ""; body.value = "";
      S.summaries = [];
      S.shownSummaryIdx = 0;
      renderDistill();
      await refreshClusters();
      await loadIdeas();
    } catch (err) {
      toast("Move to Trash failed: " + String(err),true);
      return;
    } finally {
      title.readOnly = false; body.readOnly = false; S.deleting = false;
    }
    if (S.ideas.length > 0) await openIdea(S.ideas[0].id);
    else await newIdea();
  });

  $("#mode-select").addEventListener("change", (ev) => {
    S.mode = (ev.target as HTMLSelectElement).value;
    void api.setSetting("summarize_mode_default", S.mode);
  });
  $("#history-select").addEventListener("change", (ev) => {
    S.shownSummaryIdx = Number((ev.target as HTMLSelectElement).value);
    renderDistill();
  });
  $("#provider-select").addEventListener("change", async (ev) => {
    const pid = (ev.target as HTMLSelectElement).value;
    await api.setSetting("active_provider_id", pid);
    await api.setSetting("active_model", "");
    S.settings = await api.getSettings();
    await loadModelsForActive();
    renderStatus();
  });
  $("#model-select").addEventListener("change", async (ev) => {
    const m = (ev.target as HTMLSelectElement).value;
    await api.setSetting("active_model", m);
    if (S.settings) S.settings.active_model = m;
    renderStatus();
  });
  $("#btn-copy-summary").addEventListener("click", async () => {
    const s = S.summaries[S.shownSummaryIdx];
    const text = S.streaming ? S.streamText : s?.content;
    if (!text) { toast("nothing to copy", true); return; }
    await navigator.clipboard.writeText(text);
    toast("summary copied");
  });
  $("#btn-export-md").addEventListener("click", async () => {
    if (!S.current) return;
    await flushSave();
    if (!S.current || S.dirty) return;
    try {
      const path = await api.saveMarkdownFile(S.current.id);
      toast(`exported → ${path}`);
    } catch (err) { toast(`export failed: ${err}`, true); }
  });
  $("#btn-settings").addEventListener("click", () => void openSettings());
  $("#settings-close").addEventListener("click", closeSettings);
  $("#settings-done").addEventListener("click", closeSettings);
  $("#search-box").addEventListener("click", openSearch);
  $("#search-box").addEventListener("focus", openSearch);

  const searchInput = $("#search-input") as HTMLInputElement;
  let searchDebounce: ReturnType<typeof setTimeout>;
  searchInput.addEventListener("input", () => {
    clearTimeout(searchDebounce);
    searchDebounce = setTimeout(() => void runSearch(searchInput.value), 120);
  });
  searchInput.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") closeSearch();
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      ev.preventDefault();
      const hits = document.querySelectorAll(".search-hit");
      if (hits.length === 0) return;
      searchSel = (searchSel + (ev.key === "ArrowDown" ? 1 : -1) + hits.length) % hits.length;
      hits.forEach((h, i) => h.classList.toggle("selected", i === searchSel));
      hits[searchSel].scrollIntoView({ block: "nearest" });
    }
    if (ev.key === "Enter" && searchHits.length > 0) {
      void openIdea(searchHits[searchSel].id);
      closeSearch();
    }
  });
  $("#search-overlay").addEventListener("click", (ev) => {
    if (ev.target === $("#search-overlay")) closeSearch();
  });
  $("#settings-overlay").addEventListener("click", (ev) => {
    if (ev.target === $("#settings-overlay")) closeSettings();
  });

  // global keys
  document.addEventListener("keydown", (ev) => {
    const inInput = ["INPUT", "TEXTAREA", "SELECT"].includes((ev.target as HTMLElement)?.tagName);
    if (ev.ctrlKey && ev.key === "Enter") { ev.preventDefault(); void startSummarize(); return; }
    if (ev.ctrlKey && ev.key.toLowerCase() === "s") { ev.preventDefault(); void flushSave(); return; }
    if (ev.ctrlKey && ev.key.toLowerCase() === "k") { ev.preventDefault(); openSearch(); return; }
    if (ev.ctrlKey && ev.shiftKey && ev.key.toLowerCase() === "c") {
      ev.preventDefault();
      ($("#btn-copy-summary") as HTMLButtonElement).click();
      return;
    }
    if (ev.ctrlKey && !ev.shiftKey && /^[1-6]$/.test(ev.key)) {
      ev.preventDefault();
      const idx = Number(ev.key) - 1;
      if (S.modes[idx]) {
        S.mode = S.modes[idx][0];
        renderModes();
        void api.setSetting("summarize_mode_default", S.mode);
      }
      return;
    }
    if (ev.ctrlKey && ev.key.toLowerCase() === "n" && !inInput) { ev.preventDefault(); void newIdea(); return; }
    if (ev.ctrlKey && ev.key.toLowerCase() === "n" && inInput && (ev.target as HTMLElement).id !== "editor-body") {
      ev.preventDefault(); void newIdea(); return;
    }
    if (ev.key === "Escape") {
      closeSearch(); closeSettings();
      $("#cluster-overlay").classList.add("hidden");
    }
  });

  // save on window blur / close
  window.addEventListener("blur", () => void flushSave());
  void onQuitRequested(async id => {
    $("#app").inert = true;
    try {
      await flushSave();
      await api.approveQuit(id, !S.dirty && !S.dictationBusy && !S.streaming);
    } catch (error) { $("#app").inert = false; toast("Quit blocked: " + String(error),true); }
  });
  void onQuitCancelled(() => { $("#app").inert = false; toast("Quit cancelled; save or finish active operations first.",true); });

  renderStatus();
  const st = await api.dictationStatus();
  if (!st.recorder_available || !st.transcriber_available) {
    ($("#btn-mic") as HTMLButtonElement).disabled = true;
    ($("#btn-mic") as HTMLButtonElement).title = "Dictation unavailable (needs pw-record + voxtype)";
  }
}

// ---------------------------------------------------------------------------
// entry
// ---------------------------------------------------------------------------
const isCapture = new URLSearchParams(window.location.search).has("capture");
if (isCapture) {
  void applyTheme().then(buildCaptureLayout);
} else {
  void initMain().catch((err) => {
    document.body.innerHTML = `<pre style="color:#de6145;padding:20px">Spark failed to start:\n${escapeHtml(String(err))}</pre>`;
  });
}