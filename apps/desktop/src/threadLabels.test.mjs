import assert from 'node:assert/strict';
import { test } from 'node:test';
import { duplicateLabels } from '../../../packages/pons-client/src/threadLabels.ts';

const first = { thread_id: "z", title: "Café plans", created_ms: 1 };
const second = { thread_id: "a", title: " Cafe\u0301   PLANS ", created_ms: 2, archived: true };
const third = { ...second, thread_id: "b", archived: false };
const other = { ...first, thread_id: "c", title: "Travel" };

test("duplicates keep their order across activity, archives, and tied timestamps", () => {
  const rows = [third, other, second, first];
  const expected = [["z", "Chat 1"], ["a", "Chat 2"], ["b", "Chat 3"]];
  assert.deepEqual([...duplicateLabels(rows)], expected);
  assert.deepEqual([...duplicateLabels([...rows].reverse())], expected);
  assert.deepEqual(rows.map(row => row.thread_id), ["b", "c", "a", "z"]);
});

test("no extra label after a rename or on an independent host", () => {
  assert.equal(duplicateLabels([first, { ...second, title: "Dinner" }]).size, 0);
  assert.equal(duplicateLabels([second]).size, 0);
  assert.equal(duplicateLabels([]).size, 0);
});
