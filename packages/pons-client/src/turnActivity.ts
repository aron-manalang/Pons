import type { ChatEntry as ClientEntry, TaskEnd } from "./types";

// Desktop has additional action cards. They always prevent quiet handling.
type ChatEntry = ClientEntry | { kind: "connector_sign_in"; seq: number; turn?: number };

// A provider summary may only name the command. Use the recorded outcome
// even when the enclosing turn succeeded, and never expose raw command input.
export function taskOutcome(task: Pick<TaskEnd, "status" | "exit_code" | "text">) {
  const code = task.exit_code;
  const interrupted = task.status === "stopped" || task.status === "killed";
  const failed = task.status === "failed" || (code != null && code !== 0);
  const status = interrupted ? task.status : failed ? "failed" : task.status === "completed" ? "completed" : "ended";
  const label = `Background command ${status}`;
  const exit = code != null && code !== 0 ? ` (exit ${code})` : "";
  const summary = task.text.trim();
  const detail = summary && summary !== `Background command ${task.status}` ? ` · ${summary}` : "";
  return { text: label + exit + detail, strong: status !== "completed" };
}

// A provider may put the same failure in both fields. Keep diagnostics
// out of assistant Markdown and preserve distinct details as plain text.
export function turnOutcome(end: Pick<Extract<ClientEntry, { kind: "turn_end" }>,
  "error" | "result" | "stopped" | "exit_code">, spoke = false) {
  const result = !spoke && end.result?.trim() ? end.result : undefined;
  if (!end.stopped && !end.error && (end.exit_code == null || end.exit_code === 0)) {
    return { reply: result, detail: undefined };
  }
  const error = end.error?.trim();
  const detail = error && result && result.trim() !== error
    ? [error, result].join("\n") : error || result;
  return { reply: undefined, detail };
}

export function callKey(entry: { turn?: number; id: string }): string {
  return `${entry.turn ?? "legacy"}:${entry.id}`;
}

// A project reply is free-form, even if its turn exited successfully.
// Keep unrecognized answers, continuations and mixed batches visible.
function acknowledgement(text: string): boolean {
  const lines = text.trim().split(/\r?\n/);
  if (lines[0] === "From the projects you're watching:") lines.shift();
  return lines.length > 0 && lines.every(line =>
    /^(?:- [^:]+: its main chat|the project|its main chat) answered your message(?: \d+)?: (?:all done|done|ok|noted|checks passed)\.?$/i.test(line));
}

// agent_finished also covers nonzero exits. Only fold known successes.
// Unknown kinds, mixed batches and requests for attention stay in place.
export function routineEvent(e: { source: string; text: string }): boolean {
  if (e.source === "chat_reply") return acknowledgement(e.text);
  return e.source.split(",").every((s) => ["agent_finished", "landed", "lane_ready"].includes(s))
    && !/\b(fail(?:s|ed|ing|ures?)?|errors?|warnings?|blocked|denied|approvals?|unsafe|questions?|decisions?|secrets?|permissions?|sign in|action required|timed? out|timeouts?)\b/i.test(e.text)
    && (!e.source.includes("agent_finished") || /\b(agent|fixer) finished in\b/i.test(e.text));
}

/** Standalone running transitions belong in Activity. Keep terminal, mixed
 * and unknown events in the transcript, even if they mention progress. */
export function taskProgress(entry: ChatEntry): boolean {
  return entry.kind === "event" && entry.source === "task_progress" && entry.turn === undefined
    && /^Task t\d+ (sub-tasks|coder|tester|reviewer) running$/.test(entry.text);
}

type EventEntry = Extract<ChatEntry, { kind: "event" }>;

/** Fold only complete event-only turns. Never infer the input from a
 * turn_input at the beginning of a truncated history page. */
export function transcriptActivity(entries: ChatEntry[]) {
  const results = new Map<string, Extract<ChatEntry, { kind: "tool_result" }>>();
  const calls = new Set<string>();
  const events = new Map<number, EventEntry>();
  const pending = new Map<number, Set<string>>();
  const inputs = new Map<number, number[]>();
  const visible = new Set<number>();
  const quiet = new Map<number, EventEntry[]>();
  const folded = new Set<number>();
  for (const e of entries) {
    if (e.kind === "event" && routineEvent(e)) events.set(e.seq, e);
    if (e.kind === "tool_result") results.set(callKey(e), e);
    if (e.kind === "tool_call") calls.add(callKey(e));
    const turn = e.turn;
    if (turn === undefined) continue;
    switch (e.kind) {
      case "turn_start":
        if (!e.messages?.length || inputs.has(turn)) visible.add(turn);
        inputs.set(turn, [...(e.messages ?? [])]);
        break;
      case "turn_input":
        if (!e.messages?.length || !inputs.has(turn)) visible.add(turn);
        else inputs.get(turn)?.push(...e.messages);
        break;
      case "tool_result":
        if (e.is_error || !pending.get(turn)?.delete(e.id)) visible.add(turn);
        break;
      case "tool_call": {
        const ids = pending.get(turn) ?? new Set<string>();
        if (ids.has(e.id)) visible.add(turn);
        ids.add(e.id);
        pending.set(turn, ids);
        break;
      }
      case "assistant":
        if (e.text.trim()) visible.add(turn);
        break;
      case "turn_end": {
        const ids = inputs.get(turn);
        if (visible.has(turn) || pending.get(turn)?.size || e.exit_code !== 0 || e.stopped || e.error || e.result?.trim()
            || !ids?.length || !ids.every(id => events.has(id))) break;
        quiet.set(turn, ids.map(id => events.get(id)!));
        for (const id of ids) folded.add(id);
        break;
      }
      default:
        visible.add(turn);
    }
  }
  return { results, calls, events, quiet, folded };
}
