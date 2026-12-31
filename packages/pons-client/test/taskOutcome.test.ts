import assert from "node:assert/strict";
import { test } from "node:test";
import { taskOutcome } from "../src/turnActivity";

test("a neutral summary cannot hide a background failure or interruption", () => {
  const text = "Signing check";
  assert.deepEqual(taskOutcome({ status: "failed", text }), {
    text: "Background command failed · Signing check", strong: true,
  });
  assert.deepEqual(taskOutcome({ status: "completed", exit_code: 2, text }), {
    text: "Background command failed (exit 2) · Signing check", strong: true,
  });
  for (const status of ["stopped", "killed"]) {
    assert.deepEqual(taskOutcome({ status, exit_code: 143, text }), {
      text: `Background command ${status} (exit 143) · Signing check`, strong: true,
    });
  }
});

test("routine results stay quiet and fallback summaries appear once", () => {
  assert.deepEqual(taskOutcome({ status: "completed", exit_code: 0, text: "Fixture sync" }), {
    text: "Background command completed · Fixture sync", strong: false,
  });
  for (const status of ["completed", "failed", "stopped"]) {
    const text = "Background command " + status;
    assert.equal(taskOutcome({ status, text }).text, text);
  }
  assert.equal(taskOutcome({ status: "unknown", text: "" }).strong, true);
});
