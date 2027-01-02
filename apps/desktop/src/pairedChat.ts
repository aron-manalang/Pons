import { previewTurn } from "./threadPolling.ts";
import { duplicateLabels } from "../../../packages/pons-client/src/threadLabels.ts";
import { decisionBinding, decisionNotice } from "./decisionFollowUp.ts";
import { readWorkers } from "./threadWorkers.ts";
import { groupWorkerReturns, isWorkerReturn, workerReadWindow } from "../../../packages/pons-client/src/workerNotice.ts";
import { activityRoute, type CheckoutReport } from "./checkoutCompare.ts";
import { acknowledge, requestKey, type Conversation } from "./threadRules.ts";
import type { ChatLog, Decision, MachineEvent } from "./api";

/** One budget per selected view or send. A changing preview must never
 * restart fast polling. Events that already need a read take precedence. */
export function peerReadDelay(now = () => performance.now()) {
  let regularDue: number | undefined;
  let starts = 0;
  let sawPreview = false;
  return (fast: boolean, running: boolean, preview: boolean, behind: boolean) => {
    const firstPreview = running && preview && !sawPreview;
    if (firstPreview) sawPreview = true;
    const starting = running && !preview && starts < 2;
    if (!starting) starts = 2;
    if (!fast || behind) {
      regularDue = undefined;
      return behind ? 0 : 5000;
    }
    if (firstPreview) {
      regularDue = now() + 400;
      return 210;
    }
    if (regularDue !== undefined) {
      // Preserve the original read deadline. A slow request that already
      // crossed it counts as that read, without a catch-up loop.
      const remaining = regularDue - now();
      regularDue = undefined;
      return remaining > 0 ? remaining : 400;
    }
    if (starting) return [75, 140][starts++];
    return 400;
  };
}

export type PeerOperation =
  | { op: "checkout_probe"; selector: string }
  | { op: "list" }
  | { op: "snapshot"; thread_id: string }
  | { op: "open"; thread_id: string; since?: number }
  | { op: "send"; cursor: string; thread_id: string; repo: string; selector: string; message: string; request_id: string }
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

export type PeerRow = Conversation & { displayTitle: string; sendCursor?: string };

function validCursor(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
}

export function peerRows(value: unknown, path: string): PeerRow[] {
  const rows = peerCatalog(value, path);
  // Match the host sidebar before narrowing to this checkout. Never use
  // a peer-supplied display title or expose the other rows to the view.
  const labels = duplicateLabels((value as Conversation[]).filter(row =>
    typeof row?.thread_id === "string" && typeof row.title === "string" && Number.isSafeInteger(row.created_ms)));
  return rows.map(row => {
    const label = labels.get(row.thread_id);
    return { ...row, displayTitle: label ? row.title + " · " + label : row.title };
  });
}

export async function peerWorkers(value: unknown, path: string, id: string, resultSeq: number) {
  const view = value as { last_seq: number; project?: string; worker_status?: { partial?: boolean } };
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(path));
  const project = Array.from(new Uint8Array(digest), b => b.toString(16).padStart(2, "0")).join("");
  if (view?.project !== project || !Number.isSafeInteger(view.last_seq) || view.last_seq < resultSeq ||
      typeof view.worker_status?.partial !== "boolean") {
    throw new Error("Worker status unavailable");
  }
  const { workers, partial } = readWorkers(id, value);
  return { partial, rows: workers.map(({ lane, running, exit_code }) => ({
    lane, status: running ? "Running" : exit_code === null ? "Outcome unknown"
      : exit_code === 0 ? "Succeeded" : "Failed",
  })) };
}

export function peerMessages(value: unknown, path: string, id: string) {
  const view = value as { thread: Conversation; log: ChatLog };
  if (!belongs(view?.thread, path) || view.thread.thread_id !== id || !Array.isArray(view.log?.entries)) {
    throw new Error("Unexpected paired conversation");
  }
  const removed = new Set(view.log.entries.flatMap(e => e.kind === "message_unsent" ? [e.id] : []));
  const messages: {kind: "user" | "assistant" | "notice" | "decision"; text: string; seq: number; ts: number; worker_group?: string}[] = [];
  for (const e of view.log.entries) {
    if (e.kind === "notice" && typeof e.text === "string" && Number.isSafeInteger(e.ts) && isWorkerReturn(e)) {
      messages.push({kind:e.kind, seq:e.seq, ts:e.ts, text:e.text, worker_group:e.worker_group});
    } else if (e.kind === "notice" && e.turn == null && e.worker_group == null &&
        Number.isSafeInteger(e.ts) && typeof e.text === "string" && decisionNotice(e.text)) {
      // Keep questions separate from worker results and never derive
      // peer actions or decision authority from transcript text.
      messages.push({kind:"decision", seq:e.seq, ts:e.ts, text:e.text});
    } else if ((e.kind === "assistant" || (e.kind === "user" && !removed.has(e.seq))) && typeof e.text === "string") {
      messages.push({kind:e.kind, text:e.text, seq:e.seq, ts:e.ts});
    }
  }
  return messages;
}

// A peer can inspect a bound question. Never retain the receipt or
// answer metadata in the display model.
function peerDecisions(cards: Decision[], id: string) {
  if (!Array.isArray(cards) || cards.some(card => !card)) return [];
  const ids = new Set<number>();
  const duplicate = new Set<number>();
  for (const card of cards) {
    if (ids.has(card.id)) duplicate.add(card.id);
    ids.add(card.id);
  }
  return cards.flatMap(card => {
    if (duplicate.has(card.id) || !decisionBinding(id, card) ||
        !Number.isSafeInteger(card.created_at) || typeof card.question !== "string" ||
        !Array.isArray(card.options) || !card.options.length ||
        card.options.some(o => typeof o?.label !== "string")) return [];
    const optional = (s?: string) => typeof s === "string" ? s : undefined;
    const options = card.options.map(o => ({label:o.label, description:optional(o.description)}));
    const recommended = options.find(o => o.label === card.recommended)?.label;
    return [{ id:card.id, created_at:card.created_at, question:card.question,
      context:optional(card.context), options, recommended, reason:recommended ? optional(card.reason) : undefined }];
  });
}

export type PeerDecision = ReturnType<typeof peerDecisions>[number];

// Keep just the visible text and a cursor over *all* raw entries. Status
// can lead the transcript while the daemon flushes a committed batch.
export function peerWindow(machine: string, path: string, id: string) {
  let cursor: number | undefined;
  const workerRead = workerReadWindow();
  let waiting = false;
  let hasCards = false;
  let sendCursor: string | undefined;
  let resultSeq = 0;
  let hinted = 0;
  let visible: ReturnType<typeof peerMessages> = [];
  return {
    matches: (host: string, repo: string, thread: string) => host === machine && repo === path && thread === id,
    cursor: () => cursor,
    // Idle catalog polls can skip the transcript, but cannot issue a guard.
    sendCursor: () => sendCursor,
    // A hint schedules a normal read. It never advances the trusted cursor.
    wake({machine: host, event}: MachineEvent) {
      const seq = event?.seq;
      if (host !== machine || event?.type !== "worker_return" || event.thread_id !== id ||
          typeof seq !== "number" || !Number.isSafeInteger(seq) || seq <= Math.max(cursor ?? 0, hinted)) return false;
      hinted = seq;
      return true;
    },
    behind: () => hinted > (cursor ?? 0),
    waiting: () => waiting,
    // Dismissing a decision can change status without a transcript entry.
    needsStatus: (row: Conversation) => hasCards || !!row.blocked,
    operation: () => ({ op: "open" as const, thread_id: id, ...(cursor !== undefined && { since: cursor }) }),
    append(value: unknown) {
      const incoming = peerMessages(value, path, id);
      const {log, thread, send_cursor} = value as {log: ChatLog; thread: Conversation; send_cursor?: unknown};
      const tail = log.status.last_seq;
      let last = cursor;
      if (!Number.isSafeInteger(tail) || tail < 0 || tail < (last ?? 0)) {
        cursor = undefined;
        throw new Error("Conversation cursor changed");
      }
      for (const entry of log.entries) {
        if (!Number.isSafeInteger(entry.seq) || entry.seq < 1 || entry.seq > tail ||
            (last !== undefined && entry.seq !== last + 1)) {
          cursor = undefined;
          throw new Error("Incomplete conversation update");
        }
        last = entry.seq;
      }
      const removed = new Set(log.entries.flatMap(e => e.kind === "message_unsent" ? [e.id] : []));
      const previous = cursor === undefined ? [] : visible.filter(m => !removed.has(m.seq));
      // Grouped rows retain the first sequence, even when another result arrives.
      if (cursor === undefined) resultSeq = 0;
      for (const message of incoming) {
        if (message.kind === "notice") resultSeq = message.seq;
      }
      visible = [...previous, ...incoming].slice(-200);
      cursor = last ?? 0;
      waiting = workerRead(log.status);
      // Keep individual notices for the next poll. Grouping the previous
      // display again would lose the last raw sequence and timestamp.
      const cards = thread.archived || thread.held !== false ? [] : peerDecisions(log.status.decisions ?? [], id);
      hasCards = cards.length > 0;
      sendCursor = thread.archived === false && thread.held === false && validCursor(send_cursor) ? send_cursor : undefined;
      // Preview text belongs to this snapshot only. Never fold it into
      // committed history, worker notices or the raw sequence cursor.
      const prose = log.status.prose_preview;
      const preview = cursor === tail && thread.archived === false && thread.held === false &&
        log.status.running === true && prose && typeof prose.text === "string" &&
        Number.isSafeInteger(prose.turn) && prose.turn > 0 && previewTurn(log.status) !== undefined
        ? prose.text : undefined;
      return { preview, cards, resultSeq, messages: groupWorkerReturns(visible), archived: thread.archived, held: thread.held,
        running: log.status.running || log.status.queued > 0 || cursor < tail,
        blocked: !!log.status.approvals?.length || !!log.status.decisions?.some(d => !d || d.state === "open") };
    },
  };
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
  const message = `Work on ${label}: ${text.trim()}`;
  return deliver(target, message, null, probe, active, async request_id => {
    const child = await create({op: "create", repo: target.path, message, request_id}) as Conversation;
    if (!belongs(child, target.path) || child.archived !== false) throw new Error("Unexpected conversation");
    return child;
  });
}

export async function replyOnPeer(
  target: Destination, row: Conversation & { sendCursor?: string }, text: string,
  probe: (selector: string) => Promise<unknown>,
  send: (op: Extract<PeerOperation, {op: "send"}>) => Promise<unknown>,
  active: () => boolean,
) {
  const message = text.trim();
  const cursor = row.sendCursor;
  if (!validCursor(cursor) || !message || !target.machine || !belongs(row, target.path) || row.archived !== false || row.held !== false || row.blocked) {
    throw new Error("Unexpected conversation");
  }
  return deliver(target, message, row.thread_id, probe, active, async request_id => {
    const receipt = await send({op: "send", cursor, thread_id: row.thread_id, repo: target.path,
      selector: target.report.selector, message, request_id}) as {message_id: number; thread_id?: string; request_id?: string};
    // Older paired daemons return only the message sequence.
    if (receipt && typeof receipt === "object" && ("thread_id" in receipt || "request_id" in receipt) &&
        (receipt.thread_id !== row.thread_id || receipt.request_id !== request_id)) {
      throw new Error("Unexpected receipt");
    }
    if (!Number.isSafeInteger(receipt?.message_id) || receipt.message_id < 1) throw new Error("Invalid receipt");
    return receipt.message_id;
  });
}

async function deliver<T>(
  target: Destination, message: string, thread: string | null, probe: (selector: string) => Promise<unknown>,
  active: () => boolean, submit: (request_id: string) => Promise<T>,
) {
  const { machine, report, path } = target;
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify([thread ? "reply" : "create", thread ?? target.source, path, message])));
  const scope = JSON.stringify(["paired", machine, report.selector, Array.from(new Uint8Array(digest))]);
  if (!await activityRoute(machine, report, path, probe, active) || !active()) return;
  const receipt = pending.get(scope) ?? requestKey(scope, message);
  pending.set(scope, receipt);
  if (pending.size > 64) pending.delete(pending.keys().next().value!);
  const request_id = await receipt;
  if (!active()) return;
  const result = await submit(request_id);
  if (!active()) return;
  pending.delete(scope);
  acknowledge(scope, request_id);
  return result;
}
