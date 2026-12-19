import assert from 'node:assert/strict';
import test from 'node:test';
import { applyEvent, askedAboutCurrent, conversationMarkdown, endWithoutTerminal, startRun, type FollowUpTurn } from '../src/followup.ts';

const turn = (over: Partial<FollowUpTurn> = {}): FollowUpTurn => ({
  id: 't1', idea_id: 'i1', seq: 1, question: 'why?', answer: 'because', status: 'ok',
  source_revision: 'rev1', input_sha256: 'h', provider: 'Ollama', model: 'm', prompt_hash: 'p',
  tokens_in: 1, tokens_out: 1, latency_ms: 1, created_at: '2026-12-18T00:00:00Z', ...over,
});

test('tokens accumulate only for the matching run', () => {
  let r = startRun('r1', 'i1', 'q');
  r = applyEvent(r, 'spark://followup-token', { run_id: 'r1', delta: 'He' });
  r = applyEvent(r, 'spark://followup-token', { run_id: 'other', delta: 'XX' });
  r = applyEvent(r, 'spark://followup-token', { run_id: 'r1', delta: 'llo' });
  assert.equal(r.text, 'Hello');
});

test('done event completes the run with the saved turn', () => {
  const r = applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-done', { run_id: 'r1', turn: turn() });
  assert.equal(r.phase, 'done');
  assert.equal(r.turn?.answer, 'because');
});

test('first terminal event wins; later frames are ignored', () => {
  let r = applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-error', { run_id: 'r1', message: 'boom' });
  r = applyEvent(r, 'spark://followup-done', { run_id: 'r1', turn: turn() });
  r = applyEvent(r, 'spark://followup-token', { run_id: 'r1', delta: 'late' });
  assert.equal(r.phase, 'failed');
  assert.equal(r.error, 'boom');
  assert.equal(r.text, '');
});

test('cancel is reported as cancelled, not failure', () => {
  const r = applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-error', { run_id: 'r1', message: 'cancelled' });
  assert.equal(r.phase, 'cancelled');
  assert.equal(r.error, null);
});

test('foreign terminal events do not end the run', () => {
  const r = applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-done', { run_id: 'r2', turn: turn() });
  assert.equal(r.phase, 'running');
});

test('token-only stream end is a failure, never a completion', () => {
  let r = applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-token', { run_id: 'r1', delta: 'partial' });
  r = endWithoutTerminal(r);
  assert.equal(r.phase, 'failed');
  assert.match(r.error ?? '', /nothing was saved/);
  const done = endWithoutTerminal(applyEvent(startRun('r1', 'i1', 'q'), 'spark://followup-done', { run_id: 'r1', turn: turn() }));
  assert.equal(done.phase, 'done');
});

test('a turn is current only for the saved, unedited revision it was asked about', () => {
  assert.equal(askedAboutCurrent(turn(), 'rev1', false), true);
  assert.equal(askedAboutCurrent(turn(), 'rev2', false), false);
  assert.equal(askedAboutCurrent(turn(), 'rev1', true), false);
  assert.equal(askedAboutCurrent(turn({ source_revision: null }), 'rev1', false), false);
});

test('markdown keeps every question and labels incomplete answers', () => {
  const md = conversationMarkdown('Idea', [turn(), turn({ seq: 2, question: 'and\nthen?', answer: 'half', status: 'truncated' })]);
  assert.match(md, /## Q1\. why\?/);
  assert.match(md, /## Q2\. and then\?/);
  assert.match(md, /Incomplete\./);
  assert.match(md, /not verified/);
});
