export function callKey(entry: { turn?: number; id: string }): string {
  return `${entry.turn ?? "legacy"}:${entry.id}`;
}

// agent_finished also covers nonzero exits. Only fold known successes.
// Unknown kinds, mixed batches and requests for attention stay in place.
export function routine(e: { turn?: number; source: string; text: string }): boolean {
  // Only the standalone, daemon-verified running transition is panel-only.
  // Never suppress a mixed batch, changed format or terminal task status.
  if (e.source === "task_progress") {
    return e.turn === undefined && /^Task t\d+ (sub-tasks|coder|tester|reviewer) running$/.test(e.text);
  }
  return e.source.split(",").every((s) => ["agent_finished", "landed", "lane_ready", "chat_reply"].includes(s))
    && !/\b(fail(?:ed|ure)?|error|warning|blocked|denied|approval|unsafe|question|decision|secret|permission|sign in|action required)\b/i.test(e.text)
    && (!e.source.includes("chat_reply") || !/[?？]/.test(e.text))
    && (!e.source.includes("agent_finished") || /\b(agent|fixer) finished in\b/i.test(e.text));
}
