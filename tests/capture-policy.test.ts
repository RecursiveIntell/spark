import assert from "node:assert/strict";
import test from "node:test";
import { captureEscapeAction, shouldAdoptCaptureIdea, canReceiveVoiceDraft } from "../src/capture-policy.ts";

test("startup does not bind quick capture to an existing inbox idea", () => {
  assert.equal(shouldAdoptCaptureIdea({
    source: "startup",
    currentText: "",
    incomingIdeaId: "old-cli",
    storedBody: "keep me",
  }), false);
  assert.equal(shouldAdoptCaptureIdea({
    source: "startup",
    currentText: "a new thought",
    incomingIdeaId: "old-cli",
    storedBody: "keep me",
  }), false);
});

test("a live capture event fills an empty box and does not clobber typed text", () => {
  assert.equal(shouldAdoptCaptureIdea({
    source: "event",
    currentText: "",
    incomingIdeaId: "new-cli",
    storedBody: "from the socket",
  }), true);
  assert.equal(shouldAdoptCaptureIdea({
    source: "event",
    currentText: "typed first",
    incomingIdeaId: "new-cli",
    storedBody: "from the socket",
  }), false);
});

test("a second event does not rewind edits to the same idea", () => {
  assert.equal(shouldAdoptCaptureIdea({
    source: "event",
    currentText: "from the socket, edited",
    boundIdeaId: "new-cli",
    incomingIdeaId: "new-cli",
    storedBody: "from the socket",
  }), false);
  assert.equal(shouldAdoptCaptureIdea({
    source: "event",
    currentText: "from the socket",
    boundIdeaId: "new-cli",
    incomingIdeaId: "new-cli",
    storedBody: "from the socket",
  }), true);
});

test("Escape saves a non-empty draft and does not save while recording", () => {
  assert.equal(captureEscapeAction("  an idea  ", false), "save");
  assert.equal(captureEscapeAction("   ", false), "hide");
  assert.equal(captureEscapeAction("", false), "hide");
  assert.equal(captureEscapeAction("an idea", true), "block-recording");
});

test("wake events preserve edits and only replace untouched saved previews", () => {
  assert.equal(canReceiveVoiceDraft(""), true);
  assert.equal(canReceiveVoiceDraft("keep this"), false);
  assert.equal(canReceiveVoiceDraft("keep this", "keep this", "saved"), true);
  assert.equal(canReceiveVoiceDraft("edit", "keep this", "saved"), false);
  assert.equal(canReceiveVoiceDraft("", undefined, "other"), false);
  assert.equal(canReceiveVoiceDraft("existing CLI note", undefined, "cli"), false);
});
