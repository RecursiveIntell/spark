import assert from "node:assert/strict";
import test from "node:test";
import { createHideOnClose } from "../src/main-close.ts";

test("repeated close waits for one save before hiding", async () => {
  const events: string[] = [];
  const pending = Promise.withResolvers<boolean>();
  const close = createHideOnClose({
    blocked: () => false,
    saved: () => { events.push("save"); return pending.promise; },
    hide: async () => { events.push("hide"); },
  });
  const first = close();
  await close();
  assert.deepEqual(events, ["save"]);
  pending.resolve(true);
  await first;
  assert.deepEqual(events, ["save", "hide"]);
});

test("an unsaved edit keeps the editor visible and close can be retried", async () => {
  let clean = false, hidden = false;
  const close = createHideOnClose({
    blocked: () => false,
    saved: async () => clean,
    hide: async () => { hidden = true; },
  });
  await assert.rejects(close(), /unsaved/i);
  assert.equal(hidden, false);
  clean = true;
  await close();
  assert.equal(hidden, true);
});

test("a recording or quit in progress blocks hiding, even if it started during save", async () => {
  let blocked = true, saves = 0;
  const close = createHideOnClose({
    blocked: () => blocked,
    saved: async () => { saves++; blocked = true; return true; },
    hide: async () => assert.fail("hid active controls"),
  });
  await close();
  assert.equal(saves, 0);
  blocked = false;
  await close();
  assert.equal(saves, 1);
});
