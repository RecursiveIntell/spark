// Spark — main application. Vanilla TS, no framework.
import { api, bridgeReady, IS_PHONE, onToken, onDone, onError, onCaptured, onDictationCloseBlocked, onQuitRequested, onMainClose, onCaptureClose, requestMainQuit, onDictationHotkeyStarted, onDictationHotkeyTranscribing, onDictationHotkeyStopped, onDictationHotkeyError, onWakePrompt, onWakeWordRecordingStarted, onWakeWordTranscribing, onWakeWordTranscribed, onWakeWordSettled, onWakeWordError, type Cluster, type Idea, type IdeaListItem, type Summary, type ProviderView, type Settings, type ModelInfo, type ThemePalette } from "./api";
import { renderMarkdown, escapeHtml } from "./markdown";
import { createHideOnClose } from "./main-close";
import { captureEscapeAction, shouldAdoptCaptureIdea, canReceiveVoiceDraft } from "./capture-policy";
import { chordFromKeyEvent, formatChord, noModifiers } from "./shortcut-chord";
import { runWithMissingSummaryRecovery, saveRetryTarget, singleFlightByKey } from "./summary-recovery";
import { isIdeaConflict, saveConflictAction, type IdeaWrite } from "./save-conflict";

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
  runId: null as string | null,
  // A run this window displays but did not start (quick capture's
  // "Save & Summarize"). Its errors reach no other visible window.
  runIdea: null as string | null,
  ignoredRuns: new Set<string>(),
  streamText: "",
  recording: false,
  recStart: 0,
  recTimer: 0 as unknown as ReturnType<typeof setInterval>,
  saveTimer: 0 as unknown as ReturnType<typeof setTimeout>,
  dirty: false,
  editGen: 0,
  saveInFlight: null as Promise<void> | null,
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
    // Secondary labels still need readable contrast in low-contrast themes.
    r.setProperty("--muted", `color-mix(in srgb, ${t.foreground} 79%, ${t.background})`);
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
  // Read each toast once: errors interrupt as an alert, the rest go to the
  // polite status region and the visual toast stays silent.
  if (!err) announce(msg);
  let wrap = document.querySelector(".toast-wrap") as HTMLElement;
  if (!wrap) {
    wrap = document.createElement("div");
    wrap.className = "toast-wrap";
    document.body.appendChild(wrap);
  }
  const el = document.createElement("div");
  el.className = "toast" + (err ? " err" : "");
  el.textContent = msg;
  if (err) el.setAttribute("role", "alert");
  else el.setAttribute("aria-hidden", "true");
  wrap.appendChild(el);
  setTimeout(() => el.remove(), 3200);
}

// ---------------------------------------------------------------------------
// keyboard + screen-reader helpers
// ---------------------------------------------------------------------------
const dialogReturnFocus = new Map<string, HTMLElement | null>();

function showOverlay(id: string) {
  const ov = $(`#${id}`);
  if (!ov.classList.contains("hidden")) return;
  dialogReturnFocus.set(id, document.activeElement as HTMLElement | null);
  ov.classList.remove("hidden");
}

function hideOverlay(id: string) {
  const ov = $(`#${id}`);
  if (ov.classList.contains("hidden")) return;
  ov.classList.add("hidden");
  let back = dialogReturnFocus.get(id) ?? null;
  dialogReturnFocus.delete(id);
  if (!back || !document.contains(back) || back === document.body) {
    back = document.getElementById("editor-body");
  }
  back?.focus();
}

/** Keep Tab and Shift+Tab inside the open dialog. */
function trapDialogTab(ev: KeyboardEvent) {
  if (ev.key !== "Tab") return;
  const dlg = document.querySelector(".overlay:not(.hidden) .dialog") as HTMLElement | null;
  if (!dlg) return;
  const items = Array.from(dlg.querySelectorAll<HTMLElement>(
    'button, input, select, textarea, a[href], [tabindex]:not([tabindex="-1"])',
  )).filter((el) => !(el as HTMLButtonElement).disabled && el.offsetParent !== null);
  if (items.length === 0) return;
  const first = items[0];
  const last = items[items.length - 1];
  const active = document.activeElement as HTMLElement | null;
  if (!active || !dlg.contains(active)) { ev.preventDefault(); first.focus(); return; }
  if (ev.shiftKey && active === first) { ev.preventDefault(); last.focus(); }
  else if (!ev.shiftKey && active === last) { ev.preventDefault(); first.focus(); }
}

/** Make a clickable list row work from the keyboard: Enter/Space activate,
 *  Up/Down move between rows of the same list. */
function makeRowKeyboard(item: HTMLElement, activate: () => void) {
  item.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); activate(); return; }
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      ev.preventDefault();
      const sib = (ev.key === "ArrowDown" ? item.nextElementSibling : item.previousElementSibling) as HTMLElement | null;
      if (sib?.getAttribute("role") === "button") sib.focus();
    }
  });
}

/** Mirror a mic button's recording state for screen readers. */
function watchMicButton(btn: HTMLElement) {
  const sync = () => {
    const on = btn.classList.contains("recording");
    btn.setAttribute("aria-pressed", String(on));
    btn.setAttribute("aria-label", on ? "Stop dictation" : "Dictate");
  };
  sync();
  new MutationObserver(sync).observe(btn, { attributes: true, attributeFilter: ["class"] });
}

// ---------------------------------------------------------------------------
// main layout
// ---------------------------------------------------------------------------
function buildMainLayout() {
  $("#app").innerHTML = `
    <div class="header">
      <div class="brand"><span class="spark-glyph">✦</span> spark</div>
      <input class="search" id="search-box" placeholder="search ideas…  (Ctrl+K)" aria-label="Search ideas (Ctrl+K)" readonly />
      <div class="spacer"></div>
      <div class="model-picker">
        <select id="provider-select" title="LLM provider" aria-label="LLM provider"></select>
        <select id="model-select" title="model" aria-label="Model"></select>
        <button class="ghost icon" id="btn-settings" title="Settings" aria-label="Settings">⚙</button>
      </div>
    </div>
    <nav class="panes" aria-label="Workspace">
      <button data-pane="ideas">Ideas</button><button data-pane="editor">Editor</button><button data-pane="summary">Summary</button>
    </nav>
    <div class="body" data-pane="editor">
      <div class="rail">
        <div class="rail-section-title"><span id="clusters-heading">clusters</span> <button class="ghost icon" id="btn-new-cluster" title="New cluster" aria-label="New cluster">+</button></div>
        <div class="cluster-list" id="cluster-list" role="group" aria-labelledby="clusters-heading"></div>
        <div class="rail-section-title"><span id="ideas-heading">ideas</span> <button class="ghost icon" id="btn-new-idea" title="New idea (Ctrl+N)" aria-label="New idea">+</button></div>
        <div class="idea-list" id="idea-list" role="group" aria-labelledby="ideas-heading"></div>
      </div>
      <div class="editor-pane">
        <input class="editor-title" id="editor-title" placeholder="title (optional)" aria-label="Idea title" />
        <textarea class="editor-body" id="editor-body" aria-label="Idea text" placeholder="Write an idea or use the mic to dictate.&#10;&#10;Ctrl+Enter to summarize"></textarea>
        <div class="tag-row" id="tag-row"></div>
        <div class="editor-toolbar">
          <button class="primary btn-summarize" id="btn-summarize">✦ Summarize <span class="kbd-hint" style="opacity:.7;font-weight:400">⌃↵</span></button>
          <button class="ghost btn-triage" id="btn-triage" hidden title="Request a local, advisory capture-kind suggestion">Suggest kind</button>
          <div class="mode-picker" id="mode-picker">
            <button type="button" id="mode-select" aria-controls="mode-options" aria-expanded="false"></button>
            <div id="mode-options" role="group" aria-label="Summarize mode" hidden></div>
          </div>
          <button class="icon btn-mic" id="btn-mic" title="Dictate locally with voxtype">🎙</button>
          <span class="rec-timer" id="rec-timer"></span>
          <button class="ghost icon" id="btn-pin" title="Pin idea" aria-label="Pin idea" aria-pressed="false">📌</button>
          <button class="ghost icon" id="btn-delete" title="Delete idea" aria-label="Delete idea">🗑</button>
          <span class="save-state" id="save-state" role="status"></span>
        </div>
        <div class="triage-result" id="triage-result" role="status" aria-live="polite" hidden></div>
      </div>
      <div class="distill-pane">
        <div class="distill-header">
          <span class="distill-title">distillation</span>
          <select id="history-select" title="run history" aria-label="Summary history"></select>
        </div>
        <div class="distill-body" id="distill-body" aria-label="Summary" role="region"></div>
        <div class="distill-footer">
          <span class="run-meta" id="run-meta"></span>
          <button class="ghost" id="btn-stop-summary" hidden>◼ Stop</button>
          <button class="ghost" id="btn-copy-summary">Copy</button>
          <button class="ghost" id="btn-export-md">Export .md</button>
        </div>
      </div>
    </div>
    <div class="statusbar">
      <span><span class="dot" id="status-dot"></span><span id="status-provider">…</span></span>
      <span id="status-count"></span>
      <div class="right">
        <span id="status-wake" role="status"></span><span id="status-dictation"></span>
        <span id="privacy-state"></span>
      </div>
    </div>
    <div class="overlay hidden" id="search-overlay">
      <div class="dialog" role="dialog" aria-modal="true" aria-label="Search ideas">
        <input class="search-input" id="search-input" placeholder="Search ideas… (Esc to close)" aria-label="Search ideas" role="combobox" aria-autocomplete="list" aria-controls="search-results" aria-expanded="false" />
        <div class="search-results" id="search-results" role="listbox" aria-label="Search results"></div>
      </div>
    </div>
    <div class="overlay hidden" id="settings-overlay">
      <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="settings-title">
        <div class="dialog-header"><span id="settings-title">Settings</span><button class="ghost icon" id="settings-close" title="Close" aria-label="Close settings">✕</button></div>
        <div class="dialog-body" id="settings-body"></div>
        <div class="dialog-footer"><button id="settings-done">Done</button></div>
      </div>
    </div>
    <div class="overlay hidden" id="cluster-overlay">
      <div class="dialog" style="width:min(420px,92vw)" role="dialog" aria-modal="true" aria-labelledby="cluster-dialog-title">
        <div class="dialog-header"><span id="cluster-dialog-title">New cluster</span><button class="ghost icon" id="cluster-close" title="Close" aria-label="Close">✕</button></div>
        <div class="dialog-body">
          <div class="settings-row"><label for="cluster-name" style="width:80px">Name</label><input id="cluster-name" style="flex:1" placeholder="e.g. edge-ai" /></div>
          <div class="settings-row"><label for="cluster-color" style="width:80px">Color</label><input id="cluster-color" type="color" value="#798186" style="width:60px;padding:2px" /></div>
          <div class="settings-row"><label for="cluster-desc" style="width:80px">About</label><input id="cluster-desc" style="flex:1" placeholder="optional description" /></div>
        </div>
        <div class="dialog-footer"><button class="primary" id="cluster-save">Create</button></div>
      </div>
    </div>
  `;
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------
function showPane(name: string) {
  $(".body").dataset.pane = name;
  document.querySelectorAll<HTMLElement>(".panes button").forEach(b => b.setAttribute("aria-pressed", String(b.dataset.pane === name)));
}

function safeColor(color: string): string {
  return /^#[0-9a-fA-F]{6}$/.test(color) ? color : "#798186";
}

function renderClusters() {
  const el = $("#cluster-list");
  const keep = focusedRow(el, "cluster");
  const allActive = S.activeCluster === null;
  let html = `<div class="cluster-item ${allActive ? "active" : ""}" data-cluster="" role="button" tabindex="0"${allActive ? ' aria-current="true"' : ""}>
    <span class="cluster-dot" style="background:var(--accent)"></span>
    <span class="cluster-name">All ideas</span><span class="cluster-count">${S.ideaCount}</span></div>`;
  for (const c of S.clusters) {
    const active = S.activeCluster === c.id;
    const hint = c.id === "inbox" ? "" : " Press Delete or right-click to archive.";
    html += `<div class="cluster-item ${active ? "active" : ""}" data-cluster="${escapeHtml(c.id)}" title="${escapeHtml(c.description)}" role="button" tabindex="0"${active ? ' aria-current="true"' : ""} aria-description="${escapeHtml(`${c.idea_count} ideas.${hint}`)}">
      <span class="cluster-dot" style="background:${safeColor(c.color)}"></span>
      <span class="cluster-name">${escapeHtml(c.name)}</span>
      <span class="cluster-count">${c.idea_count}</span></div>`;
  }
  el.innerHTML = html;
  el.querySelectorAll(".cluster-item").forEach((item) => {
    const select = () => {
      const id = (item as HTMLElement).dataset.cluster || null;
      S.activeCluster = id;
      void api.setSetting("active_cluster_id", id ?? "").catch(() => { /* only remembers the choice */ });
      void loadIdeas().catch(err => toast(`could not load ideas: ${err}`, true));
      renderClusters();
    };
    item.addEventListener("click", select);
    makeRowKeyboard(item as HTMLElement, select);
    item.addEventListener("keydown", (ev) => {
      if ((ev as KeyboardEvent).key === "Delete") {
        ev.preventDefault();
        item.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
      }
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
        }).catch((err) => toast(`could not archive cluster: ${err}`, true));
      }
    });
  });
  refocusRow(el, "cluster", keep);
}

/** id of the list row that has keyboard focus, so a re-render can put it back */
function focusedRow(list: HTMLElement, key: string): string | null {
  const row = (document.activeElement as HTMLElement | null)?.closest(`[data-${key}]`) as HTMLElement | null;
  return row && list.contains(row) ? row.dataset[key] ?? null : null;
}
function refocusRow(list: HTMLElement, key: string, id: string | null) {
  if (id === null) return;
  (list.querySelector(`[data-${key}="${CSS.escape(id)}"]`) as HTMLElement | null)?.focus();
}

function renderIdeas() {
  const el = $("#idea-list");
  const keep = focusedRow(el, "idea");
  if (S.ideas.length === 0) {
    el.innerHTML = `<div class="distill-empty" style="padding:18px 8px">No ideas yet.<br>Ctrl+N to capture one.</div>`;
    return;
  }
  el.innerHTML = S.ideas.map((i) => {
    const title = (i.title === "Wake: Hey Spark" ? "" : i.title) || i.preview.slice(0, 60) || "Untitled";
    const tags = i.tags.slice(0, 3).map((t) => `<span class="tag-mini">${escapeHtml(t)}</span>`).join("");
    const sum = i.summary_count > 0 ? `<span class="sum-badge">✦${i.summary_count}</span>` : "";
    const active = S.current?.id === i.id;
    return `<div class="idea-item ${active ? "active" : ""}" data-idea="${escapeHtml(i.id)}" role="button" tabindex="0"${active ? ' aria-current="true"' : ""}>
      <div class="idea-title">${i.pinned ? '<span class="pin" role="img" aria-label="pinned">📌</span>' : ""}${escapeHtml(title)}</div>
      <div class="idea-preview">${escapeHtml(i.preview)}</div>
      <div class="idea-meta">${tags}${sum}</div>
    </div>`;
  }).join("");
  el.querySelectorAll(".idea-item").forEach((item) => {
    const open = () => void openIdea((item as HTMLElement).dataset.idea!);
    item.addEventListener("click", open);
    makeRowKeyboard(item as HTMLElement, open);
  });
  refocusRow(el, "idea", keep);
}

function renderPin() {
  const btn = document.getElementById("btn-pin");
  if (!btn) return;
  const on = !!S.current?.pinned;
  btn.classList.toggle("on", on);
  btn.setAttribute("aria-pressed", String(on));
  btn.title = on ? "Unpin idea" : "Pin idea";
}

function renderTags() {
  const row = $("#tag-row");
  const tags = S.current?.tags ?? [];
  row.innerHTML = tags.map((t, i) =>
    `<span class="tag-chip">${escapeHtml(t)}<button type="button" class="tag-x" data-tag="${i}" aria-label="Remove tag ${escapeHtml(t)}">✕</button></span>`
  ).join("") + `<input class="tag-input" id="tag-input" placeholder="+ tag" aria-label="Add tag" />`;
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
    if (ev.key === "Enter" && !ev.ctrlKey && !ev.isComposing && inp.value.trim()) {
      ev.preventDefault();
      if (!S.current) return;
      const t = inp.value.trim().replace(/^#/, "");
      if (t && !S.current.tags.includes(t)) S.current.tags.push(t);
      renderTags();
      scheduleSave();
      ($("#tag-input") as HTMLInputElement).focus();
    }
  });
}

// Keep the choices inside the WebView: no transient GTK popup or blur timer.
function renderModes() {
  const trigger = $("#mode-select");
  const list = $("#mode-options");
  const label = S.modes.find(([id]) => id === S.mode)?.[1] ?? "Choose mode";
  trigger.textContent = label;
  trigger.setAttribute("aria-label", `Summarize mode: ${label}`);
  if (!list.childElementCount) {
    S.modes.forEach(([id, name], i) => {
      const option = document.createElement("button");
      option.type = "button";
      option.dataset.mode = id;
      option.textContent = name;
      option.title = `Ctrl+${i + 1}`;
      option.addEventListener("click", () => chooseMode(id));
      list.append(option);
    });
  }
  for (const item of list.querySelectorAll<HTMLButtonElement>("button")) {
    item.setAttribute("aria-pressed", String(item.dataset.mode === S.mode));
  }
}

function toggleModes(open: boolean, restoreFocus = false) {
  const trigger = $("#mode-select");
  const list = $("#mode-options");
  trigger.setAttribute("aria-expanded", String(open));
  list.hidden = !open;
  if (open) {
    const selected = list.querySelector<HTMLButtonElement>('button[aria-pressed="true"]');
    (selected ?? list.querySelector("button"))?.focus();
  } else if (restoreFocus) trigger.focus();
}

let modeWrite = Promise.resolve();
function chooseMode(id: string) {
  toggleModes(false, !$("#mode-options").hidden);
  S.mode = id;
  renderModes();
  // Rapid clicks and Ctrl+number shortcuts must persist in the same order.
  modeWrite = modeWrite.then(async () => {
    await api.setSetting("summarize_mode_default", id);
    if (S.settings) S.settings.summarize_mode_default = id;
  }).catch((err) => toast(`Could not save default mode: ${err}`, true));
}

function bindModes() {
  const picker = $("#mode-picker");
  const list = $("#mode-options");
  $("#mode-select").addEventListener("click", () => toggleModes(list.hidden));
  picker.addEventListener("keydown", (ev) => {
    if (ev.ctrlKey || ev.metaKey || ev.altKey || ev.isComposing) return;
    if (ev.key === "Escape" && !list.hidden) {
      ev.preventDefault(); ev.stopPropagation(); toggleModes(false, true);
      return;
    }
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(ev.key)) return;
    ev.preventDefault();
    if (list.hidden) { toggleModes(true); return; }
    const choices = Array.from(list.querySelectorAll("button"));
    const index = choices.findIndex((b) => b === document.activeElement);
    const next = ev.key === "Home" ? 0 : ev.key === "End" ? choices.length - 1 :
      (index + (ev.key === "ArrowDown" ? 1 : -1) + choices.length) % choices.length;
    choices[next]?.focus();
  });
  const dismissOutside = (ev: Event) => {
    if (!list.hidden && ev.target instanceof Node && !picker.contains(ev.target)) toggleModes(false);
  };
  document.addEventListener("pointerdown", dismissOutside, true);
  document.addEventListener("focusin", dismissOutside, true);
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
  const provider = S.providers.find((p) => p.id === S.settings?.active_provider_id);
  // The empty value lets the backend use the provider's own default model.
  // Without it the first listed model was sent as an explicit choice.
  const fallback = provider?.default_model ? `default (${provider.default_model})` : "default model";
  const options = [`<option value="">${escapeHtml(fallback)}</option>`];
  for (const m of S.models) options.push(`<option value="${escapeHtml(m.id)}">${escapeHtml(m.label)}</option>`);
  if (active && !S.models.some((m) => m.id === active)) {
    options.push(`<option value="${escapeHtml(active)}">${escapeHtml(active)}</option>`);
  }
  msel.innerHTML = options.join("");
  msel.value = active;
}

function renderDistill() {
  const body = $("#distill-body");
  const meta = $("#run-meta");
  const hist = $("#history-select") as HTMLSelectElement;

  const streamingHere = S.streaming && S.runIdea === S.current?.id;
  // On a phone the Summary pane hides the editor's Stop button, so offer one here.
  ($("#btn-stop-summary") as HTMLButtonElement).hidden = !streamingHere;
  if (!S.summaries[S.shownSummaryIdx]) S.shownSummaryIdx = 0;
  hist.disabled = streamingHere || !S.summaries.length;
  ($("#btn-copy-summary") as HTMLButtonElement).disabled = streamingHere ? !S.streamText : !S.summaries.length;
  ($("#btn-export-md") as HTMLButtonElement).disabled = !S.current;
  meta.title = "";
  const follow = body.scrollHeight - body.clientHeight - body.scrollTop < 40;
  if (streamingHere) {
    hist.innerHTML = `<option>streaming…</option>`;
    body.innerHTML = `<div class="md md-cursor">${renderMarkdown(S.streamText || "…")}</div>`;
    if (follow) body.scrollTop = body.scrollHeight;
    meta.textContent = "streaming";
    return;
  }
  body.scrollTop = 0;
  if (S.summaries.length === 0) {
    hist.innerHTML = `<option>no runs yet</option>`;
    body.innerHTML = `<div class="distill-empty"><span class="glyph">✦</span>Write or dictate an idea, then choose <b>Summarize</b> or press <kbd>Ctrl+Enter</kbd>.<br><br>Your saved summaries will appear here.</div>`;
    meta.textContent = "";
    return;
  }
  hist.innerHTML = S.summaries.map((s, i) =>
    `<option value="${i}">${escapeHtml(s.mode)} · ${new Date(s.created_at).toLocaleString()} </option>`
  ).join("");
  hist.value = String(S.shownSummaryIdx);
  const s = S.summaries[S.shownSummaryIdx];
  body.innerHTML = `<div class="md">${renderMarkdown(s.content)}</div>`;
  const tok = s.tokens_out != null ? ` · ${s.tokens_out} tok` : "";
  const incomplete = s.status === "truncated" ? "⚠ INCOMPLETE · " : "";
  meta.title = meta.textContent = `${incomplete}${s.provider}/${s.model} · ${(s.latency_ms / 1000).toFixed(1)}s${tok} · ${s.prompt_hash}`;
}

function renderStatus() {
  const p = S.providers.find((x) => x.id === S.settings?.active_provider_id);
  $("#privacy-state").textContent = p?.kind === "ollama" && /^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])(:|\/|$)/.test(p.base_url)
    ? "Local summaries" : "Summaries sent to selected endpoint";
  const m = S.settings?.active_model || (p?.default_model ? `${p.default_model} (default)` : "(auto)");
  $("#status-provider").textContent = p ? `${p.name} · ${m}` : "no provider";
  $("#status-count").textContent = `${S.ideaCount} ${S.ideaCount === 1 ? "idea" : "ideas"}`;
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

let listSerial = 0, openSerial = 0;
let voiceBusy = false, creating = false;
function busyEditor() {
  if (voiceBusy || S.recording) { toast("Finish dictation before changing ideas.", true); return true; }
  return false;
}
async function saved() {
  clearTimeout(S.saveTimer);
  await flushSave();
  return !S.dirty && !S.saveInFlight;
}
async function loadIdeas() {
  const request = ++listSerial;
  const ideas = await api.listIdeas(S.activeCluster);
  if (request !== listSerial) return;
  S.ideas = ideas;
  renderIdeas();
}

// Ideas can change on another device: on the phone while the computer sits
// idle, or on the computer while the phone is in a pocket. Catch up when this
// window comes back into view. The open idea is replaced only when it has no
// unsaved edits here and nothing is running on it.
let lastCatchUp = 0;
async function catchUp() {
  if (Date.now() - lastCatchUp < 2000) return;
  lastCatchUp = Date.now();
  try { await refreshClusters(); await loadIdeas(); } catch { return; }
  const cur = S.current;
  const idle = () => !S.dirty && !S.saveInFlight && !S.streaming && !voiceBusy && !S.recording;
  if (!cur || !idle()) return;
  const gen = S.editGen, serial = openSerial;
  let fresh: Idea | null;
  try { fresh = await api.getIdea(cur.id); } catch { return; }
  // A deleted idea is handled by the save path's recovery when it is edited.
  if (!fresh || fresh.updated_at === cur.updated_at) return;
  if (S.current?.id !== cur.id || S.editGen !== gen || openSerial !== serial || !idle()) return;
  S.current = fresh;
  ($("#editor-title") as HTMLInputElement).value = fresh.title;
  ($("#editor-body") as HTMLTextAreaElement).value = fresh.body;
  renderPin();
  renderTags();
  renderIdeas();
  try { S.summaries = await api.listSummaries(fresh.id); S.shownSummaryIdx = 0; renderDistill(); } catch { /* keep the old list */ }
}

async function openIdea(id: string) {
  try {
    await openIdeaInner(id);
  } catch (err) {
    toast(`could not open idea: ${err}`, true);
  }
}

async function openIdeaInner(id: string) {
  if (busyEditor()) return;
  const request = ++openSerial;
  if (!await saved() || request !== openSerial) return;
  const gen = S.editGen;
  const [shown, history] = await Promise.all([api.getIdea(id), api.listSummaries(id)]);
  if (request !== openSerial || S.editGen !== gen || busyEditor()) return;
  if (!shown) { await loadIdeas(); toast("That idea no longer exists.", true); return; }
  invalidateTriageResult();
  S.current = shown;
  S.summaries = history;
  showPane("editor");
  S.shownSummaryIdx = 0;
  ($("#editor-title") as HTMLInputElement).value = shown.title;
  ($("#editor-body") as HTMLTextAreaElement).value = shown.body;
  renderPin();
  renderTags();
  renderIdeas();
  renderDistill();
  setSaveState("saved");
}

async function newIdea() {
  if (creating || busyEditor()) return;
  creating = true;
  try {
    if (!await saved()) return;
    const cluster = S.activeCluster ?? "inbox";
    const current = S.current;
    if (!current || current.cluster_id !== cluster || current.title || current.body || current.pinned || current.tags.length || S.summaries.length) {
      const id = ++openSerial, gen = S.editGen;
      const idea = await api.createIdea({ cluster_id: cluster, source: "app" });
      await Promise.all([refreshClusters(), loadIdeas()]);
      if (id !== openSerial || gen !== S.editGen) return;
      await openIdea(idea.id);
    }
    showPane("editor");
    $("#editor-body").focus();
  } catch (error) { toast(`Could not create idea: ${error}`, true); }
  finally { creating = false; }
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
  if (!S.settings?.triage_enabled) return;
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
    const suggestion = await api.triageCapture(text);
    const editorTitle = ($("#editor-title") as HTMLInputElement).value;
    const editorBody = ($("#editor-body") as HTMLTextAreaElement).value;
    if (serial !== triageRequestSerial || S.current?.id !== ideaId) return;
    if (S.editGen !== editGeneration || editorTitle !== snapshot.title || editorBody !== snapshot.body) {
      result.textContent = "The note changed while the suggestion was running. Request a fresh suggestion.";
      return;
    }

    const heading = document.createElement("strong");
    heading.textContent = `Suggested kind: ${suggestion.choice}`;
    const details = document.createElement("span");
    details.textContent = `Local advisory · uncalibrated model output · ${suggestion.model_used}${suggestion.escalated ? " (escalated)" : ""}`;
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

async function keepBothIdeaVersions(
  snapshot: IdeaWrite & { id: string },
  gen: number,
): Promise<string | undefined> {
  try {
    const stored = await api.getIdea(snapshot.id);
    if (!stored) {
      S.dirty = true;
      setSaveState("dirty");
      toast("save failed: idea changed elsewhere, then disappeared", true);
      return undefined;
    }
    if (saveConflictAction(snapshot, stored) === "adopt-stored") {
      if (S.current?.id === snapshot.id) S.current.updated_at = stored.updated_at;
      if (S.editGen === gen && S.current?.id === snapshot.id) {
        S.dirty = false;
        setSaveState("saved");
      } else {
        S.dirty = true;
        setSaveState("dirty");
      }
      return undefined;
    }
    const forked = await api.createIdea({
      cluster_id: snapshot.cluster_id,
      title: snapshot.title,
      body: snapshot.body,
      tags: [...snapshot.tags],
      source: "app",
    });
    let current = forked;
    if (snapshot.pinned) {
      try {
        const updatedAt = await api.updateIdea({
          id: forked.id,
          title: snapshot.title,
          body: snapshot.body,
          tags: [...snapshot.tags],
          cluster_id: snapshot.cluster_id,
          pinned: true,
          expected_updated_at: forked.updated_at,
        });
        current = { ...forked, pinned: true, updated_at: updatedAt };
      } catch {
        // The text is already stored on the new idea. Pin can be set later.
      }
    }
    if (S.current?.id === snapshot.id) {
      S.current = current;
      S.summaries = [];
      S.shownSummaryIdx = 0;
      renderDistill();
      if (S.editGen === gen) {
        S.dirty = false;
        setSaveState("saved");
      } else {
        S.dirty = true;
        setSaveState("dirty");
      }
    }
    toast("Saved your copy as a separate idea. The other version was left in place.");
    await loadIdeas();
    return S.current?.id === current.id ? current.id : undefined;
  } catch (err) {
    S.dirty = true;
    setSaveState("dirty");
    toast(`save failed: ${String(err)}`, true);
    return undefined;
  }
}

async function flushSave(): Promise<void> {
  // Wait for the entire write, including conflict recovery, not just its IPC.
  if (S.saveInFlight) return S.saveInFlight;
  const saving = writeGeneration();
  S.saveInFlight = saving;
  try { await saving; } finally { S.saveInFlight = null; }
}

async function writeGeneration(): Promise<void> {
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
  };
  idea.title = snapshot.title;
  idea.body = snapshot.body;
  setSaveState("saving");
  const write = api.updateIdea(snapshot);
  let recoveredId: string | undefined;
  try {
    const updatedAt = await write;
    if (S.current?.id === snapshot.id) S.current.updated_at = updatedAt;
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
    if (isIdeaConflict(err)) {
      recoveredId = await keepBothIdeaVersions(snapshot, gen);
    } else if (msg.includes("idea not found")) {
      const recovered = await recoverMissingIdea(idea);
      if (recovered && S.current?.id === recovered.id) recoveredId = recovered.id;
    } else {
      S.dirty = true;
      setSaveState("dirty");
      toast(`save failed: ${msg}`, true);
    }
  }
  const retryId = saveRetryTarget(
    snapshot.id,
    S.current?.id,
    S.editGen !== gen,
    recoveredId,
  );
  if (S.dirty && retryId && S.current?.id === retryId) return writeGeneration();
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
      title, body, tags: orphan.tags, source: "app",
    });
  } catch (err2) {
    setSaveState("dirty");
    toast(`recovery failed: ${err2}`, true);
    return null;
  }

  const canAdopt = S.current?.id === orphan.id;
  if (canAdopt) {
    S.current = fresh;
    S.dirty = S.editGen !== editGen;
    S.summaries = [];
    S.shownSummaryIdx = 0;
    setSaveState(S.dirty ? "dirty" : "saved");
    renderPin(); // the new idea starts unpinned; don't keep showing the old pin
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
// True from a Summarize press until the stream starts (or the press fails).
// Without it, a second press during the save before streaming starts a
// second paid run.
let summarizeStarting = false;

async function startSummarize() {
  if (S.streaming) return startSummarizeAttempt(false);
  if (busyEditor()) return;
  if (summarizeStarting) return;
  summarizeStarting = true;
  try {
    return await startSummarizeAttempt(false);
  } finally {
    summarizeStarting = false;
  }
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
  if (!await saved() || !S.current) return;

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
      // Streaming now guards against a double start; a press after a Stop
      // must not be ignored while the cancelled call is still returning.
      summarizeStarting = false;
      S.streamText = "";
      // Generate the id before invoke: stream events may arrive during await.
      const runId = crypto.randomUUID();
      S.runId = runId;
        S.runIdea = ideaId;
        showPane("summary");
        $("#distill-body").scrollTop = 0;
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
  if (S.runIdea === S.current?.id && !S.streamText) showPane("editor");
  S.streaming = false;
  S.runId = null;
  S.runIdea = null;
  const btn = $("#btn-summarize");
  btn.classList.remove("streaming");
  btn.innerHTML = `✦ Summarize <span class="kbd-hint" style="opacity:.7;font-weight:400">⌃↵</span>`;
}

// ---------------------------------------------------------------------------
// dictation
// ---------------------------------------------------------------------------
async function toggleDictation() {
  if (voiceBusy && !S.recording) return;
  if (S.recording) {
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording");
    btn.textContent = "🎙";
    btn.disabled = true;
    $("#status-dictation").textContent = "Transcribing locally…";
    try {
      const res = await api.stopDictation();
      if (res.text && S.current) {
        const ta = $("#editor-body") as HTMLTextAreaElement;
        const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
        ta.value = ta.value + sep + res.text;
        scheduleSave();
        toast(`dictated ${res.duration_secs.toFixed(0)}s → ${res.text.length} chars`);
      } else if (!res.text) {
        toast("no speech detected");
      }
    } catch (err) {
      toast(`dictation failed: ${err}`, true);
    } finally {
      voiceBusy = false;
      btn.disabled = false;
      $("#status-dictation").textContent = "";
    }
    return;
  }
  // start
  if (!S.current) await newIdea();
  if (!S.current || voiceBusy) return;
  voiceBusy = true;
  try {
    await api.startDictation();
    voiceBusy = true;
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
    voiceBusy = false;
    toast(`cannot record: ${err}`, true);
  }
}

// ---------------------------------------------------------------------------
// search palette
// ---------------------------------------------------------------------------
let searchHits: { id: string }[] = [];
let searchSel = 0, searchSerial = 0;
let searchDebounce: ReturnType<typeof setTimeout>;
let searchTask: Promise<void> | undefined;
function resetSearch() {
  clearTimeout(searchDebounce);
  searchSerial++;
  searchTask = undefined;
  searchHits = [];
  searchSel = 0;
  $("#search-results").replaceChildren();
  markSearchSelection();
}

function openSearch() {
  resetSearch();
  showOverlay("search-overlay");
  const inp = $("#search-input") as HTMLInputElement;
  inp.value = "";
  $("#search-results").innerHTML = `<div class="search-empty">Type to search titles, bodies, and tags.</div>`;
  inp.focus();
}
function closeSearch() { resetSearch(); hideOverlay("search-overlay"); }

function markSearchSelection() {
  const inp = $("#search-input");
  const hits = document.querySelectorAll(".search-hit");
  hits.forEach((h, i) => {
    h.classList.toggle("selected", i === searchSel);
    h.setAttribute("aria-selected", String(i === searchSel));
  });
  inp.setAttribute("aria-expanded", String(hits.length > 0));
  if (hits.length > 0) inp.setAttribute("aria-activedescendant", `search-hit-${searchSel}`);
  else inp.removeAttribute("aria-activedescendant");
}

async function runSearch(q: string) {
  const ticket = ++searchSerial;
  const box = $("#search-results");
  if (!q.trim()) {
    box.innerHTML = `<div class="search-empty">Type to search titles, bodies, and tags.</div>`;
    searchHits = [];
    return;
  }
  let hits: Awaited<ReturnType<typeof api.search>>;
  try {
    hits = await api.search(q);
    if (ticket !== searchSerial) return;
  } catch (err) {
    if (ticket !== searchSerial) return;
    box.innerHTML = `<div class="search-empty">Search failed: ${escapeHtml(String(err))}</div>`;
    searchHits = [];
    return;
  }
  searchHits = hits.map((h) => ({ id: h.idea.id }));
  searchSel = 0;
  if (hits.length === 0) {
    box.innerHTML = `<div class="search-empty">No matches.</div>`;
    return;
  }
  box.innerHTML = hits.map((h, i) => {
    const snip = escapeHtml(h.snippet).replace(/⸢/g, "<mark>").replace(/⸥/g, "</mark>");
    return `<div class="search-hit ${i === 0 ? "selected" : ""}" data-idx="${i}" id="search-hit-${i}" role="option" aria-selected="${i === 0}">
      <div class="hit-title">${escapeHtml(h.idea.title || h.idea.preview.slice(0, 50) || "Untitled")}</div>
      <div class="hit-snippet">${snip}</div></div>`;
  }).join("");
  markSearchSelection();
  announce(`${hits.length} ${hits.length === 1 ? "match" : "matches"}`);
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

/**
 * Ask the operator to press the chord they want for a shortcut.
 *
 * Returns the canonical chord string, or null if the operator cancelled.
 * The backend validates the chord and owns the collision check, so this only
 * captures the key press and shows what was captured.
 */
async function pickShortcutChord(body: HTMLElement, action: string): Promise<string | null> {
  const label = action === "quick-capture"
    ? "Quick Capture"
    : action === "dictation-hold"
      ? "Dictation (hold)"
      : "Dictation (toggle)";

  const overlay = document.createElement("div");
  overlay.className = "overlay";
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-modal", "true");
  overlay.setAttribute("aria-label", `Choose a shortcut for ${label}`);
  const dialog = document.createElement("div");
  dialog.className = "dialog";
  dialog.innerHTML = `
    <div class="dialog-header"><span>Shortcut for ${escapeHtml(label)}</span></div>
    <div class="dialog-body">
      <p style="margin-bottom:10px">Press the key or chord you want to use, then choose <b>Use this chord</b>.</p>
      <p id="sc-pick-readout" role="status" aria-live="polite" style="font-family:var(--mono);font-size:13px;color:var(--fg-bright);min-height:22px">waiting for a key…</p>
      <p class="hint" style="margin-top:8px">Numpad keys are captured by physical position, so they work the same with NumLock on or off. A bare letter is rejected — use a modifier with it.</p>
    </div>
    <div class="dialog-footer">
      <button id="sc-pick-cancel">Cancel</button>
      <button class="primary" id="sc-pick-apply" disabled>Use this chord</button>
    </div>`;
  overlay.appendChild(dialog);
  body.appendChild(overlay);

  const readout = dialog.querySelector("#sc-pick-readout") as HTMLElement;
  const applyBtn = dialog.querySelector("#sc-pick-apply") as HTMLButtonElement;
  const cancelBtn = dialog.querySelector("#sc-pick-cancel") as HTMLButtonElement;

  let captured: string | null = null;
  let finish: (value: string | null) => void = () => {};
  const onKey = (ev: KeyboardEvent) => {
    // Nothing behind the picker (settings, editor, global shortcuts) sees keys.
    ev.stopPropagation();
    const noMods = !ev.ctrlKey && !ev.altKey && !ev.metaKey;
    if (ev.key === "Escape") { ev.preventDefault(); finish(null); return; }
    // Bare Tab, Enter and Space operate the picker's own buttons; they can't be
    // shortcuts anyway (the backend needs a modifier for them).
    if (noMods && ev.key === "Tab") {
      ev.preventDefault();
      const order = [cancelBtn, applyBtn].filter((b) => !b.disabled);
      const i = order.indexOf(document.activeElement as HTMLButtonElement);
      const next = order[(i + (ev.shiftKey ? -1 : 1) + order.length) % order.length] ?? cancelBtn;
      next.focus();
      return;
    }
    if (noMods && !ev.shiftKey && (ev.key === "Enter" || ev.key === " ")) return;
    ev.preventDefault();
    const chord = chordFromKeyEvent(ev.code, {
      ctrl: ev.ctrlKey,
      alt: ev.altKey,
      shift: ev.shiftKey,
      super: ev.metaKey,
    });
    if (!chord) {
      readout.textContent = "that key cannot be used alone — try one with a modifier";
      captured = null;
      applyBtn.disabled = true;
      return;
    }
    captured = chord;
    readout.textContent = formatChord(chord);
    applyBtn.disabled = false;
    applyBtn.focus();
  };
  document.addEventListener("keydown", onKey, true);

  return await new Promise<string | null>((resolve) => {
    finish = (value: string | null) => {
      document.removeEventListener("keydown", onKey, true);
      overlay.remove();
      resolve(value);
    };
    cancelBtn.addEventListener("click", () => finish(null));
    overlay.addEventListener("click", (ev) => { if (ev.target === overlay) finish(null); });
    applyBtn.addEventListener("click", () => finish(captured));
    cancelBtn.focus();
  });
}

async function openSettings() {
  showOverlay("settings-overlay");
  S.settings = await api.getSettings(); // always re-read persisted settings
  // Open at the top each time, with focus inside the dialog.
  $("#settings-body").scrollTop = 0;
  await renderSettings();
  $("#settings-body").scrollTop = 0;
  if (!$("#settings-overlay").classList.contains("hidden")) $("#settings-close").focus();
}
function closeSettings() { hideOverlay("settings-overlay"); }

async function renderSettings() {
  const body = $("#settings-body");
  const providers = await api.listProviders();
  S.providers = providers;
  const cards = providers.map((p) => `
    <div class="provider-card" data-provider="${escapeHtml(p.id)}">
      <div class="p-head">
        <span class="p-name">${escapeHtml(p.name)}</span>
        <span class="p-kind">${p.kind === "ollama" ? "local" : "openai-compatible"}</span>
        <span class="spacer"></span>
        ${p.id !== "ollama" && !IS_PHONE ? `<button class="ghost icon p-delete" title="Remove provider">🗑</button>` : ""}
      </div>
      <div class="provider-grid">
        <label>Base URL</label><input class="p-url" value="${escapeHtml(p.base_url)}" ${IS_PHONE ? 'readonly title="Change the address on your computer"' : ""} />
        <label>Model</label><input class="p-model" value="${escapeHtml(p.default_model)}" placeholder="default model id" />
        ${p.kind === "openai_compat" ? `<label>API key</label><input class="p-key" type="password" placeholder="${p.has_key ? "•••••••• (stored — leave blank to keep)" : "paste key"}" />` : ""}
      </div>
      <div class="provider-actions">
        <button class="p-save">Save</button>
        <button class="p-test">Test connection</button>
        <span class="test-result"></span>
      </div>
    </div>`).join("");

  body.innerHTML = `
    <div class="settings-section">
      <h3>LLM providers</h3>
      ${cards}
      ${IS_PHONE ? `<div class="hint">Add, remove, or change a provider's address on your computer. Here you can pick a model, set a key, and test.</div>`
        : `<button id="add-provider">+ Add OpenAI-compatible provider</button>`}
      <div style="font-size:11px;color:var(--muted);margin-top:8px">
        Presets: NVIDIA NIM (integrate.api.nvidia.com/v1), OpenRouter (openrouter.ai/api/v1, use :free models),
        Groq (api.groq.com/openai/v1), Gemini (generativelanguage.googleapis.com/v1beta/openai).
        Keys stay in the local DB (file perms 0600) and are only sent to the configured base URL.
      </div>
    </div>
    <div class="settings-section">
      <h3>Optional tools</h3>
      <div class="settings-row">
        <input id="triage-opt-in" type="checkbox" ${S.settings?.triage_enabled ? "checked" : ""} />
        <label for="triage-opt-in">Show “Suggest kind” in the editor</label>
      </div>
      <p>Uses local TEV models only when clicked. Not needed for capture or summaries.</p>
    </div>
    <div class="settings-section desktop-only">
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
    <div class="settings-section desktop-only">
      <h3>Wake word</h3>
      <div class="settings-row">
        <label>Status</label>
        <span id="ww-status" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
      </div>
      <div class="settings-row">
        <input type="checkbox" id="ww-enabled" ${S.settings?.wake_word_enabled ? "checked" : ""} />
        <label for="ww-enabled">Enable “Hey Spark”</label>
      </div>
      <div class="settings-row">
        <input type="checkbox" id="ww-any" disabled />
        <label for="ww-any">Allow any voice saying “Hey Spark”</label>
      </div>
      <div class="hint">Turn off Hey Spark to change the voice filter. Any voice includes people nearby and media playback.
      </div>
      <div class="settings-row">
        <label>Enrolled template</label>
        <span id="ww-model" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
      </div>
      <div class="settings-row">
        <button class="ghost" id="ww-enroll">Enroll phrase (5 × 2.5s)</button>
      </div>
      <div class="settings-row">
        <button class="ghost" id="ww-start">Start listener</button>
        <button class="ghost" id="ww-stop">Pause until restart</button>
      </div>
      <div style="font-size:11px;color:var(--muted)">Say “Hey Spark” and wait for Quick Capture to show Listening, then dictate a draft. Say “Hey Spark” and your note in one breath to save directly to Inbox. Speech is transcribed locally and may be misheard. When enabled, listening resumes on launch and continues in the tray. Choose Quit to exit. API keys for hosted models stay in the local database (owner-only file), not a system keyring.</div>
    </div>
    <div class="settings-section desktop-only">
      <h3>Phone &amp; iPad</h3>
      <div id="bridge-body" class="hint">checking…</div>
    </div>
    <div class="settings-section desktop-only">
      <h3>Global shortcuts</h3>
      <div class="settings-row">
        <label>Quick Capture</label>
        <span id="sc-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-sc">Change…</button>
        <button class="ghost" id="remove-sc" hidden>Remove</button>
      </div>
      <div class="settings-row">
        <label>Dictation (hold)</label>
        <span id="dh-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-dh">Change…</button>
        <button class="ghost" id="remove-dh" hidden>Remove</button>
      </div>
      <div class="settings-row">
        <label>Dictation (toggle)</label>
        <span id="dt-trigger" style="font-family:var(--mono);font-size:11px;color:var(--fg-bright);margin-right:8px">checking…</span>
        <button class="ghost" id="configure-dt">Change…</button>
        <button class="ghost" id="remove-dt" hidden>Remove</button>
      </div>
      <div id="shortcut-owner-note" class="hint"></div>
      <div class="hint">Dictation behaviour is fixed by the row you bind: <b>hold</b> records while the key is held, <b>toggle</b> starts on the first press and stops on the next. Numpad keys are bound by physical position, so they work the same with NumLock on or off.</div>
    </div>
    <div class="settings-section kbd-help desktop-only">
      <h3>Keyboard</h3>
      <table>
        <tr><td><kbd>Ctrl+Enter</kbd></td><td>Summarize / stop stream</td></tr>
        <tr><td><kbd>Ctrl+N</kbd></td><td>New idea</td></tr>
        <tr><td><kbd>Ctrl+K</kbd></td><td>Search</td></tr>
        <tr><td><kbd>Ctrl+S</kbd></td><td>Force save</td></tr>
        <tr><td><kbd>Ctrl+Shift+C</kbd></td><td>Copy summary</td></tr>
        <tr><td><kbd>Ctrl+1…6</kbd></td><td>Switch mode</td></tr>
      </table>
    </div>`;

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
        if (p.has_key && url !== p.base_url && !key && !confirm("Changing the endpoint clears its stored key. Continue?")) return;
        await api.upsertProvider({ id, kind: p.kind, name: p.name, base_url: url, default_model: model, api_key: key });
        toast(`${p.name} saved`);
        await refreshProviders();
        await renderSettings();
      } catch (err) { toast(`save failed: ${err}`, true); }
    });
    card.querySelector(".p-test")!.addEventListener("click", async () => {
      result.className = "test-result";
      result.textContent = "testing…";
      try {
        const model = (card.querySelector(".p-model") as HTMLInputElement).value.trim() || undefined;
        if ((card.querySelector(".p-url") as HTMLInputElement).value.trim() !== p.base_url ||
            (card.querySelector(".p-key") as HTMLInputElement | null)?.value) throw new Error("Save the new endpoint and key before testing.");
        const msg = await api.testProvider(id, model);
        result.textContent = msg;
      } catch (err) {
        result.className = "test-result err";
        result.textContent = String(err);
      }
    });
    card.querySelector(".p-delete")?.addEventListener("click", async () => {
      if (!confirm(`Remove provider "${p.name}"?`)) return;
      try {
        await api.deleteProvider(id);
        await refreshProviders();
        await renderSettings();
      } catch (err) { toast(`could not remove provider: ${err}`, true); }
    });
  });

  body.querySelector("#add-provider")?.addEventListener("click", async () => {
    const name = prompt("Provider name (e.g. OpenRouter, Groq, Gemini):");
    if (!name) return;
    const url = prompt("Base URL (OpenAI-compatible, ending in /v1):", "https://openrouter.ai/api/v1");
    if (!url) return;
    try {
      await api.upsertProvider({ kind: "openai_compat", name, base_url: url });
      await refreshProviders();
      await renderSettings();
    } catch (err) { toast(`could not add provider: ${err}`, true); }
  });

  const follow = body.querySelector("#follow-theme") as HTMLInputElement | null;
  follow?.addEventListener("change", async () => {
    try {
      await api.setSetting("follow_omarchy_theme", follow.checked ? "1" : "0");
      S.settings = await api.getSettings();
      await applyTheme();
    } catch (err) {
      follow.checked = !follow.checked;
      toast(`could not change the theme setting: ${err}`, true);
    }
  });
  body.querySelector("#reload-theme")?.addEventListener("click", async () => {
    await applyTheme();
    toast("theme reloaded from Omarchy");
  });

  // Phone & iPad (Tailscale web bridge). Desktop only.
  if (!IS_PHONE) void (async () => {
    const box = body.querySelector("#bridge-body") as HTMLElement | null;
    if (!box) return;
    const render = (st: import("./api").BridgeStatus) => {
      const devices = st.devices.length
        ? st.devices.map(d => `<div class="settings-row"><label>${escapeHtml(d)}</label><button class="ghost" data-revoke="${escapeHtml(d)}">Revoke</button></div>`).join("")
        : `<div class="hint">No devices paired yet.</div>`;
      box.innerHTML = `
        <div class="settings-row">
          <label>Open Spark on your phone or iPad</label>
          <button class="ghost" id="bridge-toggle" ${st.problem && !st.enabled ? "disabled" : ""}>${st.enabled ? "Turn off" : "Turn on"}</button>
        </div>
        <div class="hint">${st.problem ? `Unavailable: ${escapeHtml(st.problem)}` :
          st.enabled ? `On. Reachable only from devices on your Tailscale network at <code>${escapeHtml(st.url ?? "")}</code>.` :
          "Off. Nothing is listening on the network. Turning it on publishes Spark to your tailnet over HTTPS. Each device is tied to a key that never leaves it, so a copied link or token does not work anywhere else."}</div>
        ${st.enabled ? `
          <div class="settings-row">
            <input id="bridge-name" placeholder="Device name (e.g. iPad)" maxlength="64" style="flex:1">
            <button class="ghost" id="bridge-pair">Show QR code</button>
          </div>
          <div id="bridge-link"></div>
          <div id="bridge-requests"></div>
          ${devices}` : ""}`;
      (box.querySelector("#bridge-toggle") as HTMLButtonElement | null)?.addEventListener("click", async (ev) => {
        const btn = ev.currentTarget as HTMLButtonElement; btn.disabled = true;
        try { render(await api.bridgeSetEnabled(!st.enabled)); }
        catch (err) { toast(`phone access: ${err}`, true); btn.disabled = false; }
      });
      (box.querySelector("#bridge-pair") as HTMLButtonElement | null)?.addEventListener("click", async (ev) => {
        const btn = ev.currentTarget as HTMLButtonElement;
        const name = (box.querySelector("#bridge-name") as HTMLInputElement).value.trim();
        if (!name) { toast("name the device first", true); return; }
        btn.disabled = true;
        try {
          const offer = await api.bridgeOfferPairing(name);
          const link = box.querySelector("#bridge-link") as HTMLElement;
          // The QR arrives as SVG from our own backend; show it as an image so it
          // is never parsed as page markup.
          const qr = "data:image/svg+xml;base64," + btoa(offer.qr_svg);
          link.innerHTML = `
            <div class="hint">Scan with the camera on <b>${escapeHtml(name)}</b>. It opens Spark and pairs that device. This code works once and expires in ${Math.round(offer.expires_in_secs / 60)} minutes.</div>
            <img alt="QR code to pair ${escapeHtml(name)}" src="${qr}" style="width:240px;height:240px;background:#fff;padding:8px;border-radius:8px;display:block;margin:8px 0">
            <div class="settings-row"><span id="bridge-wait" class="hint">Waiting for the device…</span>
              <button class="ghost" id="bridge-copy">Copy link</button></div>`;
          (box.querySelector("#bridge-copy") as HTMLButtonElement).onclick = async () => {
            await navigator.clipboard.writeText(offer.url); toast("link copied");
          };
          // Watch for the device to appear so the screen can confirm it worked.
          const deadline = Date.now() + offer.expires_in_secs * 1000;
          const poll = setInterval(async () => {
            if (!document.body.contains(link) || Date.now() > deadline) { clearInterval(poll); return; }
            try {
              const st = await api.bridgeStatus();
              if (st.devices.includes(name)) { clearInterval(poll); toast(`${name} paired`); render(st); }
            } catch { /* keep waiting */ }
          }, 1500);
        } catch (err) { toast(`pairing failed: ${err}`, true); }
        finally { btn.disabled = false; }
      });
      box.querySelectorAll<HTMLButtonElement>("[data-revoke]").forEach(b => b.addEventListener("click", async () => {
        try { await api.bridgeRevokeDevice(b.dataset.revoke!); render(await api.bridgeStatus()); toast("device revoked"); }
        catch (err) { toast(`revoke failed: ${err}`, true); }
      }));
    };
    // Devices that asked to be paired (an installed Home Screen app, for example).
    // The operator confirms the six digits match the device's screen, then approves.
    // Redrawn only when the set of requests changes, so a name being typed
    // into a row (and its focus) survives the 2-second refresh.
    let shownRequests = "";
    const renderRequests = async () => {
      const slot = box.querySelector("#bridge-requests") as HTMLElement | null;
      if (!slot) return;
      let reqs: import("./api").PairingRequestView[] = [];
      try { reqs = await api.bridgePendingRequests(); } catch { return; }
      const key = reqs.map(r => `${r.id}:${r.code}`).join("|");
      if (key === shownRequests && slot.isConnected) return;
      shownRequests = key;
      if (!reqs.length) { slot.innerHTML = ""; return; }
      slot.innerHTML = `<div class="hint"><b>Devices asking to pair.</b> Approve only if the code on the device's screen matches.</div>` +
        reqs.map(r => `
          <div class="settings-row" data-req="${escapeHtml(r.id)}">
            <label><b style="font-family:var(--mono);letter-spacing:.12em">${escapeHtml(r.code)}</b> ${escapeHtml(r.label)}</label>
            <input class="req-name" value="${escapeHtml(r.label)}" maxlength="64" style="width:130px">
            <button class="ghost req-approve">Approve</button>
            <button class="ghost req-deny">Deny</button>
          </div>`).join("");
      slot.querySelectorAll<HTMLElement>("[data-req]").forEach(row => {
        const id = row.dataset.req!;
        (row.querySelector(".req-approve") as HTMLButtonElement).onclick = async () => {
          const name = (row.querySelector(".req-name") as HTMLInputElement).value.trim();
          if (!name) { toast("name the device first", true); return; }
          try { await api.bridgeApproveRequest(id, name); toast(`${name} paired`); render(await api.bridgeStatus()); }
          catch (err) { toast(`approve failed: ${err}`, true); }
        };
        (row.querySelector(".req-deny") as HTMLButtonElement).onclick = async () => {
          await api.bridgeDenyRequest(id).catch(() => {}); void renderRequests();
        };
      });
    };
    const requestTimer = setInterval(() => {
      if (!document.body.contains(box)) { clearInterval(requestTimer); return; }
      if ($("#settings-overlay").classList.contains("hidden")) return; // nobody is looking
      void renderRequests();
    }, 2000);
    try { render(await api.bridgeStatus()); void renderRequests(); }
    catch { (body.querySelector("#bridge-body") as HTMLElement).closest(".settings-section")?.remove(); }
  })();

  const di = body.querySelector("#dictation-info") as HTMLElement;
  if (IS_PHONE) {
    di.textContent = "Press 🎙 to record with this device's microphone; press again to stop. Your computer transcribes it with its local model, so audio never goes to an outside service.";
  } else try {
    const st = await api.dictationStatus();
    di.innerHTML = st.recorder_available && st.transcriber_available
      ? `Ready: <b>pw-record</b> → <b>voxtype transcribe</b> (your configured local model).<br>
         Press 🎙 to record as long as you like; press again to stop & transcribe into the buffer.`
      : `Unavailable: recorder=${st.recorder_available}, transcriber=${st.transcriber_available}. Install pipewire + voxtype.`;
  } catch { di.textContent = "status check failed"; }

  const triage = body.querySelector<HTMLInputElement>("#triage-opt-in")!;
  triage.addEventListener("change", async () => {
    triage.disabled = true;
    try {
      await api.setSetting("triage_enabled", triage.checked ? "1" : "0");
      if (S.settings) S.settings.triage_enabled = triage.checked;
      $("#btn-triage").hidden = !triage.checked;
      if (!triage.checked) invalidateTriageResult();
    } catch (err) {
      triage.checked = !!S.settings?.triage_enabled;
      toast(`Could not save suggestion setting: ${err}`, true);
    } finally { triage.disabled = false; }
  });

  // Everything below wires the global-shortcut and wake-word sections, which
  // belong to the computer and are not rendered on a phone.
  if (IS_PHONE) return;

  // Global shortcuts status
  //
  // The native (Hyprland) owner is authoritative when it is available: it owns
  // the persistent binding and reports the live chord from the compositor.
  // The portal owner is a fallback for desktops whose portal can capture keys.
  let nativeOwner = false;
  try {
    nativeOwner = await api.nativeShortcutsAvailable();
  } catch { nativeOwner = false; }

  const ownerNote = body.querySelector("#shortcut-owner-note") as HTMLElement;
  const setTrigger = (id: string, chord: string | undefined) => {
    const el = body.querySelector(`#${id}`) as HTMLElement;
    el.textContent = chord ? formatChord(chord) : "not bound";
    return el;
  };
  const setRemoveVisible = (id: string, bound: boolean) => {
    const el = body.querySelector(`#${id}`) as HTMLButtonElement;
    el.hidden = !bound;
  };

  async function updateShortcutTriggers() {
    if (nativeOwner) {
      try {
        const bindings = await api.nativeShortcutsStatus();
        const map = Object.fromEntries(bindings.map(b => [b.action, b.trigger]));
        setTrigger("sc-trigger", map["quick-capture"]);
        setTrigger("dh-trigger", map["dictation-hold"]);
        setTrigger("dt-trigger", map["dictation-toggle"]);
        setRemoveVisible("remove-sc", !!map["quick-capture"]);
        setRemoveVisible("remove-dh", !!map["dictation-hold"]);
        setRemoveVisible("remove-dt", !!map["dictation-toggle"]);
        return;
      } catch { /* fall through to the portal view */ }
    }
    try {
      const bindings = await api.globalShortcutsStatus();
      const map = Object.fromEntries(bindings.map(b => [b.action, b.trigger]));
      setTrigger("sc-trigger", map["quick-capture"] || map["desktop-capture"]);
      setTrigger("dh-trigger", map["dictation-hold"]);
      setTrigger("dt-trigger", map["dictation-toggle"]);
      (body.querySelector("#configure-sc") as HTMLButtonElement).hidden = !!map["desktop-capture"];
      setRemoveVisible("remove-sc", false);
      setRemoveVisible("remove-dh", false);
      setRemoveVisible("remove-dt", false);
    } catch { /* ignore */ }
  }

  ownerNote.textContent = nativeOwner
    ? "These shortcuts are saved in your Hyprland configuration and stay after Spark restarts. Spark writes only its own marked lines and never edits your other bindings."
    : "Your desktop portal cannot capture keys here, so shortcut assignment is unavailable. Edit your desktop's keybinding settings instead.";

  await updateShortcutTriggers();

  // Configure buttons
  const wireConfigure = (buttonId: string, action: string) => {
    const btn = body.querySelector(`#${buttonId}`) as HTMLButtonElement;
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      try {
        if (nativeOwner) {
          const chord = await pickShortcutChord(body, action);
          if (!chord) return;
          const msg = await api.nativeShortcutAssign(action, chord);
          await updateShortcutTriggers();
          toast(msg);
        } else {
          const msg = await api.configureGlobalShortcut(action);
          await updateShortcutTriggers();
          toast(msg);
        }
      } catch (err) {
        toast(`shortcut setup failed: ${err}`, true);
      } finally {
        btn.disabled = false;
        // The picker is gone; put focus back where the user started.
        if (document.contains(btn)) btn.focus();
      }
    });
  };
  wireConfigure("configure-sc", "quick-capture");
  wireConfigure("configure-dh", "dictation-hold");
  wireConfigure("configure-dt", "dictation-toggle");

  // Remove buttons (native owner only)
  const wireRemove = (buttonId: string, action: string) => {
    const btn = body.querySelector(`#${buttonId}`) as HTMLButtonElement;
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      try {
        const msg = await api.nativeShortcutRemove(action);
        await updateShortcutTriggers();
        toast(msg);
      } catch (err) {
        toast(`could not remove shortcut: ${err}`, true);
      } finally { btn.disabled = false; }
    });
  };
  wireRemove("remove-sc", "quick-capture");
  wireRemove("remove-dh", "dictation-hold");
  wireRemove("remove-dt", "dictation-toggle");

  // Wake word UI wiring
  const wwEnabled = body.querySelector("#ww-enabled") as HTMLInputElement;
  const wwAny = body.querySelector("#ww-any") as HTMLInputElement;
  wwAny.addEventListener("change", async () => {
    wwAny.disabled = wwEnabled.disabled = true;
    try {
      const current = await api.wakeWordStatus();
      await api.wakeWordSetConfig({ ...current, any_voice: wwAny.checked });
    } catch (err) { toast(`Could not change voice filter: ${err}`, true); }
    finally { wwEnabled.disabled = false; await updateWakeWordStatus(); }
  });
  wwEnabled.addEventListener("change", async () => {
    try {
      // Persist via the plain settings key AND sync the live manager.
      wwEnabled.disabled = wwAny.disabled = true;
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
    } finally { wwEnabled.disabled = false; await updateWakeWordStatus(); }
  });

  body.querySelector("#ww-enroll")!.addEventListener("click", async () => {
    const btn = body.querySelector("#ww-enroll") as HTMLButtonElement;
    btn.disabled = true;
    try {
      toast("Recording 5 samples (2.5s each). Say the phrase once per sample.");
      const msg = await api.wakeWordEnrollRecord(5, "Hey Spark");
      toast(msg);
      S.settings = await api.getSettings();
      await updateWakeWordStatus();
    } catch (err) {
      toast(`enrollment failed: ${err}`, true);
    } finally { await updateWakeWordStatus(); }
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
    } finally { await updateWakeWordStatus(); }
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
    } finally { await updateWakeWordStatus(); }
  });

  async function updateWakeWordStatus() {
    try {
      const status = await api.wakeWordStatus();
      const statusEl = body.querySelector("#ww-status") as HTMLElement;
      const modelEl = body.querySelector("#ww-model") as HTMLElement;
      const enabledEl = body.querySelector("#ww-enabled") as HTMLInputElement;
      const idle = status.state === "Idle";
      wwAny.checked = status.any_voice;
      wwAny.disabled = status.enabled || !idle;
      $("#status-wake").textContent = idle ? "" : `Voice: ${status.state}`;
      statusEl.textContent = idle ? (status.enabled ? "Paused until restart" : "Off") : status.state;
      (body.querySelector("#ww-start") as HTMLButtonElement).disabled = !idle || (!status.any_voice && !status.has_model) || !status.enabled;
      (body.querySelector("#ww-stop") as HTMLButtonElement).disabled = idle;
      (body.querySelector("#ww-enroll") as HTMLButtonElement).disabled = !idle;
      modelEl.textContent = status.has_model 
        ? (status.model_path ? status.model_path.split("/").pop()! : "enrolled") 
        : "not enrolled";
      // Only sync the checkbox from the persisted setting, never from manager state.
      if (S.settings) enabledEl.checked = !!S.settings.wake_word_enabled;
    } catch { $("#ww-status").textContent = "Status unavailable"; }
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

let modelEpoch = 0;
async function loadModelsForActive() {
  const pid = S.settings?.active_provider_id;
  const epoch = ++modelEpoch;
  if (!pid) return;
  let models: ModelInfo[] = [], error = "";
  try { models = await api.listModels(pid); } catch (err) { error = String(err); }
  if (epoch !== modelEpoch || pid !== S.settings?.active_provider_id) return;
  S.models = models;
  const selected = S.settings.active_model;
  const missing = !!selected && !models.some(m => m.id === selected) && pid === "ollama";
  const hint = error ? `Model list unavailable: ${error}` : missing ? `Selected model not installed: ${selected}` : "";
  $("#status-dot").classList.toggle("err", !!hint);
  $("#status-provider").title = hint;
  $("#model-select").title = hint || "Model";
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
        <span class="hint">Esc saves to Inbox and closes</span>
        <button id="cap-close" title="Save draft and close" aria-label="Save draft and close">×</button>
      </div>
      <div id="wake-prompt" role="status" aria-live="polite" hidden></div>
      <textarea class="capture-body" id="capture-text" aria-label="Quick capture text" placeholder="Type a note or use the mic, then click Capture…"></textarea>
      <div class="capture-actions">
        <button class="icon btn-mic" id="cap-mic" title="Dictate" aria-label="Dictate">🎙</button>
        <span class="rec-timer" id="cap-rec-timer"></span>
        <span class="capture-status" id="cap-status" role="status"></span>
        <span class="spacer"></span>
        <button id="cap-save-summarize" title="Save and summarize (Ctrl+Enter)">Save &amp; Summarize</button>
        <button class="primary" id="cap-save" title="Save to Inbox and close (Ctrl+S)">Capture</button>
      </div>
    </div>`;

  const ta = $("#capture-text") as HTMLTextAreaElement;
  ta.focus();
  watchMicButton($("#cap-mic"));
  const prompt = $("#wake-prompt");
  let preview: string | undefined;
  let receiving = false;
  function clearPrompt() {
    prompt.hidden = true;
    preview = undefined;
    receiving = false;
  }
  ta.addEventListener("input", clearPrompt);
  void onWakePrompt(p => {
    if (capSaving || capRecording) return;
    const available = canReceiveVoiceDraft(ta.value, preview, ta.dataset.ideaId);
    const show = (message: string) => {
      prompt.hidden = false;
      prompt.textContent = message;
      prompt.dataset.phase = p.phase;
    };
    if (p.phase === "saved") {
      receiving = false;
      if (!available) { show("Voice note saved to Inbox. Your draft is unchanged."); return; }
      ta.value = p.text;
      ta.dataset.ideaId = p.id;
      ta.dataset.ideaUpdatedAt = p.updated;
      preview = p.text;
      show("Saved to Inbox · Edit below or press Esc to close");
    } else if (p.phase === "listening") {
      receiving = available;
      if (!available) { show("Draft already open. Save it before dictating a new note."); return; }
      ta.value = "";
      delete ta.dataset.ideaId;
      delete ta.dataset.ideaUpdatedAt;
      preview = undefined;
      show("Listening… Say your note now");
    } else if (!receiving || !available) return;
    else if (p.phase === "transcribing") show("Transcribing locally…");
    else {
      receiving = false;
      if (p.phase === "draft") {
        ta.value = p.text;
        show("Draft ready · Review and save");
      } else show(p.phase === "quiet" ? "No note heard. Type or tap the mic to try again." : "Transcription failed. Try the mic again.");
    }
    ta.focus();
  });

  // An empty box is not bound to any note: closing it must not leave the
  // next capture pointed at an older idea.
  async function hideEmptyCapture() {
    clearPrompt();
    delete ta.dataset.ideaId;
    delete ta.dataset.ideaUpdatedAt;
    await api.hideCapture();
  }

  let capSaving = false;
  async function saveCapture(andSummarize: boolean) {
    if (capSaving) return false;
    // The transcript is still coming; saving now would drop it or bind it to
    // an emptied box.
    if (capRecording || ($("#cap-mic") as HTMLButtonElement).disabled) {
      toast("Stop dictation before saving.", true);
      return;
    }
    const text = ta.value;
    if (!text.trim() || (!andSummarize && text === preview)) {
      ta.value = "";
      await hideEmptyCapture();
      return true;
    }
    capSaving = true;
    ta.readOnly = true;
    $(".capture-actions").inert = true;
    try {
      let id = ta.dataset.ideaId;
      const expectedUpdatedAt = ta.dataset.ideaUpdatedAt;
      if (id && expectedUpdatedAt) {
        const existing = await api.getIdea(id);
        if (!existing) {
          id = undefined;
        } else {
          const local = { title: existing.title, body: text, tags: existing.tags, cluster_id: existing.cluster_id, pinned: existing.pinned };
          try {
            await api.updateIdea({ id, ...local, expected_updated_at: expectedUpdatedAt });
          } catch (err) {
            if (!isIdeaConflict(err)) throw err;
            const stored = await api.getIdea(id);
            if (stored && saveConflictAction(local, stored) === "adopt-stored") {
              // The other window already stored this text.
            } else {
              const forked = await api.createIdea({ cluster_id: existing.cluster_id ?? "inbox", title: existing.title, body: text, tags: existing.tags, source: "hotkey" });
              id = forked.id;
            }
          }
        }
      } else if (id) {
        // Bound without a version. Do not overwrite whatever is stored now.
        id = undefined;
      }
      if (!id) {
        const idea = await api.createIdea({ cluster_id: "inbox", body: text, source: "hotkey" });
        id = idea.id;
      }
      clearPrompt();
      // A failed focus/hide/notification must not re-insert a committed note.
      ta.value = "";
      delete ta.dataset.ideaId;
      delete ta.dataset.ideaUpdatedAt;
      try {
        await api.captureSaved(id, andSummarize);
        if (andSummarize) await api.focusMain();
        await api.hideCapture();
      } catch (err) { toast(`Saved to Inbox. Check the main window: ${err}`, true); }
      return true;
    } catch (err) {
      toast(`Save failed: ${String(err)}`, true);
      return false;
    } finally {
      capSaving = false;
      ta.readOnly = false;
      $(".capture-actions").inert = false;
    }
  }

  void onCaptureClose(() => void saveCapture(false));
  void onQuitRequested(async () => {
    if (capSaving || capRecording || ($("#cap-mic") as HTMLButtonElement).disabled) {
      toast("Finish the current capture before quitting.", true); return;
    }
    if (!ta.value.trim() || await saveCapture(false)) await requestMainQuit();
  });
  window.addEventListener("focus", () => ta.focus());
  $("#cap-close").addEventListener("click", () => void saveCapture(false));
  $("#cap-save").addEventListener("click", () => {
    if (!ta.value.trim()) {
      ta.focus();
      toast(receiving ? "Wait for your dictation to finish." : "Type or dictate a note first.");
      return;
    }
    void saveCapture(false);
  });
  $("#cap-save-summarize").addEventListener("click", () => void saveCapture(true));

  // capture-mode dictation (independent of main window state)
  let capRecording = false;
  let capStart = 0;
  let capTimer: ReturnType<typeof setInterval>;
  void onDictationHotkeyStarted(() => {
    if (capRecording) return;
    capRecording = true;
    capStart = Date.now();
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.add("recording"); btn.textContent = "◼";
    capTimer = setInterval(() => {
      const s = Math.floor((Date.now() - capStart) / 1000);
      $("#cap-rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
    }, 500);
    $("#cap-status").textContent = "● Recording — stop with the shortcut or mic";
  });
  void onDictationHotkeyTranscribing(() => {
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = true;
    $("#cap-status").textContent = "Transcribing locally…";
  });
  void onDictationHotkeyStopped((result) => {
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#cap-status").textContent = "";
    if (result.text) {
      const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
      ta.value += sep + result.text;
      toast(`dictated ${result.duration_secs.toFixed(0)}s → ${result.text.length} chars`);
    } else toast("no speech detected");
  });
  void onDictationHotkeyError((message) => {
    capRecording = false; clearInterval(capTimer);
    $("#cap-rec-timer").textContent = "";
    const btn = $("#cap-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    $("#cap-status").textContent = "";
    toast(`dictation shortcut: ${message}`, true);
  });
  $("#cap-mic").addEventListener("click", async () => {
    const btn = $("#cap-mic") as HTMLButtonElement;
    if (capRecording) {
      capRecording = false;
      clearInterval(capTimer);
      $("#cap-rec-timer").textContent = "";
      btn.classList.remove("recording");
      btn.textContent = "🎙";
      btn.disabled = true;
      $("#cap-status").textContent = "Transcribing locally…";
      try {
        const res = await api.stopDictation();
        if (res.text) {
          const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
          ta.value += sep + res.text;
        }
      } catch (err) { toast(`dictation failed: ${err}`, true); }
      btn.disabled = false;
      $("#cap-status").textContent = "";
      ta.focus();
      return;
    }
    btn.disabled = true;
    try {
      await api.startDictation();
      capRecording = true;
      capStart = Date.now();
      btn.classList.add("recording");
      btn.textContent = "◼";
      capTimer = setInterval(() => {
        const s = Math.floor((Date.now() - capStart) / 1000);
        $("#cap-rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
      }, 500);
      $("#cap-status").textContent = "● recording";
    } catch (err) { toast(`cannot record: ${err}`, true); } finally { btn.disabled = false; }
  });

  void onDictationCloseBlocked(() => toast("Dictation/transcription is still active; wait before closing quick capture.", true));

  // Hide only on release: losing the key-up when a Wayland surface is
  // unmapped can make WebKit treat the next Escape as auto-repeat.
  document.addEventListener("keyup", (ev) => {
    if (ev.isComposing || capSaving || ev.key !== "Escape") return;
    ev.preventDefault();
    const action = captureEscapeAction(ta.value, capRecording || ($("#cap-mic") as HTMLButtonElement).disabled);
    if (action === "block-recording") toast("Stop dictation before closing quick capture.", true);
    else if (action === "hide") void hideEmptyCapture();
    else void saveCapture(false);
  });
  document.addEventListener("keydown", (ev) => {
    if (ev.isComposing || capSaving || ev.repeat) return;
    if (ev.key === "Escape") { ev.preventDefault(); return; }
    if (ev.ctrlKey && ev.key === "Enter") { ev.preventDefault(); void saveCapture(true); }
    if (ev.ctrlKey && ev.key.toLowerCase() === "s") { ev.preventDefault(); void saveCapture(false); }
  });

  // Mirror incoming CLI captures into this window when it is shown. The main
  // window owns CLI-triggered summarization; doing it here too would duplicate
  // summaries because Tauri broadcasts the event to every window.
  void onCaptured(async (d) => {
    if (!d.show || capSaving || capRecording) return;
    const idea = await api.getIdea(d.idea_id);
    if (!idea || capSaving || capRecording) return;
    if (!shouldAdoptCaptureIdea({
      source: "event",
      currentText: ta.value,
      boundIdeaId: ta.dataset.ideaId,
      incomingIdeaId: d.idea_id,
      storedBody: idea.body,
    })) return;
    clearPrompt();
    ta.value = idea.body;
    ta.dataset.ideaId = idea.id;
    ta.dataset.ideaUpdatedAt = idea.updated_at;
    ta.focus();
  });
}

// ---------------------------------------------------------------------------
// main init
// ---------------------------------------------------------------------------
async function initMain() {
  buildMainLayout();
  showPane("editor");
  document.querySelectorAll<HTMLElement>(".panes button").forEach(btn => btn.onclick = () => showPane(btn.dataset.pane!));
  await applyTheme();

  S.modes = await api.listModes();
  S.settings = await api.getSettings();
  S.mode = S.settings.summarize_mode_default || "distill";
  S.activeCluster = S.settings.active_cluster_id || null;

  await refreshProviders();
  await refreshClusters();
  await loadIdeas();
  renderModes();

  // Open most recent idea, or create a fresh one.
  if (S.ideas.length > 0) {
    await openIdea(S.ideas[0].id);
  } else {
    await newIdea();
  }

  void onDictationCloseBlocked(() => toast("Finish recording or transcribing before closing Spark.", true));
  void onDictationHotkeyStarted(() => {
    if (S.recording) return;
    voiceBusy = true;
    S.recording = true;
    S.recStart = Date.now();
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.add("recording");
    btn.textContent = "◼";
    S.recTimer = setInterval(() => {
      const s = Math.floor((Date.now() - S.recStart) / 1000);
      $("#rec-timer").textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
    }, 500);
    $("#status-dictation").textContent = "● Recording — stop with the shortcut or mic";
  });
  void onDictationHotkeyTranscribing(() => {
    voiceBusy = true;
    S.recording = false; clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = true;
    $("#status-dictation").textContent = "Transcribing locally…";
  });
  void onDictationHotkeyStopped((result) => {
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    voiceBusy = false;
    $("#status-dictation").textContent = "";
    if (result.text && S.current) {
      const ta = $("#editor-body") as HTMLTextAreaElement;
      const sep = ta.value && !ta.value.endsWith("\n") ? "\n" : "";
      ta.value += sep + result.text;
      scheduleSave();
      toast(`dictated ${result.duration_secs.toFixed(0)}s → ${result.text.length} chars`);
    } else if (!result.text) toast("no speech detected");
  });
  void onDictationHotkeyError((message) => {
    S.recording = false;
    clearInterval(S.recTimer);
    $("#rec-timer").textContent = "";
    const btn = $("#btn-mic") as HTMLButtonElement;
    btn.classList.remove("recording"); btn.textContent = "🎙"; btn.disabled = false;
    voiceBusy = false;
    $("#status-dictation").textContent = "";
    toast(`dictation shortcut: ${message}`, true);
  });
  // The "Hey Spark" listener runs on the computer; its status means nothing on a phone.
  const showVoiceState = IS_PHONE ? async () => {} : async () => {
    try {
      const { state, enabled } = await api.wakeWordStatus();
      $("#status-wake").textContent = state === "Idle" ? (enabled ? "Voice paused" : "") : `Voice: ${state}`;
      const status = document.getElementById("ww-status");
      if (status && state !== "Idle") status.textContent = state;
    } catch { $("#status-wake").textContent = "Voice status unavailable"; }
  };
  void onWakeWordRecordingStarted(() => void showVoiceState());
  void onWakeWordTranscribing(() => void showVoiceState());
  void onWakeWordSettled(() => void showVoiceState());
  void onWakeWordTranscribed(() => toast("Voice note saved to Inbox"));
  void onWakeWordError((message) => {
    void showVoiceState();
    toast(`wake word: ${message}`, true);
  });
  void showVoiceState();

  // streaming events
  let frame = 0;
  await onToken((t) => {
    if (t.run_id !== S.runId || !S.streaming || S.ignoredRuns.has(t.run_id)) return;
    S.streamText += t.delta;
    if (!frame) frame = requestAnimationFrame(() => {
      frame = 0;
      if (S.streaming && S.current?.id === S.runIdea) renderDistill();
    });
  });
  await onDone(async (d) => {
    if (S.ignoredRuns.delete(d.run_id)) return;
    if (S.runId === d.run_id) { endStream(); renderDistill(); }
    if (d.summary.idea_id === S.current?.id) {
      const history = await api.listSummaries(d.summary.idea_id);
      if (d.summary.idea_id === S.current?.id) {
        S.summaries = history;
        S.shownSummaryIdx = 0;
        renderDistill();
      }
    }
    await loadIdeas();
    const incomplete = d.summary.status === "truncated";
    toast(incomplete ? "The provider ended early. This summary may be incomplete." : "Summary saved", incomplete);
  });
  await onError((d) => {
    if (S.runId === d.run_id) { endStream(); renderDistill(); }
    // The initiating invocation reports errors, including pre-stream failures.
  });
  await onCaptured(async d => {
    const generation = S.editGen, selection = openSerial;
    await Promise.all([refreshClusters(), loadIdeas()]);
    if (!d.quick && !d.show && !d.summarize) return;
    const canSelect = generation === S.editGen && selection === openSerial && !S.dirty && !S.streaming && !voiceBusy;
    if (d.quick && d.summarize && canSelect) await openIdea(d.idea_id);
    else if (d.quick && S.current?.id === d.idea_id && canSelect) await openIdea(d.idea_id);
    if (d.summarize) {
      if (d.quick && S.current?.id === d.idea_id && !S.streaming && !summarizeStarting && !S.dirty) {
        void startSummarize();
      } else {
        // CLI/background work must never pick up whichever editor happens to be open.
        void api.summarize({ idea_id: d.idea_id, mode: S.mode, run_id: crypto.randomUUID() })
          .catch(err => toast(`Saved to Inbox, but summary failed: ${err}`, true));
      }
    } else toast("Saved to Inbox");
  });

  $("#editor-title").addEventListener("input", scheduleSave);
  $("#editor-body").addEventListener("input", scheduleSave);
  $("#editor-title").addEventListener("input", invalidateTriageResult);
  $("#editor-body").addEventListener("input", invalidateTriageResult);
  $("#btn-triage").hidden = !S.settings?.triage_enabled;
  $("#btn-triage").addEventListener("click", () => void suggestCurrentKind());
  $("#btn-summarize").addEventListener("click", () => void startSummarize());
  $("#btn-mic").addEventListener("click", () => void toggleDictation());
  $("#btn-new-idea").addEventListener("click", () => void newIdea());
  $("#btn-new-cluster").addEventListener("click", () => {
    showOverlay("cluster-overlay");
    ($("#cluster-name") as HTMLInputElement).value = "";
    ($("#cluster-desc") as HTMLInputElement).value = "";
    ($("#cluster-name") as HTMLInputElement).focus();
  });
  $("#cluster-close").addEventListener("click", () => hideOverlay("cluster-overlay"));
  for (const id of ["cluster-name", "cluster-desc"]) {
    $(`#${id}`).addEventListener("keydown", (ev) => {
      if ((ev as KeyboardEvent).key === "Enter") { ev.preventDefault(); ($("#cluster-save") as HTMLButtonElement).click(); }
    });
  }
  $("#cluster-save").addEventListener("click", async () => {
    const name = ($("#cluster-name") as HTMLInputElement).value.trim();
    if (!name) return;
    const color = ($("#cluster-color") as HTMLInputElement).value;
    const desc = ($("#cluster-desc") as HTMLInputElement).value.trim();
    let c: Cluster;
    try {
      c = await api.createCluster(name, color, desc);
    } catch (err) {
      toast(`could not create cluster: ${err}`, true);
      return;
    }
    hideOverlay("cluster-overlay");
    S.activeCluster = c.id;
    void api.setSetting("active_cluster_id", c.id).catch(() => { /* only remembers the choice */ });
    await refreshClusters();
    await loadIdeas();
  });
  $("#btn-pin").addEventListener("click", async () => {
    if (!S.current) return;
    S.current.pinned = !S.current.pinned;
    renderPin();
    S.dirty = true;
    S.editGen++;
    await flushSave();
    await loadIdeas();
  });
  $("#btn-delete").addEventListener("click", async () => {
    if (!S.current || busyEditor()) return;
    const id = S.current.id;
    if (S.streaming && S.runIdea === id) { toast("Stop summarizing this idea before deleting it.", true); return; }
    if (!confirm("Delete this idea and its summaries?")) return;
    if (!await saved() || S.current?.id !== id) return;
    $(".editor-pane").inert = true;
    try {
      await api.deleteIdea(id);
    } catch (err) {
      toast(`could not delete idea: ${err}`, true);
      return;
    } finally { $(".editor-pane").inert = false; }
    if (S.current?.id !== id) { await refreshClusters(); await loadIdeas(); return; }
    if (S.current?.id === id) {
      S.current = null;
      S.dirty = false;
    }
    await refreshClusters();
    await loadIdeas();
    if (S.ideas.length > 0) await openIdea(S.ideas[0].id);
    else {
      // Keep an autosavable draft after deleting the last idea. Leaving active
      // editors with S.current=null would accept typing without persisting it.
      await newIdea();
    }
  });

  bindModes();
  $("#history-select").addEventListener("change", (ev) => {
    S.shownSummaryIdx = Number((ev.target as HTMLSelectElement).value);
    renderDistill();
  });
  $("#provider-select").addEventListener("change", async (ev) => {
    const pid = (ev.target as HTMLSelectElement).value;
    const select = ev.target as HTMLSelectElement;
    select.disabled = true;
    const model = $("#model-select") as HTMLSelectElement;
    model.disabled = true;
    try {
      await api.setSetting("active_provider_id", pid);
      S.settings = await api.getSettings();
      S.models = [];
      renderProviderPicker();
      renderStatus();
      await loadModelsForActive();
    } catch (err) { renderProviderPicker(); toast(`Could not select provider: ${err}`, true); }
    finally { select.disabled = model.disabled = false; }
  });
  $("#model-select").addEventListener("change", async (ev) => {
    const model = ev.target as HTMLSelectElement;
    const value = model.value;
    model.disabled = true;
    try {
      await api.setSetting("active_model", value);
      if (S.settings) S.settings.active_model = value;
      renderStatus();
      void loadModelsForActive();
    } catch (err) { renderModelPicker(); toast(`Could not select model: ${err}`, true); }
    finally { model.disabled = false; }
  });
  $("#btn-stop-summary").addEventListener("click", () => { if (S.streaming) void startSummarize(); });
  $("#btn-copy-summary").addEventListener("click", async () => {
    const s = S.summaries[S.shownSummaryIdx];
    const text = S.streaming && S.runIdea === S.current?.id ? S.streamText : s?.content;
    if (!text) { toast("nothing to copy", true); return; }
    try {
      await navigator.clipboard.writeText(text);
      toast("summary copied");
    } catch (err) { toast(`could not copy: ${err}`, true); }
  });
  $("#btn-export-md").addEventListener("click", async () => {
    if (!S.current) return;
    if (!await saved()) return;
    try {
      const path = await api.saveMarkdownFile(S.current.id);
      if (path !== "cancelled") toast(`exported → ${path}`);
    } catch (err) { toast(`export failed: ${err}`, true); }
  });
  $("#btn-settings").addEventListener("click", () => void openSettings());
  $("#settings-close").addEventListener("click", closeSettings);
  $("#settings-done").addEventListener("click", closeSettings);
  $("#search-box").addEventListener("click", openSearch);
  // Not on focus: Tab has to be able to move past the header search box.
  $("#search-box").addEventListener("keydown", (ev) => {
    const k = (ev as KeyboardEvent);
    if (k.ctrlKey || k.altKey || k.metaKey) return;
    if (k.key === "Enter" || k.key === " " || k.key === "ArrowDown") {
      ev.preventDefault();
      openSearch();
    } else if (k.key.length === 1) {
      ev.preventDefault();
      openSearch();
      const inp = $("#search-input") as HTMLInputElement;
      inp.value = k.key;
      inp.dispatchEvent(new Event("input"));
    }
  });

  const searchInput = $("#search-input") as HTMLInputElement;
  searchInput.addEventListener("input", () => {
    resetSearch();
    searchDebounce = setTimeout(() => { searchTask = runSearch(searchInput.value); }, 120);
  });
  searchInput.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") closeSearch();
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      ev.preventDefault();
      const hits = document.querySelectorAll(".search-hit");
      if (hits.length === 0) return;
      searchSel = (searchSel + (ev.key === "ArrowDown" ? 1 : -1) + hits.length) % hits.length;
      markSearchSelection();
      hits[searchSel].scrollIntoView({ block: "nearest" });
    }
    if (ev.key === "Enter") {
      ev.preventDefault();
      void (async () => {
        // Enter right after typing would otherwise open a hit for the
        // previous query; search the current text first.
        clearTimeout(searchDebounce);
        const task = searchTask ??= runSearch(searchInput.value);
        await task;
        if (task !== searchTask) return;
        if (searchHits.length > 0) {
          void openIdea(searchHits[searchSel].id);
          closeSearch();
        }
      })();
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
    if (ev.isComposing) return;
    const dialogOpen = !!document.querySelector(".overlay:not(.hidden)");
    trapDialogTab(ev);
    if (ev.key === "Escape") {
      closeSearch(); closeSettings();
      hideOverlay("cluster-overlay");
      return;
    }
    // Editor shortcuts act on the open idea, not on a dialog in front of it.
    if (dialogOpen) return;
    if (ev.ctrlKey && ev.key === "Enter") {
      ev.preventDefault();
      // A held key repeats; the repeat would stop the run it just started.
      if (!ev.repeat) void startSummarize();
      return;
    }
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
        if (!ev.repeat) chooseMode(S.modes[idx][0]);
      }
      return;
    }
    if (ev.ctrlKey && ev.key.toLowerCase() === "n") { ev.preventDefault(); if (!ev.repeat) void newIdea(); }
  });

  // save on window blur / close
  window.addEventListener("blur", () => void flushSave());
  let closing = false;
  const hideOnClose = createHideOnClose({
    blocked: () => closing || busyEditor(),
    saved,
    hide: api.hideMain,
  });
  await onMainClose(() => {
    void hideOnClose().catch(err => toast(`Could not hide Spark: ${err}`, true));
  });
  // Tray Quit reaches main after Quick Capture has handled its own draft.
  await onQuitRequested(async () => {
    if (closing || busyEditor()) return;
    closing = true;
    try {
      if (S.streaming) {
        await api.focusMain();
        if (!confirm("A summary is running. Quit without finishing it?")) return;
      }
      if (!await saved()) { await api.focusMain(); toast("Not closed: save failed. Check your idea and try again.", true); return; }
      await api.quitApp();
    } catch (err) {
      await api.focusMain().catch(() => {});
      toast(`Could not quit: ${err}`, true);
    }
    finally { closing = false; }
  });

  watchMicButton($("#btn-mic"));
  renderStatus();
  const st = await api.dictationStatus();
  if (!st.recorder_available || !st.transcriber_available) {
    ($("#btn-mic") as HTMLButtonElement).disabled = true;
    ($("#btn-mic") as HTMLButtonElement).title = IS_PHONE
      ? "Dictation unavailable: your computer's transcriber isn't set up"
      : "Dictation unavailable (needs pw-record + voxtype)";
  } else if (IS_PHONE) {
    ($("#btn-mic") as HTMLButtonElement).title = "Dictate with this device's microphone";
  }
  // Leaving the app (switching apps on a phone, closing the tab) must not lose
  // the last edits still waiting out the save delay.
  const flushOnLeave = () => { if (S.dirty) { clearTimeout(S.saveTimer); void flushSave(); } };
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") flushOnLeave();
    else void catchUp();
  });
  window.addEventListener("focus", () => void catchUp());
  window.addEventListener("pagehide", flushOnLeave);
}

// ---------------------------------------------------------------------------
// entry
// ---------------------------------------------------------------------------
const isCapture = new URLSearchParams(window.location.search).has("capture");
if (isCapture) {
  void applyTheme().then(buildCaptureLayout);
} else {
  void bridgeReady.then(() => initMain()).catch((err) => {
    document.body.innerHTML = `<pre style="color:#de6145;padding:20px">Spark failed to start:\n${escapeHtml(String(err))}</pre>`;
  });
}