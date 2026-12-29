import { test } from "node:test";
import assert from "node:assert/strict";
import { acknowledgeOffer, launchOffer } from "./tour/launchOffer.ts";

test("fresh installs and updates offer guidance before probing tools", async () => {
  assert.deepEqual(await launchOffer("0.2.24", null, assert.fail), { kind: "first-run" });
  const seen = { firstRunDone: true, lastSeenVersion: "0.2.22", cliOfferedVersion: "0.2.21" };
  const updates = await launchOffer("0.2.24", seen, assert.fail);
  assert.equal(updates.kind, "whats-new");
  assert.equal(updates.entries[0].version, "0.2.24");
  assert.equal(seen.lastSeenVersion, "0.2.22");
  const next = acknowledgeOffer("0.2.24", seen, false);
  assert.equal(next.cliOfferedVersion, "0.2.21");
  assert.equal(await launchOffer("0.2.24", next, async () => false), null);
});

test("CLI attention can be dismissed once per version without changing other preferences", async () => {
  const seen = acknowledgeOffer("1.0.0", null, false);
  assert.deepEqual(await launchOffer("1.0.0", seen, async () => true), { kind: "cli", inTour: false });
  const done = acknowledgeOffer("1.0.0", seen, true);
  assert.equal(await launchOffer("1.0.0", done, assert.fail), null);
  assert.equal((await launchOffer("1.0.1", done, async () => true)).kind, "cli");
});
