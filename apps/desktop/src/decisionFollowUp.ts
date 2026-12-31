import type { Decision } from "./api";
import { acknowledge, requestKey } from "./threadRules.ts";

export type DecisionResponse = { expected_rev: number } & (
  | { clarify: string; request_id: string; option?: never; text?: never }
  | { option: string; text?: never; clarify?: never }
  | { text: string; option?: never; clarify?: never }
);

export function draftKey(repo: string, d: Decision) {
  return "pons.decision.draft:" + JSON.stringify([repo, d.id, d.created_at]);
}

export function readQuestion(key: string) {
  try { return sessionStorage.getItem(key) ?? ""; } catch { return ""; }
}

export function saveQuestion(key: string, value: string) {
  try {
    if (value) sessionStorage.setItem(key, value);
    else sessionStorage.removeItem(key);
  } catch { /* the mounted field retains the draft */ }
}

export async function askDecision(
  repo: string, d: Decision, question: string,
  send: (repo: string, id: number, payload: DecisionResponse) => Promise<{ decision: Decision }>,
) {
  const expected_rev = d.rev ?? 0;
  const scope = `${draftKey(repo, d)}:${expected_rev}`;
  const clarify = question.trim();
  if (!clarify || d.state !== "open") throw new Error("Reopen the decision to ask a question.");
  const request_id = await requestKey(scope, clarify);
  // Deliberately omit option and text so older hosts cannot treat a question as an answer.
  const { decision } = await send(repo, d.id, { clarify, request_id, expected_rev });
  if (decision.id !== d.id || decision.created_at !== d.created_at || decision.state !== "open"
      || (decision.rev ?? 0) !== expected_rev) {
    throw new Error("This decision changed. Check the latest card before continuing.");
  }
  acknowledge(scope, request_id);
}

export function decisionNotice(text: string) {
  const m = /^Decision (\d+) · (You asked|Explanation): /.exec(text);
  return m && { id: Number(m[1]), heading: m[2], text: text.slice(m[0].length) };
}

export function decisionBinding(threadId: string, card: Decision) {
  const binding = card.thread_decision;
  if (threadId && binding?.thread_id === threadId && card.state === "open" &&
      Number.isSafeInteger(card.id) && card.id > 0 && /^[a-f0-9]{64}$/.test(binding.receipt)) return binding;
}

// A notice is plain text, never authority to open a different thread's card.
export function decisionTarget(cards: Decision[], id: number, at: number, threadId?: string) {
  return cards.find(card => card.id === id && card.state === "open" && card.created_at <= at &&
    (threadId === undefined || decisionBinding(threadId, card)));
}

type Reply = { kind: "dismiss" } | { kind: "text"; text: string } |
  { kind: "option"; label: string } | { kind: "clarify"; question: string; request_id: string };
type Resolve = { op: "resolve_decision"; thread_id: string; id: number; receipt: string; reply: Reply };

export async function resolveThreadDecision(
  send: (op: Resolve) => Promise<{ thread_id: string; decision: Decision }>,
  threadId: string, card: Decision, choice: DecisionResponse | "dismiss",
) {
  const binding = decisionBinding(threadId, card);
  if (!binding || (choice !== "dismiss" && choice.expected_rev !== (card.rev ?? 0))) {
    throw new Error("Refresh this decision in its conversation.");
  }
  const reply: Reply = choice === "dismiss" ? { kind: "dismiss" }
    : choice.clarify !== undefined ? { kind: "clarify", question: choice.clarify, request_id: choice.request_id }
    : choice.option !== undefined ? { kind: "option", label: choice.option }
    : { kind: "text", text: choice.text };
  const { thread_id, decision } = await send({ op: "resolve_decision", thread_id: threadId,
    id: card.id, receipt: binding.receipt, reply });
  const state = reply.kind === "clarify" ? "open" : reply.kind === "dismiss" ? "dismissed" : "answered";
  if (thread_id !== threadId || decision.id !== card.id || decision.created_at !== card.created_at ||
      decision.state !== state || (state !== "open" && (decision.rev ?? 0) <= (card.rev ?? 0))) {
    throw new Error("Unexpected decision response. Refresh this conversation.");
  }
  return { decision, status: null };
}
