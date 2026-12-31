import test from 'node:test';
import assert from 'node:assert/strict';
import { transcriptActivity, taskProgress, activity, eventSummary, chatReport, stepSummary } from './chatActivity.ts';

test('project notices separate repeated instructions from the update', () => {
  const result = eventSummary("From the projects you're watching:\n- api: its main chat answered your message 123: Checks passed\n\nThe owner's instructions:\n- notify me", 'watch');
  assert.equal(result.line, "api: Checks passed");
  assert.equal(result.instructions, "- notify me");
  assert.ok(result.details.includes('123'));
});

test('agent launch is distinct from a final report', () => {
  const call = activity('pons_agent_start', { lane: 'auth', task: 'Fix login\nAnd test it' }, { is_error: false, text: '{"pid":12}' });
  assert.equal(call.title, 'Started agent · auth · Fix login');
  assert.ok(call.detail.includes('And test it'));
  assert.equal(activity('Agent', { description: 'Check app' }, { is_error: false, text: 'Tests passed\nMore' }).title, 'Agent report · Tests passed');
});

test('failed steps keep their error and command', () => {
  const call = activity('Bash', { command: 'echo a/b' }, { is_error: true, text: 'Error' });
  assert.equal(call.failed, true);
  assert.equal(call.detail, 'echo a/b\nError');
});

test('reports keep warnings separate and handle legacy combined logs', () => {
  const log = { running: false, exit_code: 0, output: 'legacy', truncated: false };
  assert.equal(chatReport(log).output, 'legacy');
  const split = { ...log, activity: 'events', stderr: 'warning', answer: 'Done' };
  assert.equal(chatReport(split).answer, 'Done');
  assert.equal(chatReport(split).output, 'events');
  assert.equal(chatReport(split).warnings, 'warning');
  assert.equal(chatReport({...split, running:true}).answer, '');
  assert.equal(chatReport({...split, exit_code:2}).state, 'Failed · exit 2');
});

test('agent summary counts paths once and uses only reported test totals', () => {
  const read = activity('Read', {file_path:'src/main.ts'});
  const edit = activity('Edit', {file_path:'src/main.ts'});
  assert.equal(stepSummary([read, read, edit], ['14 passed, 0 failed']), 'Files · 1 read, 1 edited · 14 passed, 0 failed');
  assert.equal(stepSummary([edit], ['Run 7 tests']), 'Files · 1 edited');
});

test('only standalone progress belongs outside the conversation', () => {
  const progress = { kind: 'event', source: 'task_progress', text: 'Task t7 tester running' };
  for (const step of ['sub-tasks', 'coder', 'tester', 'reviewer']) {
    assert.equal(taskProgress({ ...progress, text: `Task t7 ${step} running` }), true);
  }
  for (const e of [
    { ...progress, kind: 'user' },
    { ...progress, turn: 3 },
    { ...progress, source: 'task_status' },
    { ...progress, source: 'task_progress,approval_needed' },
    { ...progress, text: 'Task t7 failed' },
    { ...progress, text: 'Task t7 tester running\nNeeds approval' },
  ]) assert.equal(taskProgress(e), false);
});

const event = { kind: 'event', source: 'agent_finished', text: 'Agent finished in build', seq: 1 };
const start = { kind: 'turn_start', turn: 4, seq: 2, messages: [1] };
const end = { kind: 'turn_end', turn: 4, seq: 10, exit_code: 0 };
const call = { kind: 'tool_call', turn: 4, id: 'same' };
const result = { kind: 'tool_result', turn: 4, id: 'same', is_error: false };

test('quiet replay includes injected routine events and scopes reused tool IDs by turn', () => {
  const extra = { ...event, seq: 3, source: 'landed', text: 'Landed docs' };
  const entries = [event, start, extra, { kind: 'turn_input', turn: 4, messages: [3] },
    call, result, end, { ...call, turn: 5 }, { ...result, turn: 5, is_error: true }];
  const replay = transcriptActivity(structuredClone(entries));
  assert.deepEqual([...replay.folded], [1, 3]);
  assert.deepEqual(replay.quiet.get(4), [event, extra]);
  assert.equal(replay.results.get('4:same').is_error, false);
  assert.equal(replay.results.get('5:same').is_error, true);
});

test('partial histories, owner input, replies and failures stay visible', () => {
  for (const entries of [
    [event, start], [start, end], [event, { ...start, kind: 'turn_input' }, end],
    [event, start, { kind: 'turn_input', turn: 4, messages: [8] }, end],
    [event, start, call, end], [event, start, call, { ...result, is_error: true }, end],
    ...['assistant', 'approval_request', 'notice', 'unknown'].map(kind => [event, start, { kind, turn: 4, text: 'Review' }, end]),
    ...[{ stopped: true }, { exit_code: 1 }, { error: 'error' }, { result: 'hello' }].map(fields => [event, start, { ...end, ...fields }]),
    [{ ...event, text: 'Agent failed in build' }, start, end],
  ]) {
    const replay = transcriptActivity(entries);
    assert.equal(replay.quiet.size, 0);
    assert.equal(replay.folded.size, 0);
  }
});

test('project blockers and mixed warning batches stay visible on replay', () => {
  for (const [source, text] of [
    ['agent_finished', 'Agent finished in app: two warnings'],
    ['agent_finished,landed', '2 things happened:\n- Agent finished in ui\n- Landed api: 3 errors'],
    ['chat_reply', 'The project answered your message: Unlock signing before release'],
    ['chat_reply', 'The project answered your message: Retry timed out'],
  ]) {
    const replay = transcriptActivity([{ ...event, text, source }, start, call, result, end]);
    assert.equal(replay.folded.size, 0, text);
    assert.equal(replay.quiet.size, 0, text);
  }
  const ack = { ...event, source: 'chat_reply', text: 'The project answered your message: All done' };
  assert.deepEqual([...transcriptActivity([ack, start, end]).folded], [1]);
});

test('the phone shows the entire mixed batch before any tap', () => {
  const batch = '2 things happened:\n- Agent finished in build: claude finished\n- Fixer failed in web: tester: codex exited with 2';
  assert.equal(eventSummary(batch, 'agent_finished').title, 'Worker update');
  assert.equal(eventSummary(batch, 'agent_finished').inline, batch);
  const reply = '- api: its main chat answered your message 21: Done.\n- web: its main chat answered your message 22: Unlock signing before release.';
  const marker = "\n\nThe owner's instructions:\n";
  const watched = eventSummary("From the projects you're watching:\n" + reply + marker + 'Watch web', 'chat_reply');
  assert.equal(watched.inline, reply);
  assert.equal(watched.instructions, 'Watch web');
  const project = 'Build output' + marker + 'Checks failed in web';
  assert.equal(eventSummary(project, 'checks_failed').inline, project);
  assert.equal(eventSummary(project, 'checks_failed').instructions, '');
  assert.equal(eventSummary('Agent finished in web: claude finished', 'agent_finished').inline, undefined);
  assert.equal(eventSummary('The project answered your message: All done', 'chat_reply').inline, undefined);
});
