// Follow-up questions about one idea: run state that does not depend on the DOM,
// so it can be tested without a browser.
//
// One run at a time per window. A run belongs to the idea it was asked about;
// events for any other run id are ignored, and the first terminal event wins.

export interface FollowUpTurn {
  id: string; idea_id: string; seq: number; question: string; answer: string;
  status: string; source_revision?: string | null; input_sha256?: string | null;
  provider: string; model: string; prompt_hash: string;
  tokens_in: number | null; tokens_out: number | null; latency_ms: number; created_at: string;
}

export type FollowUpPhase = "idle" | "running" | "done" | "failed" | "cancelled";

export interface FollowUpRun {
  runId: string;
  ideaId: string;
  question: string;
  text: string;
  phase: FollowUpPhase;
  error: string | null;
  turn: FollowUpTurn | null;
}

export function startRun(runId: string, ideaId: string, question: string): FollowUpRun {
  return { runId, ideaId, question, text: "", phase: "running", error: null, turn: null };
}

/** Apply one stream event. Returns the same object when the event is not for this run. */
export function applyEvent(run: FollowUpRun, event: string, data: unknown): FollowUpRun {
  const d = (data ?? {}) as { run_id?: string; delta?: string; message?: string; turn?: FollowUpTurn };
  if (d.run_id !== run.runId || run.phase !== "running") return run;
  if (event === "spark://followup-token") return { ...run, text: run.text + (d.delta ?? "") };
  if (event === "spark://followup-done" && d.turn) return { ...run, phase: "done", turn: d.turn };
  if (event === "spark://followup-error") {
    const message = String(d.message ?? "follow-up failed");
    return message === "cancelled"
      ? { ...run, phase: "cancelled" }
      : { ...run, phase: "failed", error: message };
  }
  return run;
}

/** A run whose transport closed without a terminal event did not complete. */
export function endWithoutTerminal(run: FollowUpRun): FollowUpRun {
  return run.phase === "running"
    ? { ...run, phase: "failed", error: "The connection ended before the answer finished; nothing was saved." }
    : run;
}

/** True when a saved turn was asked about the idea revision now shown. */
export function askedAboutCurrent(turn: FollowUpTurn, currentRevision: string | undefined, dirty: boolean): boolean {
  return !dirty && !!currentRevision && turn.source_revision === currentRevision;
}

/** Markdown for the whole conversation, for copy or export. */
export function conversationMarkdown(title: string, turns: FollowUpTurn[]): string {
  const lines = [`# Follow-up questions: ${title || "Untitled idea"}`, ""];
  for (const t of turns) {
    lines.push(`## Q${t.seq}. ${t.question.replace(/\n/g, " ")}`, "");
    lines.push(`> Model-generated (${t.provider}/${t.model}, ${t.created_at}), not verified.${t.status === "truncated" ? " Incomplete." : ""}`, "");
    lines.push(t.answer.trim(), "");
  }
  return lines.join("\n");
}
