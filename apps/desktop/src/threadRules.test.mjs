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

test("handoff asks only on repository ambiguity and retries the exact selected checkout", async () => {
  const { createHandoff } = await import("./threadRules.ts");
  const values = new Map();
  globalThis.sessionStorage = { getItem: k => values.get(k), setItem: (k,v) => values.set(k,v), removeItem: k => values.delete(k) };
  try {
    const message = "Work on Atlas. Check status";
    const id = await requestKey("source", "New chat: " + message);
    let picked = 0;
    const registry = async () => [{name: "Atlas", path: "/a"}, {name: "Atlas", path: "/b"}, {name: "Unrelated", path: "/c"}];
    const attempts = [];
    const create = async op => {
      attempts.push(op);
      if (!op.repo) throw Error("Multiple repositories match. Connect the intended checkout first (/a, /c).");
      if (attempts.length === 2) throw Error("Lost reply");
      return {thread_id:"child"};
    };
    const submit = () => createHandoff("source", id, message, () => true, create, registry, async options => {
      picked++;
      assert.deepEqual(options, ["/a","/b"]);
      return "/b";
    });
    await assert.rejects(submit, /Lost reply/);
    assert.ok(!JSON.stringify([...values]).includes("/b"));
    assert.equal((await submit()).thread_id, "child");
    assert.equal(picked, 1);
    assert.deepEqual(attempts[2], {op:"create",message,request_id:id,repo:"/b"});
    assert.deepEqual(attempts[1],attempts[2]);
    await assert.rejects(createHandoff("source", id, message, () => true, create, async () => [], assert.fail), /no longer available/);
    assert.equal(attempts.length, 3);
    acknowledge("source", id);
  } finally { delete globalThis.sessionStorage; }
});

test("standalone and unique handoffs skip setup, cancellation and navigation never dispatch a second request", async () => {
  const { createHandoff } = await import("./threadRules.ts");
  for (const text of ["Plan dinner","Work on Atlas. Check status"]) {
    const result = await createHandoff("s", "id", text, () => true, async () => ({thread_id:"new"}), assert.fail, assert.fail);
    assert.equal(result.thread_id,"new");
  }
  for (const cancel of [true,false]) {
    let active = true, calls = 0;
    const create = async () => {
      calls++;
      throw Error("Multiple repositories match. Connect the intended checkout first (/a, /b).");
    };
    const result = await createHandoff("s", "id", "Work on Atlas", () => active, create,
      async () => [{name:"Atlas",path:"/a"},{name:"Atlas",path:"/b"}],
      async () => { if (cancel) return; active = false; return "/a"; });
    assert.equal(result, undefined);
    assert.equal(calls, 1);
  }
});

test("direct sends clarify only host ambiguity and preserve the draft on cancellation", async () => {
  const { submitWithCheckout } = await import("./threadRules.ts");
  const registry = async () => [{name:"Atlas",path:"/one"}, {name:"Atlas",path:"/two"}];
  const attempts = [];
  const submit = async path => {
    attempts.push(path);
    if (!path) throw Error("Multiple repositories match. Connect the intended checkout first (/other).");
    return {message_id: 7};
  };
  const send = choose => submitWithCheckout("thread", "request", "  Work on Atlas. Test", () => true, submit, registry, choose);
  assert.equal(await send(async () => undefined), undefined);
  assert.equal(await send(async () => "/other"), undefined);
  assert.deepEqual(await send(async choices => choices[1]), {message_id: 7});
  assert.deepEqual(attempts, [undefined, undefined, undefined, "/two"]);
  await assert.rejects(submitWithCheckout("t","r","Work on Atlas", () => true,
    async () => { throw Error("Already connected"); }, assert.fail, assert.fail), /Already connected/);
});

test("GitHub handoffs offer only registered paths with a verified origin", async () => {
  const { createHandoff } = await import("./threadRules.ts");
  const message = "Work on https://github.com/team/Atlas.git. Test";
  const registry = async () => [
    { name: "Alias", path: "/alias" }, { name: "Atlas", path: "/other-owner" },
    { name: "Atlas", path: "/second" },
  ];
  const create = async op => {
    if (!op.repo) throw Error("Multiple repositories match. Connect the intended checkout first (/other-owner).");
    return { thread_id: "new", repo: op.repo };
  };
  const result = await createHandoff("origin", "req", message, () => true, create, registry, async paths => {
    assert.deepEqual(paths, ["/alias", "/second"]);
    return paths[0];
  }, async text => {
    assert.equal(text, message);
    return ["/alias", "/missing", "/alias", "/second"];
  });
  assert.equal(result.repo, "/alias");
  await assert.rejects(createHandoff("origin", "next", message, () => true, create, registry, assert.fail),
    /Multiple repositories/);
});
