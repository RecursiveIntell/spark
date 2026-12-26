// Follow-up questions panel, shown under the summary for the open idea.
// Works the same on desktop and phone: `api` picks the transport.
import { api, onFollowUpEvent, type Idea } from "./api";
import { applyEvent, askedAboutCurrent, conversationMarkdown, startRun, type FollowUpRun, type FollowUpTurn } from "./followup";
import { escapeHtml, renderMarkdown } from "./markdown";

export interface FollowUpContext {
  current: () => Idea | null;
  dirty: () => boolean;
  providerId: () => string | undefined;
  model: () => string | undefined;
  /** Save pending edits; resolves false if the idea could not be saved. */
  save: () => Promise<boolean>;
  toast: (msg: string, err?: boolean) => void;
}

export async function wireFollowUps(root: HTMLElement, ctx: FollowUpContext) {
  root.innerHTML = `
    <div class="followup-head">
      <span class="distill-title" id="followup-title">ask about this idea</span>
      <button class="ghost" id="followup-copy" title="Copy the conversation as Markdown" disabled>Copy</button>
      <button class="ghost" id="followup-clear" title="Delete this idea's follow-up conversation" disabled>Clear</button>
    </div>
    <div class="followup-log" id="followup-log" role="log" aria-labelledby="followup-title" aria-live="polite"></div>
    <form class="followup-form" id="followup-form">
      <textarea id="followup-input" rows="2" maxlength="2000" aria-label="Follow-up question about this idea"
        placeholder="Ask about this idea…" title="Enter to send, Shift+Enter for a new line"></textarea>
      <button class="primary" id="followup-send" type="submit">Ask</button>
    </form>`;
  const q = <T extends HTMLElement>(id: string) => root.querySelector<T>(`#${id}`)!;
  const log = q("followup-log"), input = q<HTMLTextAreaElement>("followup-input");
  const send = q<HTMLButtonElement>("followup-send"), clear = q<HTMLButtonElement>("followup-clear");
  const copy = q<HTMLButtonElement>("followup-copy");

  let ideaId: string | null = null;
  let turns: FollowUpTurn[] = [];
  let run: FollowUpRun | null = null;
  let starting = false;
  let loadSerial = 0;
  let frame = 0;
  let lastKey = "";

  const render = () => {
    const idea = ctx.current();
    const running = run?.phase === "running";
    send.textContent = starting ? "Saving…" : running ? "◼ Stop" : "Ask";
    send.disabled = starting || (!idea && !running);
    input.disabled = starting || !idea;
    clear.disabled = starting || running || !turns.length;
    copy.disabled = !turns.length;
    const parts: string[] = [];
    if (!turns.length && !run) {
      parts.push(`<div class="followup-empty">${idea ? "Ask a question about this idea. The model sees this note and your earlier questions, nothing else." : "Open an idea to ask about it."}</div>`);
    }
    for (const t of turns) {
      const stale = !askedAboutCurrent(t, idea?.updated_at, ctx.dirty());
      const flags = [t.status === "truncated" ? "⚠ incomplete" : "", stale ? "asked about an earlier version" : ""].filter(Boolean).join(" · ");
      parts.push(`<div class="followup-turn">
        <div class="followup-q">${escapeHtml(t.question)}</div>
        <div class="md followup-a">${renderMarkdown(t.answer)}</div>
        <div class="followup-meta">Unverified · ${escapeHtml(t.provider)}/${escapeHtml(t.model)}${flags ? ` · ${escapeHtml(flags)}` : ""}</div>
      </div>`);
    }
    if (run && run.ideaId === idea?.id && run.phase !== "done") {
      const status = run.phase === "running" ? "" : run.phase === "cancelled" ? "Stopped. Nothing was saved." : `Not saved: ${run.error}`;
      parts.push(`<div class="followup-turn pending">
        <div class="followup-q">${escapeHtml(run.question)}</div>
        <div class="md followup-a ${run.phase === "running" ? "md-cursor" : ""}">${renderMarkdown(run.text || (run.phase === "running" ? "…" : ""))}</div>
        ${status ? `<div class="followup-meta error">${escapeHtml(status)}</div>` : ""}
      </div>`);
    }
    const follow = log.scrollHeight - log.clientHeight - log.scrollTop < 40;
    log.innerHTML = parts.join("");
    if (follow) log.scrollTop = log.scrollHeight;
  };

  async function load(id: string | null) {
    const serial = ++loadSerial;
    ideaId = id;
    turns = [];
    if (run && run.phase !== "running") run = null;
    render();
    if (!id) return;
    try {
      const list = await api.listFollowUps(id);
      if (serial === loadSerial) { turns = list; render(); }
    } catch (err) {
      if (serial === loadSerial) ctx.toast(`could not load follow-ups: ${err}`, true);
    }
  }

  // Events only stream text. The terminal outcome comes from askFollowUp's
  // result, which does not depend on event delivery order.
  await onFollowUpEvent((event, data) => {
    if (!run || event !== "spark://followup-token") return;
    const next = applyEvent(run, event, data);
    if (next === run) return;
    run = next;
    if (!frame) frame = requestAnimationFrame(() => { frame = 0; render(); });
  });

  function settle(runId: string, outcome: { turn: FollowUpTurn | null } | { error: string }) {
    if (!run || run.runId !== runId) return;
    const question = run.question;
    if ("turn" in outcome && outcome.turn) {
      const turn = outcome.turn;
      if (turn.idea_id === ideaId && !turns.some((t) => t.id === turn.id)) turns = [...turns, turn];
      run = null;
    } else {
      run = applyEvent(run, "spark://followup-error", { run_id: runId, message: "turn" in outcome ? "cancelled" : outcome.error });
      if (run.ideaId !== ideaId && run.phase === "failed") ctx.toast(`follow-up not saved: ${run.error}`, true);
      if (run.ideaId === ideaId && !input.value) input.value = question; // let the user retry
    }
    render();
  }

  async function ask() {
    if (starting) return;
    if (run?.phase === "running") {
      const id = run.runId;
      void api.cancelFollowUp(id).catch(() => {});
      return;
    }
    const question = input.value.trim();
    if (!question) { input.focus(); return; }
    // Claim the start before waiting for the save; another submit must not
    // dispatch a second provider run or replace the first run's identity.
    starting = true;
    render();
    let idea: Idea | null;
    let runId: string;
    try {
      if (!await ctx.save()) return;
      idea = ctx.current();
      if (!idea) return;
      runId = crypto.randomUUID();
      run = startRun(runId, idea.id, question);
      input.value = "";
    } catch (err) {
      ctx.toast(`could not start follow-up: ${String(err)}`, true);
      return;
    } finally {
      starting = false;
      render();
    }
    try {
      const turn = await api.askFollowUp({ idea_id: idea.id, question, provider_id: ctx.providerId(), model: ctx.model(), run_id: runId });
      settle(runId, { turn });
    } catch (err) {
      settle(runId, { error: err instanceof Error ? err.message : String(err) });
    }
  }

  q("followup-form").addEventListener("submit", (ev) => { ev.preventDefault(); void ask(); });
  input.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && !ev.shiftKey && !ev.ctrlKey && !ev.isComposing) { ev.preventDefault(); void ask(); }
  });
  clear.addEventListener("click", async () => {
    const id = ideaId;
    if (!id || !confirm("Delete this idea's follow-up questions and answers?")) return;
    try { await api.clearFollowUps(id); if (id === ideaId) { turns = []; render(); } }
    catch (err) { ctx.toast(`could not clear follow-ups: ${err}`, true); }
  });
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(conversationMarkdown(ctx.current()?.title ?? "", turns));
      ctx.toast("conversation copied");
    } catch (err) { ctx.toast(`copy failed: ${err}`, true); }
  });

  return {
    /** Call whenever the open idea or its saved revision may have changed. */
    sync() {
      const idea = ctx.current();
      const id = idea?.id ?? null;
      const key = `${idea?.updated_at ?? ""}|${ctx.dirty()}`;
      if (id !== ideaId) { lastKey = key; void load(id); }
      else if (key !== lastKey) { lastKey = key; render(); }
    },
    busy: () => starting || run?.phase === "running",
    focus: () => input.focus(),
  };
}
