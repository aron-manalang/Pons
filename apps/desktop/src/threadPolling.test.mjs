import assert from 'node:assert/strict';
import { test } from 'node:test';
import { replyKeys, previewTurn, threadPolling, threadTimings } from './threadPolling.ts';

test('a send during a stale initial read skips the idle wait exactly once', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const poll = threadPolling();
  poll.wake();
  poll.wake();
  let reads = 0;
  const next = async () => {
    await poll.wait(false);
    reads++;
  };
  void next();
  await Promise.resolve();
  assert.equal(reads, 1);
  const pending = next();
  t.mock.timers.tick(2499);
  await Promise.resolve();
  assert.equal(reads, 1);
  t.mock.timers.tick(1);
  await pending;
  assert.equal(reads, 2);
});

test('a wake during sleep is immediate and faster reads stop after the initial burst', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const poll = threadPolling();
  const idle = poll.wait(false);
  poll.wake();
  await idle;
  for (const ms of [55, 65, 200, 250, 400, 400]) {
    let ready = false;
    const promise = poll.wait(true).then(() => { ready = true; });
    t.mock.timers.tick(ms - 1);
    await Promise.resolve();
    assert.equal(ready, false);
    t.mock.timers.tick(1);
    await promise;
    assert.equal(ready, true);
  }
});

test('first text is counted before completion, without older history, tools or another chat', () => {
  const marks = [];
  const a = threadTimings((...args) => marks.push(args));
  const b = threadTimings((...args) => marks.push(args));
  const rows = [
    { seq: 1, turn: 2, kind: 'assistant', text: 'before the follow-up' },
    { seq: 2, kind: 'user', text: 'private message' },
    { seq: 3, turn: 2, kind: 'turn_input', messages: [2] },
    { seq: 4, turn: 2, kind: 'tool_call', name: 'private tool' },
    { seq: 5, turn: 2, kind: 'assistant', text: ' ' },
  ];
  a.acknowledged(2, 10);
  a.committed(rows);
  a.committed(rows);
  rows.push({ seq: 6, kind: 'assistant', turn: 2, text: 'first private phrase' });
  b.committed(rows);
  assert.deepEqual(marks, [['acknowledged', 10]]);
  a.committed(rows);
  a.committed(rows);
  assert.deepEqual(marks, [['acknowledged', 10], ['first-text', 10], ['saved-text', 10]]);
  rows.push({ seq: 7, kind: 'turn_end', turn: 2, result: 'first private phrase' });
  a.committed(rows);
  a.committed(rows);
  assert.deepEqual(marks, [['acknowledged', 10], ['first-text', 10], ['saved-text', 10], ['complete', 10]]);
});

test('failed or stopped turns without prose do not report a first answer', () => {
  const marks = [];
  const sample = threadTimings((phase) => marks.push(phase));
  sample.acknowledged(1, 50);
  sample.committed([
    { seq: 2, turn: 1, kind: 'turn_start', messages: [1] },
    { seq: 3, turn: 1, kind: 'turn_end', stopped: true },
  ]);
  assert.deepEqual(marks, ['acknowledged', 'complete']);
});

test('a visible prefix counts once for its own starting message, never a steer', () => {
  const samples = [];
  const tracker = threadTimings((phase, start) => samples.push([phase, start]));
  tracker.acknowledged(8, 10);
  tracker.acknowledged(10, 20);
  const entries = [{ kind: 'turn_start', turn: 3, messages: [8], seq: 9 },
    { kind: 'turn_input', turn: 3, messages: [10], seq: 11 }];
  tracker.committed(entries, 4);
  assert.equal(samples.length, 2);
  tracker.committed(entries, 3);
  tracker.committed(entries, 3);
  assert.deepEqual(samples.slice(2), [['first-text', 10]]);
  tracker.committed([...entries, { kind: 'assistant', turn: 3, seq: 12, text: 'Final' }]);
  assert.deepEqual(samples.slice(2), [['first-text', 10], ['saved-text', 10], ['first-text', 20], ['saved-text', 20]]);
});

test('preview arrival, React commit and persisted prose are distinct and content-free', () => {
  for (const initial of [true, false]) {
    const marks = [];
    const tracker = threadTimings((...args) => marks.push(args));
    const start = [{ kind: 'turn_start', seq: 2, turn: 7, messages: [1] }];
    tracker.acknowledged(1, 100);
    tracker.acknowledged(3, 120);
    if (!initial) tracker.committed(start);
    tracker.received(start, 6);
    tracker.received(initial ? start : [], 7);
    tracker.received([], 7);
    assert.deepEqual(marks.slice(2), [['preview-received', 100]]);
    tracker.committed(start, 7);
    tracker.committed(start, 7);
    const rows = [...start, { kind: 'assistant', seq: 3, turn: 7, text: 'private' }];
    tracker.committed(rows);
    tracker.committed([...rows, { kind: 'turn_end', seq: 4, turn: 7, result: 'private' }]);
    assert.deepEqual(marks.slice(3), [['first-text', 100], ['saved-text', 100], ['complete', 100]]);
  }
});

test('blank, stale and stopped previews never count as rendered text', () => {
  const status = { running: true, turn: 7, prose_preview: { turn: 7, text: 'response' } };
  assert.equal(previewTurn(status), 7);
  assert.equal(previewTurn({ ...status, running: false }), undefined);
  assert.equal(previewTurn({ ...status, turn: 8 }), undefined);
  assert.equal(previewTurn({ ...status, prose_preview: { turn: 7, text: '   ' } }), undefined);
});

test('a preview keeps its slot when saved, including later prose in the same turn', () => {
  const live = replyKeys('a');
  const saved = replyKeys('a');
  assert.equal(live(7), saved(7, 42));
  live(7, 42);
  assert.notEqual(live(7), live(8));
  assert.equal(live(7), saved(7, 48));
  assert.notEqual(saved(7), live(7));
  assert.notEqual(live(8), replyKeys('b')(8));
  assert.equal(live(undefined, 53), 53);
});

test('pending worker reads are bounded and never consume the early send burst', async (t) => {
  const { workerReadWindow } = await import('../../../packages/pons-client/src/workerNotice.ts');
  const read = workerReadWindow();
  const status = { running: false, queued: 0, worker_result_pending: true };
  assert.equal(read({ ...status, running: true }), false);
  assert.equal(read({ ...status, queued: 1 }), false);
  assert.equal(read({ ...status, approvals: [{ status: 'pending' }] }), false);
  for (let i = 0; i < 30; i++) assert.equal(read(status), true);
  assert.equal(read(status), false);
  assert.equal(workerReadWindow()(status), true);
  assert.equal(read({ running: false, queued: 0 }), false);
  assert.equal(read(status), true);
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const poll = threadPolling();
  poll.wake();
  await poll.wait(true);
  for (const [active, waiting, ms] of [[false, true, 400], [true, false, 55], [false, false, 2500]]) {
    let ready = false;
    const done = poll.wait(active, waiting).then(() => { ready = true; });
    t.mock.timers.tick(ms - 1);
    await Promise.resolve();
    assert.equal(ready, false);
    t.mock.timers.tick(1);
    await done;
  }
});

test('failure and cancellation finish the turn without inventing a saved answer', () => {
  for (const outcome of [{ error: 'Broken', result: 'Broken' }, { stopped: true, result: 'Interrupted' }, { exit_code: 1, result: 'Exited' }]) {
    const marks = [];
    const tracker = threadTimings(name => marks.push(name));
    tracker.acknowledged(1, 100);
    tracker.committed([
      { seq: 2, kind: 'turn_start', turn: 4, messages: [1] },
      { seq: 3, kind: 'turn_end', turn: 4, ...outcome },
    ]);
    assert.deepEqual(marks, ['acknowledged', 'complete']);
  }
});

test('terminal diagnostics stay distinct from assistant text on both clients', async () => {
  const { turnOutcome } = await import('../../../packages/pons-client/src/turnActivity.ts');
  const failed = { error: 'Offline', result: 'Offline\n', exit_code: 1, stopped: false };
  assert.deepEqual(turnOutcome(failed), { reply: undefined, detail: 'Offline' });
  assert.equal(turnOutcome({ ...failed, result: 'Try again' }).detail, 'Offline\nTry again');
  assert.equal(turnOutcome({ ...failed, result: 'Saved earlier' }, true).detail, 'Offline');
  const success = { stopped: false, result: 'Done', exit_code: 0 };
  assert.equal(turnOutcome(success).reply, 'Done');
  assert.equal(turnOutcome(success, true).reply, undefined);
  assert.equal(turnOutcome({ ...success, stopped: true }).detail, 'Done');
});

test('expanded decision refresh interrupts idle sleep, expires and stops on collapse', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const poll = threadPolling();
  const idle = poll.wait(false);
  poll.reviewing(true);
  await idle;
  async function expectDelay(ms, active = false) {
    let ready = false;
    const done = poll.wait(active).then(() => { ready = true; });
    t.mock.timers.tick(ms - 1);
    await Promise.resolve();
    assert.equal(ready, false);
    t.mock.timers.tick(1);
    await done;
  }
  for (let i = 0; i < 30; i++) await expectDelay(400);
  await expectDelay(2500);
  poll.reviewing(true);
  await expectDelay(400);
  poll.reviewing(false);
  await expectDelay(2500);
  poll.wake();
  poll.reviewing(true);
  await poll.wait(true);
  await expectDelay(55, true);
});
