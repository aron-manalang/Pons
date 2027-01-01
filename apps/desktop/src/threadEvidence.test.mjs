import assert from 'node:assert/strict';
import { test } from 'node:test';
import { describeEvidence } from '../../../packages/pons-client/src/threadEvidence.ts';

const choice = { id: 7, state: "answered", recommended_option: 1, selected_option: 2 };
const current = { held: true, observed_ms: 42, decisions: [choice] };
const read = (overrides = {}) => describeEvidence("a", { thread_id: "a", current, blockers: [], ...overrides });

test("evidence belongs to the open thread and requires explicit hold state", () => {
  assert.throws(() => read({ thread_id: "b" }));
  assert.throws(() => read({ current: { ...current, held: null } }));
  assert.deepEqual(read(), { held: true, at: 42, release: null, observe: null, targetIssue: null, lines: ["Decision 7 · Selected option 2 · Suggested option 1"] });
});

test("withdrawals and custom answers never inherit an option or disclose text", () => {
  for (const change of [{ state: "dismissed" }, { state: "withdrawn" }, { state: "open" }, { custom_answer: true }]) {
    const decisions = [{ ...choice, ...change, answer: "secret" }];
    assert.doesNotMatch(read({ current: { ...current, decisions } }).lines.join(), /Selected|secret/);
  }
});

test("distinguish local evidence from incomplete work and unknown deployment", () => {
  const landing_receipts = ["recorded_locally", "unverified", "secret"].map(status =>
    ({ outcome: { status, commit_id: "a".repeat(40) } }));
  const result = read({ current: { ...current, decisions: [], landing_receipts },
    blockers: ["unknown_deployment_base", "secret"] });
  assert.deepEqual(result.lines, ["Landed locally · aaaaaaaaaaaa", "Landing unverified", "Landing unverified",
    "Deployed revision unknown", "Unrecognized blocker"]);
});

test("release requires a held checkpoint and a valid review cursor", () => {
  const release_cursor = "b".repeat(64);
  assert.equal(read({ release_cursor }).release, release_cursor);
  assert.equal(read({ release_cursor, current: { ...current, held: false } }).release, null);
  for (const malformed of [null, "abc", 123, [release_cursor]]) {
    assert.equal(read({ release_cursor: malformed }).release, null);
  }
  assert.ok(!read({ release_cursor }).lines.join().includes(release_cursor));
});

test("a changed or unverifiable origin takes priority over stale checkout and release data", () => {
  for (const [reason, message] of [["origin_mismatch", /repository has changed/], ["origin_unverified", /couldn’t verify/]]) {
    const report = read({
      release_cursor: "b".repeat(64), saved_revision: "a".repeat(40),
      current: { ...current, source_revision: "e".repeat(40) },
      blockers: ["owner_hold", "evidence_changed", reason, "unknown_source_revision", "pending_approval"],
    });
    assert.match(report.lines[0], message);
    assert.equal(report.release, null);
    assert.deepEqual(report.lines.slice(1), ["Last saved checkpoint · aaaaaaaaaaaa",
      "Decision 7 · Selected option 2 · Suggested option 1", "Approval pending"]);
  }
  for (const saved_revision of ["0".repeat(40), ["a".repeat(40)], "private"]) {
    assert.equal(read({ saved_revision, blockers: ["origin_mismatch"] }).lines.length, 2);
  }
  for (const blocker of ["evidence_changed", "interrupted_checkpoint"]) {
    assert.equal(read({ blockers: [blocker], release_cursor: "c".repeat(64) }).release, null);
  }
});

test("saving reviewed evidence never reuses a release or a mismatched target", () => {
  const observe_cursor = "d".repeat(64);
  const report = read({ observe_cursor, blockers: ["evidence_changed"] });
  assert.equal(report.observe, observe_cursor);
  assert.equal(report.release, null);
  assert.ok(!report.lines.join().includes(observe_cursor));
  for (const overrides of [{ observe_cursor: "bad" }, { current: { ...current, held: false } },
    { blockers: ["origin_unverified"] }, { blockers: ["origin_mismatch"] }, { release_cursor: "a".repeat(64) }]) {
    const view = read({ observe_cursor, ...overrides });
    assert.equal(view.observe, null);
    assert.equal(view.release, null);
  }
});

test("worker permissions show the combined rule without implying launch consent", () => {
  for (const worker_mode of ["Ask", "Auto"]) {
    const { lines, release, observe } = read({ worker_mode, current: { ...current, held: false } });
    assert.match(lines[0], new RegExp("Worker permissions · " + worker_mode));
    assert.match(lines[1], /approve each delegation.*Provider approval/);
    assert.equal(release, null);
    assert.equal(observe, null);
  }
  for (const worker_mode of ["Full", null, "private"]) {
    assert.equal(read({ worker_mode }).lines[0], "Worker permissions could not be verified.");
  }
  assert.doesNotMatch(read({ worker_mode: "Auto", blockers: ["origin_mismatch"] }).lines.join(), /Auto/);
});

test("changed checkout shows the saved reference alongside the live one", () => {
  const compare = (saved_revision, source_revision) => read({
    saved_revision, current: { ...current, decisions: [], source_revision },
    blockers: ["evidence_changed", "unknown_deployment_base"],
  }).lines;
  const before = "a".repeat(40), after = "b".repeat(64);
  assert.deepEqual(compare(before, after), [
    "Checkout bbbbbbbbbbbb", "Last saved checkpoint · aaaaaaaaaaaa",
    "Evidence changed since the saved checkpoint.", "Deployed revision unknown",
  ]);
  assert.equal(compare(before, before.toUpperCase()).length, 3);
  assert.equal(compare("private", after).length, 3);
  assert.equal(compare(before, null)[0], "Last saved checkpoint · aaaaaaaaaaaa");
  const similar = before.slice(0, 12) + "c".repeat(28);
  assert.deepEqual(compare(before, similar).slice(0, 2), [
    "Checkout aaaaaaaaaaaac", "Last saved checkpoint · aaaaaaaaaaaaa",
  ]);
});
