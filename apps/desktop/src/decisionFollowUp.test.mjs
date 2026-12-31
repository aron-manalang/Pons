import { test } from 'node:test';
import assert from 'node:assert/strict';
import { askDecision, decisionNotice, decisionTarget, draftKey, readQuestion, saveQuestion } from './decisionFollowUp.ts';

const decision = { id: 7, created_at: 100, state: 'open', rev: 5 };
const remote = '@machine:mini:/work';
const home = '/work';
const values = new Map();
globalThis.sessionStorage = {
  getItem: key => values.get(key),
  setItem: (key, value) => values.set(key, value),
  removeItem: key => values.delete(key),
};

test('questions contain no answer fields, retry without duplication and target the owning computer', async () => {
  const calls = [];
  const send = async (repo, id, body) => {
    calls.push({ repo, id, body });
    if (calls.length === 1) throw new Error('unreachable');
    return { decision };
  };
  await assert.rejects(askDecision(remote, decision, 'ELI5', send), /unreachable/);
  await askDecision(home, decision, 'ELI5', send);
  await askDecision(remote, decision, 'ELI5', send);
  await askDecision(remote, decision, 'Can I undo that?', send);
  const [first, local, retry, later] = calls;
  assert.deepEqual(retry, first);
  assert.equal(first.repo, remote);
  assert.equal(first.id, 7);
  assert.deepEqual(first.body, { clarify: 'ELI5', request_id: first.body.request_id, expected_rev: 5 });
  assert.ok(first.body.request_id);
  assert.notEqual(local.body.request_id, first.body.request_id);
  assert.notEqual(later.body.request_id, first.body.request_id);
  assert.equal(later.body.clarify, 'Can I undo that?');
});

test('open decision identity and revision must match the response', async () => {
  for (const patch of [{ state: 'withdrawn' }, { id: 8 }, { rev: 6 }, { created_at: 102 }]) {
    await assert.rejects(askDecision(home, decision, 'Explain', async () => ({ decision: { ...decision, ...patch } })), /changed/);
  }
});

test('draft identity includes device, decision and creation, independent of composer', () => {
  const key = draftKey(remote, decision);
  saveQuestion(key, 'Explain the second choice');
  assert.equal(readQuestion(draftKey(home, decision)), '');
  assert.equal(readQuestion(draftKey(remote, { ...decision, created_at: 101 })), '');
  assert.equal(readQuestion(key), 'Explain the second choice');
  saveQuestion(key, '');
  assert.equal(readQuestion(key), '');
});

test('notice recognition is anchored, multiline and plain text', () => {
  assert.deepEqual(decisionNotice('Decision 7 · Explanation: Why?\n1. <script>'), {
    id: 7, heading: 'Explanation', text: 'Why?\n1. <script>',
  });
  assert.equal(decisionNotice('Decision 7 · You asked: ELI5').id, 7);
  assert.equal(decisionNotice('Other Decision 7 · Explanation: no'), null);
});

test('independent replies stay on the displayed card and never fall through to a project', async () => {
  const { resolveThreadDecision } = await import('./decisionFollowUp.ts');
  const receipt = '1'.repeat(64);
  const card = { ...decision, thread_decision: { thread_id: 'a', receipt } };
  const sent = [];
  const reply = async op => {
    sent.push(op);
    const state = { dismiss: 'dismissed', clarify: 'open' }[op.reply.kind] ?? 'answered';
    return { thread_id: 'a', decision: { ...decision, state, rev: state === 'open' ? 5 : 6 } };
  };
  const choice = { expected_rev: 5, option: '30 days' };
  await assert.rejects(resolveThreadDecision(reply, 'b', card, choice));
  await assert.rejects(resolveThreadDecision(reply, 'a', decision, 'dismiss'));
  await assert.rejects(resolveThreadDecision(reply, 'a', card, { ...choice, expected_rev: 4 }));
  assert.equal(sent.length, 0);
  for (const action of [choice, { expected_rev: 5, clarify: 'Why?', request_id: 'q' },
    { expected_rev: 5, text: '15 days' }, 'dismiss']) {
    await resolveThreadDecision(reply, 'a', card, action);
  }
  assert.deepEqual(sent, [
    { kind: 'option', label: '30 days' }, { kind: 'clarify', question: 'Why?', request_id: 'q' },
    { kind: 'text', text: '15 days' }, { kind: 'dismiss' },
  ].map(reply => ({ op: 'resolve_decision', thread_id: 'a', id: 7, receipt, reply })));
  await assert.rejects(resolveThreadDecision(async op => ({ ...await reply(op), thread_id: 'b' }), 'a', card, choice));
});

test("clarification links only target an open card that existed on the owning thread", () => {
  const card = { ...decision, thread_decision: { thread_id: 'a', receipt: '1'.repeat(64) } };
  assert.equal(decisionTarget([card], 7, 100, 'a'), card);
  assert.equal(decisionTarget([decision], 7, 100), decision);
  assert.equal(decisionTarget([card], 7, 99, 'a'), undefined);
  assert.equal(decisionTarget([card], 7, 101, 'b'), undefined);
  assert.equal(decisionTarget([decision], 7, 101, 'a'), undefined);
  assert.equal(decisionTarget([{...card, state: 'answered'}], 7, 101, 'a'), undefined);
  assert.equal(decisionTarget([{...card, state: 'withdrawn'}], 7, 101, 'a'), undefined);
});

test('Inbox loads only the selected thread status and requires a current card binding', async () => {
  const { inboxDecisions } = await import('./decisionFollowUp.ts');
  const row = { thread_id:'a', repo:null, held:false, archived:false, blocked:true, has_decisions:true, last_seq:12 };
  const card = { ...decision, thread_decision:{thread_id:'a',receipt:'a'.repeat(64)} };
  const read = (patch={}, decisions=[card], last_seq=12) => async (id, since) => {
    assert.deepEqual([id,since],['a',12]);
    return {thread:{...row,...patch},log:{status:{decisions,last_seq}}};
  };
  assert.deepEqual(await inboxDecisions(row,read()),[card]);
  for (const patch of [{archived:true},{held:true},{held:null},{legacy_route:'/old'},{blocked:false},{has_decisions:undefined},{last_seq:undefined}]) {
    assert.deepEqual(await inboxDecisions({...row,...patch},assert.fail),[]);
  }
  for (const patch of [{thread_id:'b'},{repo:'/new'},{held:true},{archived:true},{legacy_route:'/old'}]) {
    await assert.rejects(inboxDecisions(row,read(patch)),/changed/);
  }
  await assert.rejects(inboxDecisions(row,read({},[card],11)),/changed/);
  await assert.rejects(inboxDecisions(row,read({},[card,card])),/Refresh/);
  for (const patch of [{state:'answered'},{thread_decision:{...card.thread_decision,thread_id:'b'}},{thread_decision:null}]) {
    assert.deepEqual(await inboxDecisions(row,read({},[{...card,...patch}])),[]);
  }
});
