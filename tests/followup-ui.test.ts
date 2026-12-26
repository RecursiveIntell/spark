import assert from 'node:assert/strict';
import test from 'node:test';
import { registerHooks } from 'node:module';
import { setImmediate as tick } from 'node:timers/promises';

// Exercise the real panel's event handlers without Tauri, a browser, a database,
// or a model call. Only its transport and markdown rendering are replaced.
const mock = {
  calls: [] as { idea_id: string; question: string; run_id: string }[],
  cancels: [] as string[],
  ask: async (_input: { idea_id: string; question: string; run_id: string }) => null as unknown,
};
(globalThis as any).__sparkFollowUpTest = mock;
const transport = `data:text/javascript,${encodeURIComponent(`
const mock = globalThis.__sparkFollowUpTest;
export const api = {
  listFollowUps: async () => [],
  askFollowUp: input => { mock.calls.push(input); return mock.ask(input); },
  cancelFollowUp: async id => { mock.cancels.push(id); },
};
export const onFollowUpEvent = async () => [];
`)}`;
const markdown = `data:text/javascript,${encodeURIComponent(
  'export const escapeHtml = s => s; export const renderMarkdown = s => s;'
)}`;
const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (context.parentURL?.endsWith('/src/followup-ui.ts')) {
      if (specifier === './api') return { url: transport, shortCircuit: true };
      if (specifier === './markdown') return { url: markdown, shortCircuit: true };
      if (specifier === './followup') return nextResolve('./followup.ts', context);
    }
    return nextResolve(specifier, context);
  },
});
const { wireFollowUps } = await import('../src/followup-ui.ts');
hooks.deregister();
delete (globalThis as any).__sparkFollowUpTest;

class ElementStub {
  value = "";
  disabled = false;
  textContent = "";
  innerHTML = "";
  scrollHeight = 0;
  clientHeight = 0;
  scrollTop = 0;
  listeners = new Map<string, (event: any) => void>();
  addEventListener(name: string, callback: (event: any) => void) {
    this.listeners.set(name, callback);
  }
  fire(name: string) { this.listeners.get(name)?.({ preventDefault() {} }); }
  focus() {}
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

async function panel(save: () => Promise<boolean>) {
  const elements = new Map<string, ElementStub>();
  const root = {
    innerHTML: "",
    querySelector(id: string) {
      if (!elements.has(id)) elements.set(id, new ElementStub());
      return elements.get(id)!;
    },
  };
  const idea = { id: 'idea-1', title: 'A note', updated_at: 'rev-1' };
  const ui = await wireFollowUps(root as unknown as HTMLElement, {
    current: () => idea as any, dirty: () => false,
    providerId: () => undefined, model: () => undefined, save, toast() {},
  });
  ui.sync();
  await tick();
  const input = root.querySelector('#followup-input');
  const form = root.querySelector('#followup-form');
  const send = root.querySelector('#followup-send');
  return { input, form, send };
}

test('two submissions while saving dispatch only one follow-up; Stop still cancels the active run', async () => {
  mock.calls.length = mock.cancels.length = 0;
  const saved = deferred<boolean>(), answer = deferred<null>();
  mock.ask = () => answer.promise;
  let saves = 0;
  const { input, form, send } = await panel(() => { saves++; return saved.promise; });
  input.value = 'Why?';
  form.fire('submit');
  form.fire('submit');
  const disabledDuringSave = send.disabled;
  saved.resolve(true);
  await tick();
  try {
    assert.equal(mock.calls.length, 1);
    assert.equal(saves, 1);
    assert.equal(disabledDuringSave, true);
    assert.equal(mock.calls[0].question, 'Why?');
    assert.equal(send.disabled, false);
    form.fire('submit');
    await tick();
    assert.deepEqual(mock.cancels, [mock.calls[0].run_id]);
  } finally {
    answer.resolve(null);
    await tick();
  }
});

test('a failed save preserves the question and allows another Ask', async () => {
  mock.calls.length = mock.cancels.length = 0;
  mock.ask = async () => null;
  let saves = 0;
  const { input, form, send } = await panel(async () => ++saves > 1);
  input.value = 'Still here?';
  form.fire('submit');
  await tick();
  assert.equal(mock.calls.length, 0);
  assert.equal(input.value, 'Still here?');
  assert.equal(send.disabled, false);
  form.fire('submit');
  await tick();
  assert.equal(mock.calls.length, 1);
  assert.equal(mock.calls[0].question, 'Still here?');
});

test('a rejected save releases the start guard and keeps the question', async () => {
  mock.calls.length = mock.cancels.length = 0;
  mock.ask = async () => null;
  let saves = 0;
  const { input, form, send } = await panel(async () => {
    if (++saves === 1) throw new Error('save failed');
    return true;
  });
  input.value = 'Retry me';
  form.fire('submit');
  await tick();
  assert.equal(mock.calls.length, 0);
  assert.equal(input.value, 'Retry me');
  assert.equal(send.disabled, false);
  form.fire('submit');
  await tick();
  assert.equal(mock.calls.length, 1);
  assert.equal(mock.calls[0].question, 'Retry me');
});
