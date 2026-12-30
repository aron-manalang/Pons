import assert from "node:assert/strict";
import { test } from "node:test";
import { groupWorkerReturns, workerNotice } from "../src/workerNotice";

test("worker notices keep output verbatim, including commands and line breaks", () => {
  const body = "Worker first finished.\n!example\n\nWorker next exited with code 9.";
  for (const heading of ["2 workers finished successfully.", "2 worker results · 1 needs attention.",
    "2 worker results · 2 need attention.", "Worker job-1 exited with code 9.", "Worker job finished."]) {
    assert.deepEqual(workerNotice(heading + "\n\n" + body), { heading, body });
  }
  assert.equal(workerNotice("New session\nWorker job finished."), undefined);
});

const notice = (seq: number, text = "Worker build finished.", ts = seq * 1000) =>
  ({ kind: "notice", seq, ts, text });

test("later scans extend one result without interpreting output or mutating the cursor", () => {
  const body = "Worker lint finished.\n!test\n\nWorker check exited with code 9.";
  const first = notice(1, "2 worker results · 1 needs attention.\n\n" + body);
  const second = notice(2, "Worker test finished.\nWorker quoted exited with code 1.");
  const third = notice(3, "Worker deploy stopped without a confirmed exit code.");
  const log = [first, second, third, notice(4)];
  const before = JSON.stringify(log);
  const rows = groupWorkerReturns(log);
  assert.deepEqual(rows, [notice(1, "4 worker results · 2 need attention.\n\n" + body +
    "\n\n" + second.text + "\n\n" + third.text), log[3]]);
  assert.equal(JSON.stringify(log), before);
  assert.deepEqual(groupWorkerReturns(rows), rows);
  assert.equal(groupWorkerReturns([notice(1), notice(2)])[0].text.split("\n")[0], "2 workers finished successfully.");
});

test("separate returns across messages, decisions, turn notices, gaps and long pauses", () => {
  for (const next of [notice(3), notice(2, "Decision 1 · Explanation: stop"), notice(2, undefined, 61001),
    notice(2, undefined, 999), { ...notice(2), turn: 3 }, { ...notice(2), kind: "user" }]) {
    const log = [notice(1), next];
    assert.equal(groupWorkerReturns(log), log);
  }
});

test("delayed siblings group only across matching request boundaries", () => {
  const tagged = (seq: number, group: string, ts?: number) =>
    ({ ...notice(seq, undefined, ts), worker_group: group });
  const first = tagged(1, "a");
  const sibling = tagged(2, "a", 180_000);
  const log = [first, sibling];
  const before = JSON.stringify(log);
  const rows = groupWorkerReturns(log);
  assert.equal(rows.length, 1);
  assert.equal(rows[0].worker_group, "a");
  assert.equal(rows[0].seq, 1);
  assert.equal(rows[0].text, "2 workers finished successfully.\n\n" + first.text + "\n\n" + sibling.text);
  assert.equal(JSON.stringify(log), before);
  for (const separate of [
    [first, tagged(2, "b")], [first, notice(2)], [notice(1), tagged(2, "a")],
    [first, tagged(3, "a")], [first, tagged(2, "a", 999)],
    [first, notice(2, "Decision 1"), tagged(3, "a")],
  ]) assert.equal(groupWorkerReturns(separate), separate);
});
