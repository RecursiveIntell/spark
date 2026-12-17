import { api, onNotebookDone, onNotebookError, onNotebookToken, type Cluster, type NotebookResult, type NotebookScope } from "./api";
import { renderMarkdown } from "./markdown";

export async function wireNotebook(trigger: HTMLElement, options: () => {
  clusters: Cluster[]; active: string | null; provider?: string;
}) {
  const dialog = document.createElement("dialog");
  dialog.className = "dialog notebook-dialog";
  dialog.setAttribute("aria-labelledby", "notebook-title");
  dialog.innerHTML = `
    <div class="dialog-header"><strong id="notebook-title">Notebook AI</strong><button id="nb-close" aria-label="Close">×</button></div>
    <div class="dialog-body notebook-body">
      <label>Scope <select id="nb-scope"></select></label>
      <label>Mode <select id="nb-mode"><option value="distill">Distill: themes, connections and next ideas</option><option value="ask">Ask a question</option></select></label>
      <label id="nb-question-label" hidden>Question <textarea id="nb-question" maxlength="2000" rows="3" placeholder="What ideas keep appearing across these notes?"></textarea></label>
      <p id="nb-provider"></p><p id="nb-coverage" role="status"></p>
      <div id="nb-output" class="md"></div>
      <label>Saved answers <select id="nb-history"><option value="">Choose an answer</option></select></label>
    </div>
    <div class="dialog-footer"><button id="nb-stop" disabled>Cancel run</button><button id="nb-run" disabled>Distill notes</button></div>`;
  document.body.append(dialog);
  const q = <T extends HTMLElement>(id: string) => dialog.querySelector<T>(`#${id}`)!;
  const select = q<HTMLSelectElement>("nb-scope"), mode = q<HTMLSelectElement>("nb-mode");
  const question = q<HTMLTextAreaElement>("nb-question"), history = q<HTMLSelectElement>("nb-history");
  const output = q("nb-output"), coverage = q("nb-coverage");
  const run = q<HTMLButtonElement>("nb-run"), stop = q<HTMLButtonElement>("nb-stop");
  let epoch = 0, historyEpoch = 0, current: string | null = null, text = "", ready = false;
  let results: NotebookResult[] = [];
  const scope = (): NotebookScope => ({ cluster_id: select.value || null });
  const message = (e: unknown) => e instanceof Error ? e.message : String(e);
  const sync = () => {
    const ask = mode.value === "ask";
    q("nb-question-label").hidden = !ask;
    run.textContent = ask ? "Ask notebook" : "Distill notes";
    run.disabled = !!current || !ready || (ask && !question.value.trim());
    stop.disabled = !current;
    select.disabled = mode.disabled = question.disabled = history.disabled = !!current;
  };
  async function preview() {
    const seq = ++epoch;
    ready = false;
    sync();
    coverage.textContent = "Checking note coverage…";
    try {
      const p = await api.notebookPreview(scope());
      if (seq !== epoch) return;
      ready = p.idea_count > 0;
      coverage.textContent = !ready ? "There are no notes in this scope." :
        `${p.idea_count} of ${p.total_notes} matching notes will be sent.${p.truncated_input ? " Context limit: this is partial coverage; narrow the scope for a more complete answer." : ""}`;
    } catch (e) { if (seq === epoch) coverage.textContent = message(e); }
    sync();
  }
  async function refreshHistory() {
    const seq = ++historyEpoch;
    try {
      const next = await api.notebookHistory();
      if (seq !== historyEpoch) return;
      results = next;
      history.replaceChildren(new Option("Choose an answer", ""), ...results.map(r => {
        let label = "Distillation";
        try { label = (JSON.parse(r.scope) as NotebookScope).question || label; } catch { /* older record */ }
        return new Option(`${label.slice(0, 100)} · ${r.idea_count} notes`, r.id);
      }));
    } catch { if (seq === historyEpoch) history.replaceChildren(new Option("History unavailable", "")); }
  }
  function show(r: NotebookResult) {
    output.innerHTML = renderMarkdown(r.content);
    coverage.textContent = `${r.idea_count} notes included. Model-generated, not verified.${r.truncated_input ? " Partial scope coverage." : ""}${r.status === "truncated" ? " The model response ended early." : ""}${!r.input_sha256 ? " Legacy result: exact input not recorded." : ""}`;
  }
  await onNotebookToken(e => {
    if (e.run_id !== current) return;
    text += e.delta;
    output.textContent = text;
  });
  await onNotebookDone(e => {
    if (e.run_id !== current) return;
    current = null;
    show(e.realization);
    sync();
    void refreshHistory();
  });
  await onNotebookError(e => {
    if (e.run_id !== current) return;
    current = null;
    output.textContent = e.message === "cancelled" ? "Cancelled." : `Notebook run failed: ${e.message}`;
    sync();
  });
  trigger.addEventListener("click", () => {
    const { clusters, active, provider } = options();
    if (!current) {
      select.replaceChildren(new Option("Whole notebook", ""), ...clusters.map(c => new Option(c.name, c.id)));
      select.value = active ?? "";
      q("nb-provider").textContent = `Selected notes and question are sent to ${provider ?? "the active model provider"}.`;
      void preview();
      void refreshHistory();
    }
    if (!dialog.open) dialog.showModal();
  });
  q("nb-close").addEventListener("click", () => dialog.close());
  dialog.addEventListener("keydown", e => e.stopPropagation());
  select.addEventListener("change", () => void preview());
  mode.addEventListener("change", sync);
  question.addEventListener("input", sync);
  history.addEventListener("change", () => { const item = results.find(r => r.id === history.value); if (item) show(item); });
  run.addEventListener("click", async () => {
    if (run.disabled) return;
    const run_id = crypto.randomUUID();
    const input = scope();
    if (mode.value === "ask") input.question = question.value.trim();
    current = run_id;
    text = "";
    output.textContent = "Reading notes…";
    sync();
    try { await api.runNotebook({ scope: input, run_id }); }
    catch (e) {
      if (current !== run_id) return;
      current = null;
      output.textContent = `Notebook run failed: ${message(e)}`;
      sync();
    }
  });
  stop.addEventListener("click", async () => {
    const id = current;
    if (!id) return;
    stop.disabled = true;
    try { await api.cancelNotebook(id); }
    catch (e) { if (current === id) { coverage.textContent = `Could not cancel: ${message(e)}`; sync(); } }
  });
  (trigger as HTMLButtonElement).disabled = false;
}
