import assert from 'node:assert/strict';
import { test } from 'node:test';
import { callKey, turnActivity, suggestions } from './chatTurns.ts';
import { chatActivity } from "./chatActivity.ts";

const event = { kind: 'event', source: 'agent_finished', text: 'Agent finished in build', seq: 1 };
const user = { kind: 'user', seq: 1, from: 'human:owner', text: 'Status?' };
const start = { kind: 'turn_start', turn: 4, seq: 2, messages: [1] };
const call = { kind: 'tool_call', name: 'Read', turn: 4, seq: 3, id: 'first' };
const result = { kind: 'tool_result', turn: 4, seq: 4, id: 'first', text: 'done' };
const answer = { kind: 'assistant', turn: 4, seq: 8, text: 'Two checks failed. Blocked by permissions.' };
const end = { kind: 'turn_end', turn: 4, seq: 10, exit_code: 0 };
const status = { last_seq: 10, running: false, queued: 0 };

test('interleaved activity keeps one row, stable on stream and replay', () => {
  const stream = [user, start, call, result, { ...event, seq: 5 },
    { kind: 'turn_input', seq: 6, turn: 4, messages: [5] },
    { ...call, name: 'mcp__pons__pons_review', seq: 7, id: 'second' }];
  const replay = [...stream, answer, { ...answer, seq: 9 }, { ...end, result: answer.text }];
  const a = turnActivity(stream);
  const b = turnActivity(replay);
  assert.deepEqual([...a.groups], [...b.groups]);
  assert.deepEqual([...b.groups.keys()], [3]);
  assert.equal(b.groups.get(3).events.length, 1);
  assert.equal(b.groups.get(3).calls.length, 2);
  assert.equal(b.groups.get(3).quiet, undefined);
  assert.ok(b.spoke.has(4));
  assert.deepEqual(replay.filter(e => !b.hidden.has(e.seq) && e.kind === 'assistant'), [answer]);
});

test('quiet events fold the cost and details, never failures, approvals, unknowns or owner turns', () => {
  const quiet = turnActivity([event, start, end]);
  assert.equal(quiet.groups.get(2).quiet, end);
  assert.ok(quiet.hidden.has(10));
  for (const entry of [user, { ...event, text: 'Agent failed in build' },
    { ...event, source: 'agent_finished,checks_failed' }, { ...event, source: 'unknown' }]) {
    assert.equal(turnActivity([entry, start, end]).hidden.size, 0);
  }
  for (const e of [answer, { ...end, stopped: true }, { ...end, result: 'Needs attention' }]) {
    assert.ok(!turnActivity([event, start, e]).hidden.has(e.seq));
  }
  const failed = turnActivity([user, start, call, { ...result, is_error: true },
    { kind: 'approval_request', seq: 5 }, { kind: 'notice', seq: 6 }, end]);
  assert.deepEqual([...failed.hidden], [4]);
  assert.ok(failed.results.get(callKey(call)).is_error);
});

test('reused tool IDs bind to their own turn, missing calls retain visible results', () => {
  const other = { ...result, seq: 11, turn: 5, text: 'unpaired' };
  const view = turnActivity([call, result, other]);
  assert.equal(view.results.get(callKey(call)), result);
  assert.ok(!view.hidden.has(other.seq));
});

test('suggestions are local, bounded, and reconstructed on reconnect only for the latest owner turn', () => {
  const entries = [user, start, answer, end];
  const expected = { seq: 10, items: ['Show the failed check', 'Explain the blocker'] };
  assert.deepEqual(suggestions(entries, status), expected);
  assert.deepEqual(suggestions(structuredClone(entries), status), expected);
  for (const change of [{ running: true }, { queued: 1 }, { last_seq: 11 }, { approvals: [{}] }, { decisions: [{}] }]) {
    assert.equal(suggestions(entries, { ...status, ...change }), null);
  }
  for (const text of ['Checks failed but now pass.', 'Thanks!', 'No tests failed.', '0 checks failed.', '```sh\nchecks failed\n```']) {
    assert.equal(suggestions([user, start, { ...answer, text }, end], status), null);
  }
  assert.equal(suggestions([event, start, answer, end], status), null);
  assert.equal(suggestions([user, start, answer, end, { kind: 'notice', seq: 11 }], status), null);
  const many = { ...end, result: 'Checks failed. Tests failed. Blocked by a dependency. Two options.' };
  assert.equal(suggestions([user, start, many], status).items.length, 3);
});

test('verified task progress stays in the activity panel on stream and replay', () => {
  const updates = ['sub-tasks', 'coder', 'tester', 'reviewer'].map((step, seq) =>
    ({ kind: 'event', source: 'task_progress', seq: seq + 11, text: `Task t7 ${step} running` }));
  const visible = [
    { ...updates[0], seq: 15, source: 'task_status' },
    { ...updates[0], seq: 16, source: 'task_progress,checks_failed' },
    { ...updates[0], seq: 17, text: 'Task t7 failed' },
    { ...updates[0], seq: 18, turn: 5 },
    { ...updates[0], seq: 19, text: 'Task t7 reviewer running\nApproval needed' },
  ];
  const entries = [user, start, answer, end, ...updates, ...visible];
  for (const history of [entries, structuredClone(entries)]) {
    const { hidden, groups } = turnActivity(history);
    assert.deepEqual([...hidden], updates.map(e => e.seq));
    assert.equal(groups.size, 0);
    const panel = chatActivity(history).updates.get("task progress");
    assert.deepEqual(panel.slice(0, updates.length), updates);
  }
});

test('a turn keeps its event visible when no group will render it', () => {
  for (const entries of [[event, start], [event, start, answer, end],
    [event, start, { ...end, stopped: true }], [event, start, { ...end, exit_code: 1 }]]) {
    const view = turnActivity(entries);
    assert.ok(!view.hidden.has(event.seq));
    assert.ok(!view.hidden.has(end.seq));
  }
  const complete = turnActivity([event, start, call, result, end]);
  assert.ok(complete.hidden.has(event.seq));
  assert.equal(complete.groups.get(start.seq).quiet, end);
});

test('partial inputs, pending tools and action cards cannot be labelled quiet', () => {
  const injection = { ...start, kind: 'turn_input' };
  for (const middle of [[injection], [start, call], [start, result],
    [start, { ...injection, messages: [] }], [start, { ...injection, messages: [9] }],
    ...['approval_request', 'connector_sign_in', 'notice', 'secret_request'].map(kind =>
      [start, { kind, seq: 6, turn: 4 }])]) {
    const view = turnActivity([event, ...middle, end]);
    assert.ok(!view.hidden.has(end.seq));
    assert.ok(!view.groups.get(2)?.quiet);
  }
});

test('follow-ups skip the question just answered and ignore stale or mixed inputs', () => {
  const request = { ...user, text: '  Show   the FAILED check? ' };
  const entries = [request, start, answer, end];
  assert.deepEqual(suggestions(entries, status)?.items, ['Explain the blocker']);
  const more = { ...user, seq: 5, text: 'Explain the blocker.' };
  const joined = { kind: 'turn_input', turn: 4, messages: [5], seq: 6 };
  for (const extra of [[more], [{ ...more, from: 'agent:worker' }], []]) {
    assert.equal(suggestions([request, start, ...extra, joined, answer, end], status), null);
  }
  for (const key of ['secret_requests', 'connector_requests']) {
    assert.equal(suggestions(entries, { ...status, [key]: [{ status: 'open' }] }), null);
    assert.deepEqual(suggestions(entries, { ...status, [key]: [{ status: 'declined' }] }), suggestions(entries, status));
  }
});

test('follow-ups ignore quotes, examples and resolved failures', () => {
  for (const result of ['> Checks failed.\n\nThanks.', 'Example: `build failed`.', 'No failed tests.',
    'The build failed earlier but passed on retry.', 'Tests failed previously. Everything is green now.',
    '~~~text\nBlocked by a dependency.\n~~~']) {
    assert.equal(suggestions([user, start, { ...end, result }], status), null, result);
  }
});

test('an event-only turn cannot bury a warning or a substantive project reply', () => {
  const prefix = "From the projects you're watching:\n- api: its main chat answered your message 21: ";
  for (const [source, text] of [
    ['agent_finished', 'Agent finished in build: two warnings'],
    ['agent_finished,landed', '2 things happened:\n- Agent finished in build\n- Landed docs: 3 errors'],
    ['agent_finished', 'Fixer finished in web: verification timed out'],
    ['agent_finished', 'Agent finished in web: multiple failures'],
    ['chat_reply', prefix + 'Unlock signing before release'],
    ['chat_reply', prefix + 'Retry timed out: its main chat answered your message 22: Done'],
    ['chat_reply', prefix + 'Done.\nPush did not succeed.'],
    ['chat_reply', prefix + 'Retry timed out\n- ui: its main chat answered your message 22: All done'],
    ['chat_reply', prefix + '(no answer text; read it with pons_chat_log repo=api)'],
  ]) {
    const alert = { ...event, source, text };
    assert.equal(turnActivity([alert]).hidden.has(1), false, text);
    const replay = turnActivity([alert, start, call, result, end]);
    assert.equal(replay.hidden.has(1), false, text);
    assert.equal(replay.hidden.has(end.seq), false, text);
    assert.equal(replay.groups.get(call.seq).calls.length, 1);
  }
  const routine = { ...event, source: 'chat_reply', text: prefix + 'All done.' };
  assert.equal(turnActivity([routine, start, end]).groups.get(2).quiet, end);
});

test('a successful rerun retires the failure prompt without hiding remaining choices', () => {
  const items = result => suggestions([user, start, { ...end, result }], status)?.items ?? [];
  for (const text of ['Tests failed earlier. The rerun passed.', 'Checks failed. They passed on retry.',
    'The build failed. The build is now passing.', 'Tests failed. All tests passed.']) {
    assert.deepEqual(items(text), [], text);
    assert.deepEqual(items(text + ' There are two options.'), ['Compare the options'], text);
  }
  assert.deepEqual(items('Tests passed. The build failed.'), ['Show the failed check']);
  assert.deepEqual(items('The tests failed. The build passed.'), ['Show the failed check']);
  assert.deepEqual(items('The build failed. The rerun has not passed.'), ['Show the failed check']);
});

test('resolved and negative blocker statements do not prompt for an explanation', () => {
  const items = result => suggestions([user, start, { ...end, result }], status)?.items ?? [];
  for (const text of ['Not blocked by setup.', 'No longer blocked on access.',
    'Waiting for permission. Permission granted.', 'Blocked by signing. The blocker was resolved.']) {
    assert.deepEqual(items(text), [], text);
    assert.deepEqual(items(text + ' Tests failed.'), ['Show the failed check'], text);
  }
  assert.deepEqual(items('Tests failed. All tests passed. Still blocked on access.'), ['Explain the blocker']);
});
