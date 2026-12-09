import assert from "node:assert/strict";
import test from "node:test";
import { isIdeaConflict, saveConflictAction, type IdeaWrite } from "../src/save-conflict.ts";

const stored: IdeaWrite = {
  title: "",
  body: "from the capture window",
  tags: [],
  cluster_id: "inbox",
  pinned: false,
};

test("a stale editor with different text is saved as a new idea", () => {
  const local: IdeaWrite = { ...stored, body: "typed in the main window" };
  assert.equal(saveConflictAction(local, stored), "save-as-new-idea");
});

test("a stale editor whose text already matches the stored row adopts that version", () => {
  assert.equal(saveConflictAction({ ...stored }, stored), "adopt-stored");
});

test("pin and tag differences are not the same write", () => {
  assert.equal(saveConflictAction({ ...stored, pinned: true }, stored), "save-as-new-idea");
  assert.equal(saveConflictAction({ ...stored, tags: ["a"] }, stored), "save-as-new-idea");
});

test("only the compare-and-swap rejection is a conflict", () => {
  assert.equal(isIdeaConflict("idea changed elsewhere"), true);
  assert.equal(isIdeaConflict(new Error("idea changed elsewhere")), true);
  assert.equal(isIdeaConflict("idea not found — it may have been deleted"), false);
});
