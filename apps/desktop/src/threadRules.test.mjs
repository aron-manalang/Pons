import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readInboxCatalog, waitingThreads, acknowledge, readPositions, newBrief, requestKey } from './threadRules.ts';

test('only explicit creation transfers a brief, never conversation context', () => {
  assert.equal(newBrief('Start a thread to investigate Pons startup time.'), 'investigate Pons startup time.');
  assert.equal(newBrief('Please open a new chat for deployment planning'), 'deployment planning');
  for (const prompt of ['What is Pons?', 'Should I start a thread to debug?', 'Continue here.', 'Start a chat']) {
    assert.equal(newBrief(prompt), undefined);
  }
});

test('retries retain an id until acknowledged without affecting another thread', async () => {
  const values = new Map();
  globalThis.sessionStorage = { getItem: key => values.get(key), setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key) };
  try {
    const key = await requestKey('A', 'Hi');
    assert.equal(await requestKey('A', 'Hi'), key);
    assert.notEqual(await requestKey('B', 'Hi'), key);
    acknowledge('A', key);
    assert.notEqual(await requestKey('A', 'Hi'), key);
  } finally { delete globalThis.sessionStorage; }
});

test("only an anchored instruction opens a fresh chat", () => {
  assert.equal(newBrief(" New chat:  Check logs\nthen summarize "), "Check logs\nthen summarize");
  assert.equal(newBrief("Please create a new conversation about maps"), "maps");
  assert.equal(newBrief("Open a thread:\nWork on Pons"), "Work on Pons");
  for (const prompt of ["New chat:", "Use New Chat: maps", "> New chat: maps", "New chat?", "Please\nstart a chat to test"]) {
    assert.equal(newBrief(prompt), undefined);
  }
});

test("earlier chats baseline once and only displayed entries clear newer activity", () => {
  const reads = readPositions();
  for (const route of ["@general", "/project"]) {
    const earlier = { thread_id: route, legacy_route: route, last_seq: 17 };
    const linked = { thread_id: "new-" + route, repo: route, last_seq: 18 };
    reads.baseline([earlier, linked]);
    assert.equal(reads.unread(earlier), false);
    const next = { ...earlier, last_seq: 19 };
    reads.baseline([next]);
    reads.displayed(route, undefined);
    reads.displayed(route, 18);
    assert.equal(reads.unread(next), true);
    reads.displayed(route, 19);
    reads.displayed(route, 17);
    assert.equal(reads.unread(next), false);
    assert.equal(reads.unread(linked), true);
    reads.displayed("@thread:" + linked.thread_id, 18);
    assert.equal(reads.unread(linked), false);
  }
});

test("Inbox and sidebar use one catalog and preserve independent owners even when archived", async () => {
  const threads = [
    { thread_id: "a", blocked: true, archived: true, repo: "/r" },
    { thread_id: "b", blocked: true, repo: "/r" },
    { thread_id: "history", legacy_route: "/r", blocked: true },
    { thread_id: "idle", blocked: false },
  ];
  const report = await readInboxCatalog(async () => ({ threads, ownership_conflict: true }), assert.fail);
  assert.equal(report.ownership_conflict, true);
  assert.deepEqual(waitingThreads(report.threads).map(t => t.thread_id), ["a", "b"]);
});

test("only an explicit older host response falls back to list", async () => {
  const unsupported = async () => { throw Error("unknown variant 'inbox_catalog'"); };
  assert.deepEqual(await readInboxCatalog(unsupported, async () => []), { threads: [], ownership_conflict: false });
  await assert.rejects(readInboxCatalog(async () => { throw Error("offline"); }, assert.fail), /offline/);
  await assert.rejects(readInboxCatalog(async () => ({ threads: [] }), assert.fail), /Incomplete/);
});
