import assert from "node:assert/strict";
import { test } from "node:test";
import { pollGate } from "./pollGate.ts";

function fixture() {
  const reads = [], published = [];
  const gate = pollGate(async current => {
    const id = reads.length;
    await new Promise(resolve => reads.push(resolve));
    if (current()) published.push(id);
  });
  return { gate, reads, published };
}

test("a slow Inbox read survives any number of periodic ticks", async () => {
  const { gate, reads, published } = fixture();
  const first = gate.reload();
  gate.tick();
  gate.tick();
  reads[0]();
  await first;
  assert.deepEqual(published, [0]);
  assert.equal(reads.length, 1);
  gate.tick();
  assert.equal(reads.length, 2);
  reads[1]();
});

test("events during a read cause one follow-up without starving publication", async () => {
  const { gate, reads, published } = fixture();
  const first = gate.reload();
  gate.event();
  gate.tick();
  gate.event();
  reads[0]();
  await first;
  assert.deepEqual(published, [0]);
  assert.equal(reads.length, 2);
  reads[1]();
});

test("an action refresh replaces stale data and owns subsequent events", async () => {
  const { gate, reads, published } = fixture();
  const stale = gate.reload();
  gate.event();
  const answer = gate.reload();
  gate.event();
  reads[0]();
  await stale;
  gate.tick();
  assert.equal(reads.length, 2);
  reads[1]();
  await answer;
  assert.deepEqual(published, [1]);
  assert.equal(reads.length, 3);
  reads[2]();
});

test("leaving a host drops delayed results and queued events", async () => {
  const { gate, reads, published } = fixture();
  const old = gate.reload();
  gate.event();
  gate.invalidate();
  const fresh = gate.reload();
  reads[1]();
  await fresh;
  reads[0]();
  await old;
  assert.deepEqual(published, [1]);
  assert.equal(reads.length, 2);
});
