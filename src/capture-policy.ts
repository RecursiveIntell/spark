// Quick-capture binding rules. The box is a draft until Save or Escape
// persists it. It must not attach itself to an older note.

export type CaptureEscapeAction = "block-recording" | "save" | "hide";

export function captureEscapeAction(text: string, recording: boolean): CaptureEscapeAction {
  if (recording) return "block-recording";
  if (text.trim()) return "save";
  return "hide";
}

export type CaptureAdoptSource = "startup" | "event";

/**
 * `startup` is never a reason to bind an existing row: the newest Inbox idea
 * is not this draft. A live capture event may fill an empty box, or refresh
 * a box already bound to that same idea when the user has not edited it.
 */
export function shouldAdoptCaptureIdea(args: {
  source: CaptureAdoptSource;
  currentText: string;
  boundIdeaId?: string;
  incomingIdeaId: string;
  storedBody: string;
}): boolean {
  if (args.source === "startup") return false;
  const current = args.currentText;
  if (current.trim() && args.boundIdeaId !== args.incomingIdeaId) return false;
  if (args.boundIdeaId === args.incomingIdeaId && current !== args.storedBody && current.trim()) {
    return false;
  }
  return true;
}

// Only replace a pristine preview of a saved wake note or an unbound empty box.
export function canReceiveVoiceDraft(text: string, preview?: string, boundId?: string): boolean {
  return boundId ? preview !== undefined && text === preview : text === "";
}
