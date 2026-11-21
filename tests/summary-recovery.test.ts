import assert from 'node:assert/strict';
import test from 'node:test';
import {
  runWithMissingSummaryRecovery,
  saveRetryTarget,
  singleFlightByKey,
  shouldRecoverMissingSummaryTarget,
} from '../src/summary-recovery.ts';

test('recovers and retries when the requested idea was deleted during summarize', () => {
  assert.equal(
    shouldRecoverMissingSummaryTarget('idea not found — it may have been deleted', 'idea-1', 'idea-1', false),
    true,
  );
});

test('does not recover a different idea selected while the request was in flight', () => {
  assert.equal(
    shouldRecoverMissingSummaryTarget('idea not found', 'idea-1', 'idea-2', false),
    false,
  );
});

test('does not retry after the one recovery attempt', () => {
  assert.equal(
    shouldRecoverMissingSummaryTarget(new Error('idea not found'), 'idea-1', 'idea-1', true),
    false,
  );
});

test('does not classify unrelated failures as a deleted idea', () => {
  assert.equal(
    shouldRecoverMissingSummaryTarget('provider timeout', 'idea-1', 'idea-1', false),
    false,
  );
});

test('coalesces concurrent autosave and summarize recovery for one missing idea', async () => {
  let release!: (value: string) => void;
  const gate = new Promise<string>((resolve) => { release = resolve; });
  let creates = 0;
  const recover = singleFlightByKey(async (ideaId: string) => {
    creates += 1;
    await gate;
    return `recovered:${ideaId}`;
  });

  const fromSave = recover('idea-1');
  const fromSummarize = recover('idea-1');
  assert.strictEqual(fromSave, fromSummarize);
  await Promise.resolve();
  assert.equal(creates, 1);
  release('ready');
  assert.deepEqual(await Promise.all([fromSave, fromSummarize]), [
    'recovered:idea-1',
    'recovered:idea-1',
  ]);
});

test('allows a fresh recovery attempt after the previous one rejects', async () => {
  let creates = 0;
  const recover = singleFlightByKey(async (ideaId: string) => {
    creates += 1;
    if (creates === 1) throw new Error('temporary create failure');
    return `recovered:${ideaId}`;
  });

  await assert.rejects(recover('idea-1'), /temporary create failure/);
  assert.equal(await recover('idea-1'), 'recovered:idea-1');
  assert.equal(creates, 2);
});

test('does not immediately retry an unchanged save that failed', () => {
  assert.equal(saveRetryTarget('idea-1', 'idea-1', false), undefined);
});

test('drains a newer edit once after the previous save attempt finishes', () => {
  assert.equal(saveRetryTarget('idea-1', 'idea-1', true), 'idea-1');
  // A second failed attempt at the same generation is not recursively retried.
  assert.equal(saveRetryTarget('idea-1', 'idea-1', false), undefined);
});

test('drains dirty edits to a recovered idea, but never another selection', () => {
  assert.equal(saveRetryTarget('orphan-1', 'fresh-1', false, 'fresh-1'), 'fresh-1');
  assert.equal(saveRetryTarget('orphan-1', 'other-idea', true, 'fresh-1'), undefined);
});

test('performs exactly one summarize retry against the recovered idea', async () => {
  let selected = 'orphan-1';
  const attempts: string[] = [];
  const result = await runWithMissingSummaryRecovery({
    requestIdeaId: 'orphan-1',
    selectedIdeaId: () => selected,
    alreadyRecovered: false,
    run: async (ideaId) => {
      attempts.push(ideaId);
      if (ideaId === 'orphan-1') throw new Error('idea not found — it may have been deleted');
    },
    recover: async (ideaId) => {
      assert.equal(ideaId, 'orphan-1');
      selected = 'fresh-1';
      return { id: 'fresh-1' };
    },
    getIdeaId: (idea) => idea.id,
  });

  assert.deepEqual(attempts, ['orphan-1', 'fresh-1']);
  assert.deepEqual(result, { kind: 'recovered', idea: { id: 'fresh-1' } });
});

test('does not summarize into a newly selected idea if selection changes during recovery', async () => {
  let selected = 'orphan-1';
  const attempts: string[] = [];
  const result = await runWithMissingSummaryRecovery({
    requestIdeaId: 'orphan-1',
    selectedIdeaId: () => selected,
    alreadyRecovered: false,
    run: async (ideaId) => {
      attempts.push(ideaId);
      throw new Error('idea not found');
    },
    recover: async () => {
      selected = 'other-idea';
      return { id: 'fresh-1' };
    },
    getIdeaId: (idea) => idea.id,
  });

  assert.deepEqual(attempts, ['orphan-1']);
  assert.deepEqual(result, { kind: 'selection-changed', idea: { id: 'fresh-1' } });
});

test('does not perform a second recovery when the recovered summarize attempt fails', async () => {
  let selected = 'orphan-1';
  let recoveries = 0;
  const attempts: string[] = [];
  const result = await runWithMissingSummaryRecovery({
    requestIdeaId: 'orphan-1',
    selectedIdeaId: () => selected,
    alreadyRecovered: false,
    run: async (ideaId) => {
      attempts.push(ideaId);
      throw new Error('idea not found');
    },
    recover: async () => {
      recoveries += 1;
      selected = 'fresh-1';
      return { id: 'fresh-1' };
    },
    getIdeaId: (idea) => idea.id,
  });

  assert.deepEqual(attempts, ['orphan-1', 'fresh-1']);
  assert.equal(recoveries, 1);
  assert.deepEqual(result, { kind: 'failed', error: new Error('idea not found') });
});
