import test from "node:test";
import assert from "node:assert/strict";
import { activityRoute, compareCheckouts } from "./checkoutCompare.ts";

const selector = "v1.name." + "1".repeat(64);
const report = { selector, paths: ["/same"], unavailable: 0 };
const active = () => true;

test("one selector and distinct routes for identical paths on two computers", async () => {
  const result = await compareCheckouts("Atlas", async message => {
    assert.equal(message, "Work on Atlas");
    return report;
  }, async (...args) => {
    assert.deepEqual(args, [selector]);
    return { ...report, unavailable: 1 };
  }, active);
  assert.equal(result.there.unavailable, 1);
  assert.equal(await activityRoute(null, result.here, "/same", async () => report, active), "/same");
  assert.equal(await activityRoute("id:2", result.there, "/same", async () => report, active), "@machine:id%3A2:/same");
});

test("incomplete peer reads never become local matches", async () => {
  for (const bad of [null, { ...report, selector: "v1.name." + "2".repeat(64) },
    { ...report, paths: ["@machine:elsewhere:/same"] }, { ...report, unavailable: -1 }]) {
    const result = await compareCheckouts("Atlas", async () => report, async () => bad, active);
    assert.equal(result.there, null);
  }
  let calls = 0;
  await assert.rejects(compareCheckouts("Atlas", async () => ({...report, selector: "private message"}),
    async () => { calls++; }, active));
  assert.equal(calls, 0);
});

test("navigation rechecks the same path and ignores retired comparisons", async () => {
  assert.equal(await compareCheckouts("Atlas", async () => report, assert.fail, () => false), undefined);
  assert.equal(await activityRoute("mini", report, "/unknown", assert.fail, active), undefined);
  await assert.rejects(activityRoute("mini", report, "/same", async () => ({...report, paths:["/new"]}), active));
  let live = true;
  assert.equal(await activityRoute("mini", report, "/same", async () => {
    live = false;
    return report;
  }, () => live), undefined);
});
