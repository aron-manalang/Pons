import { test } from "node:test";
import assert from "node:assert/strict";
import { peerReadDelay, peerWorkers, peerWindow, peerCatalog, peerRows, peerMessages, projectLabel, replyOnPeer, startPairedChat } from "./pairedChat.ts";

const path = "/Atlas";
const row = { sendCursor: "a".repeat(64), repo: path, thread_id: crypto.randomUUID(), archived: false, held: false, title: "Test" };
const report = { paths: [path], selector: "v1.name." + "1".repeat(64), unavailable: 0 };
const peer = { source: "source", machine: "mini", path, report };

test("paired listing excludes unrelated and legacy chats and rejects duplicate ids", () => {
  assert.deepEqual(peerCatalog([row, {...row, repo:"/other"}, {...row, legacy_route:path}], path), [row]);
  assert.throws(() => peerCatalog([row, row], path));
});

test("remote message preview checks ownership and excludes withdrawn messages and tool data", () => {
  const entries = [{kind:"user",seq:1,text:"removed"}, {kind:"message_unsent",id:1,seq:2},
    {kind:"tool_result",text:"private",seq:3}, {kind:"assistant",text:"answer",seq:4,ts:104}];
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
  assert.deepEqual(attempts[0], {op:"send",cursor:row.sendCursor,thread_id:row.thread_id,repo:path,selector:report.selector,
    message:"Continue",request_id:attempts[0].request_id});
  await assert.rejects(reply({...row, archived:true}));
  await assert.rejects(reply({...row, repo:"/another"}));
  assert.equal(attempts.length,4);
});

test("paired reads advance over raw events and apply later withdrawals without retaining tool input", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  assert.ok(feed.matches("mini", path, row.thread_id));
  assert.ok(!feed.matches("book", path, row.thread_id));
  assert.ok(!feed.matches("mini", "/other", row.thread_id));
  assert.ok(!feed.matches("mini", path, "other"));
  const append = (entries, last_seq) => feed.append({thread:row,log:{entries,status:{last_seq,running:false}}});
  assert.equal(feed.operation().since, undefined);
  const first = append([{seq:41,kind:"user",text:"withdraw me"}, {seq:42,kind:"tool_call",input:"secret"}],43);
  assert.equal(first.running,true);
  assert.equal(feed.operation().since,42);
  assert.equal(JSON.stringify(first).includes("secret"),false);
  const next = append([{seq:43,kind:"message_unsent",id:41},{seq:44,ts:104,kind:"assistant",text:"done"}],44);
  assert.deepEqual(next.messages,[{seq:44,ts:104,kind:"assistant",text:"done"}]);
  assert.deepEqual(append([],44).messages,next.messages);
  assert.equal(feed.operation().since,44);
});

test("paired previews replace in place and never advance the conversation cursor", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const read = (status={}, entries=[], thread=row) => feed.append({thread, log:{entries,
    status:{last_seq:1, running:true, turn:1, prose_preview:{turn:1,text:"First"}, ...status}}});
  const first = read({}, [{seq:1, kind:"user", text:"Question"}]);
  assert.equal(first.preview, "First");
  assert.equal(first.messages.length, 1);
  const next = read({prose_preview:{turn:1,text:"First line"}});
  assert.equal(next.preview, "First line");
  assert.deepEqual(next.messages, first.messages);
  assert.equal(feed.operation().since, 1);
  for (const patch of [{turn:2}, {running:false}, {last_seq:2}, {prose_preview:null},
    {prose_preview:{turn:1,text:" "}}, {prose_preview:{turn:1,text:{}}}]) {
    assert.equal(read(patch).preview, undefined);
  }
  for (const patch of [{archived:true}, {held:true}, {held:null}]) {
    assert.equal(read({}, [], {...row,...patch}).preview, undefined);
  }
  assert.throws(() => read({}, [], {...row,thread_id:"sibling"}));
  const final = read({running:false,last_seq:2}, [{seq:2,kind:"assistant",text:"First line"}]);
  assert.equal(final.preview, undefined);
  assert.deepEqual(final.messages.map(m => m.text), ["Question", "First line"]);
});

test("paired reads recover from gaps and rolled back sequences with a fresh window", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const append = (seq, thread=row) => feed.append({thread,log:{entries:[{seq,kind:"assistant",text:"answer"}],status:{last_seq:seq}}});
  append(1);
  assert.throws(() => append(2,{...row,repo:"/other"}));
  assert.equal(feed.cursor(),1);
  assert.throws(() => append(3));
  assert.equal(feed.cursor(),undefined);
  assert.equal(append(3).messages.length,1);
  assert.throws(() => append(1));
  assert.equal(feed.cursor(),undefined);
  assert.equal(append(1).messages.length,1);
});

test("paired worker returns group across reads and preserve the raw cursor and failure count", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const append = (entries, last_seq, worker_result_pending = false) =>
    feed.append({thread:row, log:{entries,status:{last_seq,running:false,queued:0,worker_result_pending}}});
  const first = {kind:"notice",seq:1,ts:500,worker_group:"one",text:"Worker oak finished.\nChecked."};
  assert.equal(append([first],1,true).messages.length,1);
  assert.equal(feed.waiting(),true);
  const second = {...first,seq:2,ts:80000,text:"Worker pine exited with code 1.\nNeeds review."};
  const merged = append([second],2);
  assert.equal(feed.waiting(),false);
  assert.equal(feed.cursor(),2);
  assert.equal(merged.resultSeq,2);
  assert.equal(merged.messages.length,1);
  assert.equal(merged.messages[0].seq,1);
  assert.equal(merged.messages[0].text,"2 worker results · 1 needs attention.\n\n"+first.text+"\n\n"+second.text);
  const final = append([{...second,seq:3,worker_group:"two"},
    {...second,seq:4,text:"Internal notice"}, {...second,seq:5,worker_group:"two"},
    {...second,seq:6,turn:9}, {...second,seq:7,text:"Worker fake finished.",kind:"tool_result"}],7);
  assert.deepEqual(final.messages.map(m => m.seq),[1,3,5]);
  assert.equal(feed.operation().since,7);
  assert.equal(final.resultSeq,5);
  assert.equal(append([],7).resultSeq,5);
});

test("pending paired results stop fast reads after the budget and recover on a new receipt", () => {
  const feed = peerWindow("mini",path,row.thread_id);
  const tick = worker_result_pending => {
    feed.append({thread:row,log:{entries:[],status:{last_seq:0,running:false,queued:0,worker_result_pending}}});
    return feed.waiting();
  };
  for (let i=0;i<30;i++) assert.equal(tick(true),true);
  assert.equal(tick(true),false);
  assert.equal(tick(false),false);
  assert.equal(tick(true),true);
});

test("paired worker reads require matching checkout and chat and expose only verified status", async () => {
  const project = Buffer.from(await crypto.subtle.digest("SHA-256", Buffer.from(path))).toString("hex");
  const worker = { worker_id:"a".repeat(64), lane:"build", running:true, exit_code:null, input:"private" };
  const view = { project, last_seq:5, thread_id:row.thread_id, worker_status:{partial:true}, workers:[worker] };
  for (const [running, exit_code, status] of [[true,null,"Running"], [false,null,"Outcome unknown"],
    [false,0,"Succeeded"], [false,2,"Failed"]]) {
    assert.deepEqual(await peerWorkers({...view,workers:[{...worker,running,exit_code}]}, path, row.thread_id, 5),
      {partial:true, rows:[{lane:"build",status}]});
  }
  for (const change of [{last_seq:4}, {last_seq:undefined}, {project:"other"}, {thread_id:"other"}, {workers:[{}]}, {worker_status:{}}]) {
    await assert.rejects(peerWorkers({...view,...change}, path, row.thread_id, 5));
  }
});

test("paired replies reject crossed or partial receipts without losing the retry key", async () => {
  const keys = [];
  const reply = fields => replyOnPeer(peer,row,"Next",async () => report,async op => {
    keys.push(op.request_id);
    return {message_id:3, ...fields(op)};
  },()=>true);
  await assert.rejects(reply(op => ({thread_id:"another", request_id:op.request_id})), /receipt/);
  await assert.rejects(reply(op => ({thread_id:op.thread_id, request_id:"earlier"})), /receipt/);
  await assert.rejects(reply(op => ({request_id:op.request_id})), /receipt/);
  await assert.rejects(reply(op => ({thread_id:op.thread_id})), /receipt/);
  assert.equal(await reply(op => ({thread_id:op.thread_id, request_id:op.request_id})),3);
  assert.equal(new Set(keys).size,1);
});

test("paired replies pause on a hold or unknown status without making a request", async () => {
  for (const held of [true, null, undefined, 0]) {
    await assert.rejects(replyOnPeer(peer,{...row,held},"Next",assert.fail,assert.fail,()=>true), /Unexpected conversation/);
  }
});

test("paired reads surface hold changes even without another message", () => {
  const feed = peerWindow("mini",path,row.thread_id);
  const read = held => feed.append({thread:{...row,held},log:{entries:[],status:{last_seq:0}}});
  assert.equal(read(false).held,false);
  assert.equal(read(true).held,true);
  assert.equal(read(null).held,null);
  assert.equal(read(false).held,false);
});

test("peer return hints wake only the selected chat and never move the transcript cursor", () => {
  const feed = peerWindow("mini",path,row.thread_id);
  const hint = (seq, machine="mini", thread_id=row.thread_id, type="worker_return") =>
    feed.wake({machine,event:{type,thread_id,seq}});
  for (const seq of [null, "2", -1, 0, 1.5, Number.MAX_SAFE_INTEGER+1]) assert.equal(hint(seq),false);
  assert.equal(hint(1,"book"),false);
  assert.equal(hint(1,"mini","sibling"),false);
  assert.equal(hint(1,"mini",row.thread_id,"chat"),false);
  assert.equal(feed.behind(),false);
  assert.equal(hint(1),true);
  assert.equal(hint(2),true);
  assert.equal(hint(2),false);
  assert.equal(hint(1),false);
  assert.equal(feed.operation().since,undefined);
  const read = seq => feed.append({thread:row,log:{entries:[{kind:"assistant",seq,text:"ok"}],status:{last_seq:seq}}});
  read(1);
  assert.equal(feed.behind(),true);
  assert.equal(feed.operation().since,1);
  read(2);
  assert.equal(feed.behind(),false);
  read(3);
  assert.equal(hint(3),false);
});

test("bursts and delayed peer hints leave paged reads contiguous and the display bounded", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const hint = seq => feed.wake({machine:"mini", event:{type:"worker_return", thread_id:row.thread_id, seq}});
  for (let end = 64; end <= 1024; end += 64) {
    assert.equal(hint(end), true);
    for (let seq = end; seq > end - 64; --seq) assert.equal(hint(seq), false);
    for (let start = end - 63; start <= end; start += 16) {
      assert.equal(feed.operation().since ?? 0, start - 1);
      const entries = Array.from({length:16}, (_, i) => ({kind:"assistant", seq:start+i, text:"ok"}));
      const page = feed.append({thread:row, log:{entries, status:{last_seq:end}}});
      assert.equal(feed.behind(), start + 15 < end);
      assert.equal(hint(end), false);
      assert.equal(page.messages.length, Math.min(start + 15, 200));
      assert.equal(page.messages.at(-1).seq, start + 15);
    }
  }
  assert.equal(feed.cursor(), 1024);
});

test("paired decision notes stay in their chat without advancing worker status", () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const view = (entries, last_seq) => ({thread:row, log:{entries,status:{last_seq,running:false,queued:0,
    decisions:[{state:"open"}]}}});
  const question = {kind:"notice",seq:2,ts:102,text:"Decision 7 · You asked: Which option?"};
  const first = feed.append(view([{kind:"notice",seq:1,ts:100,text:"Worker oak finished."},question],2));
  assert.equal(first.resultSeq,1);
  assert.equal(first.messages[1].kind,"decision");
  const explanation = {...question,seq:3,text:"Decision 7 · Explanation: Option 2\nStill open."};
  const next = view([explanation,{...question,seq:4,turn:2},{...question,seq:5,worker_group:"other"},
    {...question,seq:6,kind:"tool_result"},{...question,seq:7,text:"Private notice"}],7);
  assert.throws(() => feed.append({...next,thread:{...row,repo:"/other"}}));
  assert.equal(feed.cursor(),2);
  const result = feed.append(next);
  assert.deepEqual(result.messages.map(m => m.seq),[1,2,3]);
  assert.equal(result.messages[2].text,explanation.text);
  assert.equal(result.resultSeq,1);
  assert.equal(result.blocked,true);
  assert.equal(feed.cursor(),7);
});

test("paired cards require a unique thread binding and disappear on a status-only dismissal", () => {
  const feed = peerWindow("mini",path,row.thread_id);
  const read = (decisions, thread = row) => feed.append({thread,log:{entries:[],status:{
    last_seq:0,running:false,queued:0,decisions}}});
  const card = {id:1,created_at:123,state:"open",question:"Keep logs?",context:"Support",
    options:[{label:"Yes",description:"Keep"},{label:"No"}],recommended:"Yes",reason:"Audit",
    thread_decision:{thread_id:row.thread_id,receipt:"a".repeat(64)},closed_by:"secret"};
  assert.equal(feed.needsStatus(row),false);
  assert.equal(feed.needsStatus({...row,blocked:true}),true);
  const [preview] = read([card]).cards;
  assert.equal(preview.options[0].description,"Keep");
  assert.equal(preview.recommended,"Yes");
  assert.equal(preview.reason,"Audit");
  assert.equal("thread_decision" in preview,false);
  assert.equal("closed_by" in preview,false);
  assert.equal(feed.needsStatus(row),true);
  assert.deepEqual(read([]).cards,[]);
  assert.equal(feed.needsStatus(row),false);
  assert.deepEqual(read([card,card]).cards,[]);
  assert.deepEqual(read([{...card,thread_decision:{...card.thread_decision,thread_id:"other"}}]).cards,[]);
  assert.deepEqual(read([{...card,state:"answered"}]).cards,[]);
  for (const held of [true,null,undefined]) assert.deepEqual(read([card],{...row,held}).cards,[]);
  assert.deepEqual(read([card],{...row,archived:true}).cards,[]);
});

test("paired chat hints match host numbering without listing other projects", () => {
  const a = { ...row, created_ms: 1, repo: null, thread_id: crypto.randomUUID() };
  const b = { ...row, created_ms: 2, archived: true, displayTitle: "Forged" };
  const c = { ...row, created_ms: 3, thread_id: crypto.randomUUID() };
  const rows = peerRows([null, c, a, b, { title: 3 }], path);
  assert.deepEqual(rows.map(r => [r.thread_id, r.title, r.displayTitle]), [
    [c.thread_id, "Test", "Test · Chat 3"], [b.thread_id, "Test", "Test · Chat 2"],
  ]);
  assert.equal(peerRows([b], path)[0].displayTitle, "Test");
  assert.throws(() => peerRows([c, c], path));
});

test("only a verified open supplies the paired reply guard", async () => {
  const feed = peerWindow("mini", path, row.thread_id);
  const read = (send_cursor, thread = row) => feed.append({send_cursor, thread, log:{entries:[],status:{last_seq:0}}});
  read(row.sendCursor);
  assert.equal(feed.sendCursor(),row.sendCursor);
  for (const invalid of [null, undefined, "x".repeat(64), 1]) {
    read(invalid);
    assert.equal(feed.sendCursor(),undefined);
    await assert.rejects(replyOnPeer(peer,{...row,sendCursor:invalid},"Hello",assert.fail,assert.fail,()=>true), /Unexpected conversation/);
  }
  read(row.sendCursor,{...row,held:true});
  assert.equal(feed.sendCursor(),undefined);
  const fresh = "b".repeat(64);
  read(fresh);
  assert.equal(feed.sendCursor(),fresh);
  const attempts = [];
  const send = sendCursor => replyOnPeer(peer,{...row,sendCursor},"Retry after hold",async()=>report,async op=>{
    attempts.push(op);
    if (op.cursor !== fresh) throw Error("changed");
    return {message_id:42,thread_id:row.thread_id,request_id:op.request_id};
  },()=>true);
  await assert.rejects(send(row.sendCursor), /changed/);
  assert.equal(await send(fresh),42);
  assert.deepEqual(attempts.map(op=>op.cursor),[row.sendCursor,fresh]);
  assert.equal(attempts[0].request_id,attempts[1].request_id);
});

test("a paired preview gets one early completion check per view", () => {
  let now = 0;
  const delay = peerReadDelay(() => now);
  const read = preview => delay(true, true, preview, false);
  assert.deepEqual([false, false, false, true].map(read), [75, 140, 400, 210]);
  now = 245;
  assert.deepEqual([true, false, true].map(read), [155, 400, 400]);
  const slow = peerReadDelay(() => now);
  assert.equal(slow(true, true, true, false), 210);
  now += 500;
  assert.equal(slow(true, true, true, false), 400);
  assert.equal(delay(false, false, false, false), 5000);
  const reopened = peerReadDelay();
  assert.equal(reopened(true, true, true, true), 0);
  assert.equal(reopened(true, true, true, false), 400);
  assert.equal(peerReadDelay()(true, false, false, false), 400);
  assert.equal(peerReadDelay()(false, false, true, false), 5000);
});
