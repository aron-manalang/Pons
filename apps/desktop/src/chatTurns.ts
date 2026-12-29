import { callKey, taskProgress, transcriptActivity } from "../../../packages/pons-client/src/turnActivity.ts";
export { callKey };
import type { ChatEntry, ChatStatus } from "./api";

type Event = Extract<ChatEntry, { kind: "event" }>;
type Call = Extract<ChatEntry, { kind: "tool_call" }>;
type End = Extract<ChatEntry, { kind: "turn_end" }>;

export interface Activity {
  events: Event[];
  calls: Call[];
  quiet?: End;
}

function completed(end: End): boolean {
  return !end.stopped && !end.error && end.exit_code === 0;
}

/** Derive rows from the persisted transcript, including partial history.
 * Index once per update, independent of the order tools finish in. */
export function turnActivity(entries: ChatEntry[]) {
  const { results, calls, events, quiet } = transcriptActivity(entries);
  const spoke = new Set<number>();
  const hidden = new Set<number>();
  const groups = new Map<number, Activity>();
  const byTurn = new Map<number, Activity>();
  const ends = new Map<number, End>();
  const latestText = new Map<number, string>();
  for (const e of entries) {
    if (taskProgress(e) || events.has(e.seq)) hidden.add(e.seq);
    if (e.turn === undefined) continue;
    if (e.kind === "turn_end") ends.set(e.turn, e);
    if (e.kind === "assistant" && e.text.trim()) {
      spoke.add(e.turn);
      if (latestText.get(e.turn) === e.text) hidden.add(e.seq);
      latestText.set(e.turn, e.text);
    }
  }
  for (const e of entries) {
    if (e.kind === "tool_result" && calls.has(callKey(e))) hidden.add(e.seq);
    if (e.turn === undefined) continue;
    const turn = e.turn;
    const group = byTurn.get(turn) ?? { calls: [], events: [] };
    if (e.kind === "turn_start" || e.kind === "turn_input") {
      for (const id of e.messages ?? []) {
        const event = events.get(id);
        if (event) group.events.push(event);
      }
    } else if (e.kind === "tool_call" && !results.get(callKey(e))?.is_error) {
      group.calls.push(e);
      hidden.add(e.seq);
    }
    if (!byTurn.has(turn) && (group.calls.length || group.events.length)) {
      groups.set(e.seq, group);
      byTurn.set(turn, group);
    }
  }
  for (const [turn, group] of byTurn) {
    const end = ends.get(turn);
    // Standalone updates stay in Activity. Once a turn takes an event,
    // show its context even if there is no WorkGroup to render it.
    if (!group.calls.length && !quiet.has(turn)) {
      for (const event of group.events) hidden.delete(event.seq);
    }
    if (end && quiet.has(turn)) {
      group.quiet = end;
      hidden.add(end.seq);
    }
  }
  return { groups, results, spoke, hidden };
}

export interface Suggestions { seq: number; items: string[] }

/** Only suggest follow-ups to the latest successful owner turn, with no
 * additional model request. Never turn model-supplied text into an action. */
export function suggestions(entries: ChatEntry[], status: ChatStatus | null): Suggestions | null {
  const end = entries.at(-1);
  if (!status || status.running || status.queued || status.decisions?.length || status.approvals?.length
    || status.secret_requests?.some(r => r.status === "open") || status.connector_requests?.some(r => r.status === "open")
    || end?.kind !== "turn_end" || end.seq !== status.last_seq || !completed(end) || end.turn === undefined) return null;
  const messages = new Set<number>();
  let answer = "";
  for (const e of entries) {
    if (e.turn !== end.turn) continue;
    if (e.kind === "turn_start" || e.kind === "turn_input") {
      for (const id of e.messages ?? []) messages.add(id);
    }
    if (e.kind === "assistant" && e.text.trim()) answer = e.text;
  }
  // A reconnect can return the end of a turn without all its inputs.
  // Do not guess who asked or repeat a follow-up already in that turn.
  const normalize = (s: string) => s.trim().toLowerCase().replace(/[.!?]+$/, "").replace(/\s+/g, " ");
  const asked = new Set<string>();
  for (const e of entries) {
    if (!messages.has(e.seq)) continue;
    if (e.kind !== "user" || !e.from.startsWith("human:")) return null;
    asked.add(normalize(e.text));
    messages.delete(e.seq);
  }
  if (!asked.size || messages.size) return null;
  const text = (end.result?.trim() || answer)
    .replace(/^[ \t]*>.*$/gm, "")
    .replace(/(```|~~~)[\s\S]*?(?:\1|$)/g, "")
    .replace(/`[^`\n]*`/g, "")
    .trim();
  if (!text || /\b(resolved|fixed|passed on retry|green now|no failed (?:checks?|tests?|builds?)|now pass(?:es|ing)?|all (?:checks|tests) pass(?:ed)?|no (?:failures|blockers|checks? failed|tests? failed)|(?:0|zero) (?:checks?|tests?) failed|no longer blocked)\b/i.test(text)) return null;
  const items: string[] = [];
  if (/\b(?:(?:checks?|tests?|build) (?:is |are )?fail(?:ed|ing)|failed (?:checks?|tests?|build))\b/i.test(text)) items.push("Show the failed check");
  if (/\b(?:blocked (?:by|on)|waiting for permission|requires approval)\b/i.test(text)) items.push("Explain the blocker");
  if (/\b(?:two options|trade-offs|alternatives are)\b/i.test(text)) items.push("Compare the options");
  const fresh = items.filter(item => !asked.has(normalize(item)));
  return fresh.length ? { seq: end.seq, items: fresh } : null;
}
