import assert from "node:assert/strict";
import { test } from "node:test";
import { earlierWork } from "../src/earlierWork";

test("earlier work stays on its original route, separate from approval state", () => {
  const row = { legacy_route: "@general", watches: 1, awaiting_replies: 2 };
  assert.equal(earlierWork(row), "1 watch · 2 pending replies");
  assert.equal(earlierWork({ ...row, watches: 2, awaiting_replies: 1 }), "2 watches · 1 pending reply");
  for (const legacy_route of [undefined, null, "/repo"]) {
    assert.equal(earlierWork({ ...row, legacy_route }), "");
  }
  assert.equal(earlierWork({ legacy_route: "@general" }), "");
  assert.equal(earlierWork({ ...row, watches: 0, awaiting_replies: -1 }), "");
  assert.equal(earlierWork({ ...row, watches: NaN, awaiting_replies: 1.5 }), "");
});
