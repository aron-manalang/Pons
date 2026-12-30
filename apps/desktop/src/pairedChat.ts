import { activityRoute, type CheckoutReport } from "./checkoutCompare.ts";
import { acknowledge, requestKey, type Conversation } from "./threadRules.ts";
import type { ChatLog } from "./api";

export type PeerOperation =
  | { op: "list" }
  | { op: "open"; thread_id: string }
  | { op: "create"; repo: string; message: string; request_id: string };

export interface Destination {
  source: string;
  machine: string;
  path: string;
  report: CheckoutReport;
}

function belongs(row: Conversation, path: string) {
  return row?.repo === path && row.legacy_route == null && typeof row.title === "string" &&
    typeof row.thread_id === "string" && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(row.thread_id);
}

export function peerCatalog(value: unknown, path: string): Conversation[] {
  if (!Array.isArray(value)) throw new Error("Missing conversation list");
  const rows = value.filter(r => belongs(r, path));
  if (new Set(rows.map(r => r.thread_id)).size !== rows.length) throw new Error("Ambiguous conversation");
  return rows.sort((a, b) => b.created_ms - a.created_ms);
}

export function peerMessages(value: unknown, path: string, id: string) {
  const view = value as { thread: Conversation; log: ChatLog };
  if (!belongs(view?.thread, path) || view.thread.thread_id !== id || !Array.isArray(view.log?.entries)) {
    throw new Error("Unexpected paired conversation");
  }
  const removed = new Set(view.log.entries.flatMap(e => e.kind === "message_unsent" ? [e.id] : []));
  return view.log.entries.flatMap(e =>
    (e.kind === "assistant" || (e.kind === "user" && !removed.has(e.seq))) && typeof e.text === "string"
      ? [{ kind: e.kind, text: e.text, seq: e.seq }] : []);
}

// Only an explicit repository identifier can be included in the new brief.
// Never reuse trailing instructions from the comparison input.
export function projectLabel(input: string) {
  const label = input.trim();
  return /^(?:https:\/\/github\.com\/)?[\w.-]+\/[\w.-]+$/.test(label) ||
    /^[\w-]+(?:[. ][\w-]+)*$/.test(label) ? label : undefined;
}

// Keep an uncertain attempt stable even if session storage is unavailable.
const pending = new Map<string, Promise<string>>();

export async function startPairedChat(
  target: Destination, project: string, text: string,
  probe: (selector: string) => Promise<unknown>,
  create: (op: Extract<PeerOperation, {op: "create"}>) => Promise<unknown>,
  active: () => boolean,
) {
  const label = projectLabel(project);
  if (!label || !text.trim() || !target.machine || !target.source) throw new Error("Missing project or brief");
  const { machine, report, path } = target;
  const message = `Work on ${label}: ${text.trim()}`;
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify([target.source, path, message])));
  const scope = JSON.stringify(["paired", machine, report.selector, Array.from(new Uint8Array(digest))]);
  if (!await activityRoute(machine, report, path, probe, active) || !active()) return;
  const receipt = pending.get(scope) ?? requestKey(scope, message);
  pending.set(scope, receipt);
  if (pending.size > 64) pending.delete(pending.keys().next().value!);
  const request_id = await receipt;
  if (!active()) return;
  const child = await create({op: "create", repo: path, message, request_id}) as Conversation;
  if (!belongs(child, path) || child.archived !== false) throw new Error("Unexpected conversation");
  if (!active()) return;
  pending.delete(scope);
  acknowledge(scope, request_id);
  return child;
}
