// Two windows can edit one idea. A rejected compare-and-swap must keep both
// copies: the stored row stays, and the editor's text is saved as a new idea
// when it actually differs.

export interface IdeaWrite {
  title: string;
  body: string;
  tags: readonly string[];
  cluster_id: string | null;
  pinned: boolean;
}

export function ideaWritesMatch(left: IdeaWrite, right: IdeaWrite): boolean {
  if (left.title !== right.title || left.body !== right.body || left.pinned !== right.pinned || left.cluster_id !== right.cluster_id) {
    return false;
  }
  if (left.tags.length !== right.tags.length) return false;
  return left.tags.every((tag, index) => tag === right.tags[index]);
}

export type SaveConflictAction = "adopt-stored" | "save-as-new-idea";

export function saveConflictAction(local: IdeaWrite, stored: IdeaWrite): SaveConflictAction {
  return ideaWritesMatch(local, stored) ? "adopt-stored" : "save-as-new-idea";
}

export function isIdeaConflict(error: unknown): boolean {
  return String(error).includes("idea changed elsewhere");
}
