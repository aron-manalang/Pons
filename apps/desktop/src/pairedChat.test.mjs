import { test } from "node:test";
import assert from "node:assert/strict";
import { peerCatalog, peerMessages, projectLabel, replyOnPeer, startPairedChat } from "./pairedChat.ts";

const path = "/Atlas";
const row = { repo: path, thread_id: crypto.randomUUID(), archived: false, title: "Test" };
const report = { paths: [path], selector: "v1.name." + "1".repeat(64), unavailable: 0 };
const peer = { source: "source", machine: "mini", path, report };

test("paired listing excludes unrelated and legacy chats and rejects duplicate ids", () => {
  assert.deepEqual(peerCatalog([row, {...row, repo:"/other"}, {...row, legacy_route:path}], path), [row]);
  assert.throws(() => peerCatalog([row, row], path));
});

test("remote message preview checks ownership and excludes withdrawn messages and tool data", () => {
  const entries = [{kind:"user",seq:1,text:"removed"}, {kind:"message_unsent",id:1,seq:2},
    {kind:"tool_result",text:"private",seq:3}, {kind:"assistant",text:"answer",seq:4}];
  const view = {thread:row,log:{entries}};
  assert.deepEqual(peerMessages(view,path,row.thread_id), [entries[3]]);
  assert.throws(() => peerMessages(view,path,"wrong"));
  assert.throws(() => peerMessages(view,"/other",row.thread_id));
});

test("paired start requires a fresh match, a live view and a valid receipt", async () => {
  for (const text of ["Atlas. Private content", "team/Atlas: do this", "team/Atlas\nPrivate"]) {
    assert.equal(projectLabel(text), undefined);
  }
  let live = true;
  const start = (probe, send) => startPairedChat(peer,"Atlas","Check",probe,send,()=>live);
  await assert.rejects(start(async () => ({...report,paths:[]}), assert.fail), /changed/);
  await assert.rejects(start(async () => report, async () => ({...row,repo:"/other"})), /Unexpected/);
  assert.equal(await start(async () => { live=false; return report; }, assert.fail),undefined);
});

test("uncertain starts reuse a receipt only on the selected computer", async () => {
  const cache = new Map();
  globalThis.sessionStorage = {getItem:k=>cache.get(k),setItem:(k,v)=>cache.set(k,v),removeItem:k=>cache.delete(k)};
  try {
    const calls = [];
    const start = (machine, source = peer.source) => startPairedChat({...peer,machine,source},"Atlas","Check",async () => report,async op=>{
      calls.push(op);
      if (calls.length<4) throw Error("offline");
      return row;
    },()=>true);
    await assert.rejects(start("mini"),/offline/);
    await assert.rejects(start("book"),/offline/);
    await assert.rejects(start("mini","different"),/offline/);
    assert.equal(await start("mini"),row);
    assert.deepEqual(calls[0],calls[3]);
    assert.notEqual(calls[0].request_id,calls[2].request_id);
    assert.notEqual(calls[0].request_id,calls[1].request_id);
    assert.ok(!JSON.stringify([...cache]).includes("Check"));
  } finally { delete globalThis.sessionStorage; }
});

test("a paired reply binds the checked path, host and thread across retries", async () => {
  const attempts = [];
  const other = {...row, thread_id:crypto.randomUUID()};
  const reply = (r, target = peer) => replyOnPeer(target,r," Continue ",async () => report,async op => {
    attempts.push(op);
    if (attempts.length < 4) return {message_id:0};
    return {message_id:17};
  },()=>true);
  await assert.rejects(reply(row), /receipt/);
  await assert.rejects(reply(other), /receipt/);
  await assert.rejects(reply(row,{...peer,machine:"book"}), /receipt/);
  assert.equal(await reply(row,{...peer,source:"another"}),17);
  assert.deepEqual(attempts[0],attempts[3]);
  assert.equal(new Set(attempts.map(op=>op.request_id)).size,3);
  assert.deepEqual(attempts[0], {op:"send",thread_id:row.thread_id,repo:path,selector:report.selector,
    message:"Continue",request_id:attempts[0].request_id});
  await assert.rejects(reply({...row, archived:true}));
  await assert.rejects(reply({...row, repo:"/another"}));
  assert.equal(attempts.length,4);
});
