import assert from "node:assert/strict";
import { test } from "node:test";
import { replyGuard, displayTitle, rememberLabel, draftText, threadMemory, sendOnce, sessionKey, handoff, newBrief } from "./threadMemory.ts";

test("a local conversation id never bridges client sessions", () => {
  const a = {}, b = {};
  assert.notEqual(sessionKey(a), sessionKey(b));
  const draft = threadMemory(a, "1");
  Object.assign(draft, { text: "private", offset: 200, seen: 9 });
  assert.equal(threadMemory(a, "1"), draft);
  assert.deepEqual(threadMemory(a, "2"), { text: "" });
  assert.deepEqual(threadMemory(b, "1"), { text: "" });
});

test("retry reuses its receipt, while repeating a delivered message gets a fresh id", async () => {
  const memory = { text: "hello" };
  const ids = [];
  const send = async id => {
    ids.push(id);
    if (ids.length === 1) throw new Error("lost reply");
    return { message_id: 1 };
  };
  await assert.rejects(sendOnce(memory, "hello", send));
  assert.equal(memory.text, "hello");
  await sendOnce(memory, "hello", send);
  assert.equal(memory.text, "");
  await sendOnce(memory, "hello", send);
  assert.equal(ids[0], ids[1]);
  assert.notEqual(ids[1], ids[2]);
});

test("a late send cannot erase an edited draft", async () => {
  const memory = { text: "first" };
  const pending = Promise.withResolvers();
  const sending = sendOnce(memory, "first", () => pending.promise);
  memory.text = "second";
  pending.resolve({ message_id: 1 });
  await sending;
  assert.equal(memory.text, "second");
});

test("only the desktop's explicit new conversation phrases transfer a brief", async () => {
  assert.equal(newBrief("Start a thread to investigate Pons startup time."), "investigate Pons startup time.");
  assert.equal(newBrief("Please open a new chat for deployment planning"), "deployment planning");
  assert.equal(newBrief("Create another conversation to plan\nthe rollout"), "plan\nthe rollout");
  for (const text of ["What is Pons?", "Should I start a thread to debug?", "Continue here.", "Start a chat",
    "What if I open a chat for planning?", "start a chat to  ", "Please explain how to create a new thread to test."]) {
    assert.equal(newBrief(text), undefined);
    assert.equal(await handoff({ text }, text, 0, { create: assert.fail }, () => true, assert.fail), false);
  }
});

test("a lost create reply preserves the draft and retries just the brief with one ID", async () => {
  const text = "Start a new chat to review a proposal";
  const memory = { text, title: "private", seen: 42, offset: 91 };
  const calls = [], opened = [];
  const api = { create: async (...args) => {
    calls.push(args);
    if (calls.length === 1) throw new Error("lost reply");
    return { thread_id: "child" };
  } };
  const start = () => handoff(memory, text, 0, api, () => true, id => opened.push(id));
  await assert.rejects(start(), /lost reply/);
  assert.equal(memory.text, text);
  assert.equal(await start(), true);
  assert.deepEqual(calls[0], [calls[1][0], { message: "review a proposal" }]);
  assert.deepEqual(opened, ["child"]);
  assert.equal(memory.text, "");
  await start();
  assert.notEqual(calls[2][0], calls[1][0]);
});

test("a delayed reply cannot take focus after switching hosts or erase a new draft", async () => {
  let active = true;
  const text = "Open a conversation for QA";
  const memory = { text };
  const result = Promise.withResolvers();
  const pending = handoff(memory, text, 0, { create: () => result.promise }, () => active, assert.fail);
  active = false;
  memory.text = "another draft";
  result.resolve({ thread_id: "old-host-child" });
  assert.equal(await pending, true);
  assert.equal(memory.text, "another draft");
});

test("unsupported transfer keeps attachments and text in the original draft", async () => {
  const text = "Create a new chat to inspect the file";
  const memory = { text };
  await assert.rejects(handoff(memory, text, 1, { create: assert.fail }, () => true, assert.fail), /attachments/);
  await assert.rejects(handoff(memory, text, 0, undefined, () => true, assert.fail), /owner device/);
  assert.deepEqual(memory, { text });
});

test("only an anchored instruction opens a fresh chat", () => {
  assert.equal(newBrief(" New chat:  Check logs\nthen summarize "), "Check logs\nthen summarize");
  assert.equal(newBrief("Please create a new conversation about maps"), "maps");
  assert.equal(newBrief("Open a thread:\nWork on Pons"), "Work on Pons");
  for (const prompt of ["New chat:", "Use New Chat: maps", "> New chat: maps", "New chat?", "Please\nstart a chat to test"]) {
    assert.equal(newBrief(prompt), undefined);
  }
});

test("restored drafts retain prose without references to detached files", () => {
  const files = [{ mime: "image/png", name: "a.png" }, { mime: "text/plain", name: "b.txt" }];
  assert.equal(draftText("a[Image #1]b[File #2: b.txt]c", files), "abc");
  assert.equal(draftText("literal [Image #1]", []), "literal [Image #1]");
});

test("checkout choices are registered matches and a lost reply reuses the exact selection", async () => {
  const text = "New chat: Work on Atlas. Review";
  const memory = { text };
  const calls = [];
  const api = { async create(id, options) {
    calls.push([id, options]);
    if (!options.repo) throw Error("Multiple repositories match. Connect the intended checkout first (/fake).");
    if (calls.length === 2) throw Error("lost reply");
    return { thread_id: "child" };
  } };
  const picker = {
    registry: async () => ["/north", "/north", "/south", "/other"].map(path =>
      ({ name: path === "/other" ? "Maps" : "ATLAS", path })),
    choose: async paths => {
      assert.deepEqual(paths, ["/north", "/south"]);
      return "/south";
    },
  };
  const opened = [];
  const run = () => handoff(memory, text, 0, api, () => true, id => opened.push(id), picker);
  await assert.rejects(run(), /lost reply/);
  assert.equal(memory.text, text);
  picker.registry = assert.fail;
  await run();
  assert.deepEqual(calls[1], [calls[0][0], { message: "Work on Atlas. Review", repo: "/south" }]);
  assert.deepEqual(calls[2], calls[1]);
  assert.deepEqual(opened, ["child"]);
});

test("cancel, forged paths and retired host choices preserve the draft without dispatch", async () => {
  for (const selection of [undefined, "/fake", "/south"]) {
    const text = "New chat: Connect Atlas";
    const memory = { text };
    let active = true;
    let count = 0;
    const result = await handoff(memory, text, 0, { async create() {
      count++;
      throw Error("Multiple repositories match. Connect the intended checkout first (/fake).");
    } }, () => active, assert.fail, {
      registry: async () => ["/north", "/south"].map(path => ({ name: "Atlas", path })),
      choose: async () => {
        if (selection === "/south") active = false;
        return selection;
      },
    });
    assert.equal(result, "cancelled");
    assert.equal(count, 1);
    assert.equal(memory.text, text);
  }
});

test("a repository correction creates only a blank chat and preserves the source receipt", async () => {
  const { openCheckout } = await import("./threadMemory.ts");
  const memory = { text: "draft", sending: { request: "original", text: "draft" } };
  const source = { thread_id: "A", repo: "/one", archived: false };
  const choices = [{ path: "/two" }];
  const calls = [];
  const api = { async create(id, options) {
    calls.push([id, options]);
    if (calls.length === 1) throw Error("lost reply");
    return { ...source, thread_id: "B", repo: "/two" };
  } };
  const open = () => openCheckout(memory, source, "/two", choices, api, () => false, assert.fail);
  await assert.rejects(open(), /lost reply/);
  await open();
  assert.deepEqual(calls[0], calls[1]);
  assert.deepEqual(calls[0][1], { repo: "/two" });
  assert.deepEqual(memory, { text: "draft", sending: { request: "original", text: "draft" } });
});

test("a correction rejects unknown paths and stale or misdirected replies", async () => {
  const { openCheckout } = await import("./threadMemory.ts");
  const source = { thread_id: "A", repo: "/one", archived: false };
  const attempt = (path, create) => openCheckout({}, source, path, [{ path: "/two" }], { create }, () => true, assert.fail);
  await assert.rejects(attempt("/other", assert.fail), /registered/);
  for (const row of [{ thread_id: "B", repo: "/one" }, { thread_id: "A", repo: "/two" },
    { thread_id: "B", repo: "/two", archived: true }]) {
    await assert.rejects(attempt("/two", async () => row), /verify/);
  }
});

test("direct checkout retry keeps one request and one choice after a lost reply", async () => {
  const text = "Work on Atlas. Test it";
  const memory = { text };
  const attempts = [];
  const send = async (id, repo) => {
    attempts.push([id, repo]);
    if (!repo) throw Error("Multiple repositories match. Connect the intended checkout first (/untrusted).");
    if (attempts.length === 2) throw Error("Lost reply");
    return { message_id: 5 };
  };
  let picks = 0;
  const submit = () => sendOnce(memory, text, send, {
    active: () => true,
    registry: async () => [{name:"Atlas",path:"/a"}, {name:"Maps",path:"/c"}, {name:"Atlas",path:"/b"}],
    choose: async paths => { picks++; assert.deepEqual(paths, ["/a", "/b"]); return "/b"; },
  });
  await assert.rejects(submit(), /Lost reply/);
  assert.equal(memory.text, text);
  assert.equal(await submit(), 5);
  assert.equal(picks, 1);
  assert.deepEqual(attempts, [undefined, "/b", "/b"].map(path => [attempts[0][0], path]));
  assert.deepEqual(memory, { text: "" });
});

test("direct sends retain drafts on cancellation, invalid choice or navigation", async () => {
  for (const chosen of [undefined, "/unknown", "/a"]) {
    let active = true, calls = 0;
    const memory = { text: "Work on Atlas" };
    const result = await sendOnce(memory, memory.text, async () => {
      calls++;
      throw Error("Multiple repositories match. Connect the intended checkout first (/a, /b).");
    }, {
      active: () => active,
      registry: async () => ["/a","/b"].map(path => ({name:"Atlas",path})),
      choose: async () => { if (chosen === "/a") active = false; return chosen; },
    });
    assert.equal(result, false);
    assert.equal(calls, 1);
    assert.equal(memory.text, "Work on Atlas");
    assert.equal(memory.sending.checkout, undefined);
  }
});

test("paired GitHub picker rechecks the active session after origin lookup", async () => {
  for (const leave of [false, true]) {
    const text = "Work on team/Atlas. Inspect";
    let active = true;
    const memory = { text };
    const attempts = [];
    await sendOnce(memory, text, async (id, repo) => {
      attempts.push(repo);
      if (!repo) throw Error("Multiple repositories match. Connect the intended checkout first (/wrong).");
      return { message_id: 4 };
    }, {
      active: () => active,
      registry: async () => ["/wrong","/a","/b"].map(path => ({ name:"Atlas", path })),
      originChoices: async message => {
        assert.equal(message, text);
        active = !leave;
        return ["/a","/b"];
      },
      choose: async paths => {
        assert.ok(active);
        assert.deepEqual(paths, ["/a","/b"]);
        return "/b";
      },
    });
    assert.deepEqual(attempts, leave ? [undefined] : [undefined, "/b"]);
    assert.equal(memory.text, leave ? text : "");
  }
});

test("duplicate numbers follow the selected title only within its paired session", () => {
  const host = {};
  const selected = threadMemory(host, "2");
  rememberLabel(selected, "Review", "Chat 3");
  assert.equal(displayTitle(threadMemory(host, "2"), "Review"), "Chat 3 · Review");
  assert.equal(displayTitle(selected, "Renamed"), "Renamed");
  assert.equal(displayTitle(threadMemory(host, "1"), "Review"), "Review");
  assert.equal(displayTitle(threadMemory({}, "2"), "Review"), "Review");
  rememberLabel(selected, "Review");
  assert.equal(displayTitle(selected, "Review"), "Review");
});

test("phone replies require a fresh open and preserve the retry key through a hold cycle", async () => {
  const row = { archived: false, held: false };
  const old = "a".repeat(64), fresh = "b".repeat(64);
  for (const patch of [{held:true},{held:null},{held:undefined},{archived:true},{legacy_route:"old"}]) {
    assert.ok(replyGuard({...row,...patch}, old, false).reason);
  }
  for (const cursor of [null, undefined, 2, "x".repeat(64)]) assert.ok(replyGuard(row, cursor, false).reason);
  assert.ok(replyGuard(row, old, true).reason);
  const memory = { text: "Review" }, attempts = [];
  const send = cursor => sendOnce(memory, memory.text, async request => {
    attempts.push([request, replyGuard(row, cursor, false).cursor]);
    if (cursor === old) throw Error("hold changed");
    return {message_id: 8};
  });
  await assert.rejects(send(old), /hold changed/);
  assert.equal(memory.text, "Review");
  assert.equal(await send(fresh), 8);
  assert.equal(memory.text, "");
  assert.deepEqual(attempts, [[attempts[0][0], old], [attempts[0][0], fresh]]);
});
