/** A thread is independent of a repository and provider session. */
export interface Conversation {
  thread_id: string;
  origin?: "discord";
  title: string;
  repo: string | null;
  legacy_route?: string | null;
  watches?: number;
  awaiting_replies?: number;
  created_ms: number;
  archived: boolean;
  running?: boolean;
  blocked?: boolean;
  held?: boolean | null;
  last_seq?: number;
}

export interface InboxCatalog {
  threads: Conversation[];
  ownership_conflict: boolean;
}

// Keep the sidebar and Inbox on one snapshot. Only a host that explicitly
// lacks the new operation can fall back to a list without diagnostics.
export async function readInboxCatalog(read: () => Promise<InboxCatalog>, list: () => Promise<Conversation[]>) {
  let report: InboxCatalog;
  try {
    report = await read();
  } catch (error) {
    if (!/unknown variant .inbox_catalog./i.test(String(error))) throw error;
    return { threads: await list(), ownership_conflict: false };
  }
  if (!Array.isArray(report?.threads) || typeof report.ownership_conflict !== "boolean") {
    throw new Error("Incomplete conversation catalog");
  }
  return report;
}

// Earlier requests already have project or history rows. An archived
// independent chat can still have outstanding work.
export function waitingThreads(threads: Conversation[]) {
  return threads.filter(t => t.blocked && !t.legacy_route);
}

// A project shortcut and its earlier chat share one route. Independent
// chats connected to that project have their own @thread: key instead.
export function readPositions() {
  const seen = new Map<string, number>();
  return {
    baseline(threads: Conversation[]) {
      for (const row of threads) {
        if (row.legacy_route && !seen.has(row.legacy_route) && row.last_seq !== undefined) {
          seen.set(row.legacy_route, row.last_seq);
        }
      }
    },
    displayed(key: string, seq?: number) {
      if (seq !== undefined) seen.set(key, Math.max(seq, seen.get(key) ?? 0));
    },
    unread(row: Conversation) {
      const last = row.last_seq ?? 0;
      return last > (seen.get(row.legacy_route ?? `@thread:${row.thread_id}`) ?? (row.legacy_route ? last : 0));
    },
  };
}

export const conversationReads = readPositions();

export type ThreadAction =
  | { op: "create"; request_id: string; message?: string; repo?: string }
  | { op: "send"; thread_id: string; request_id: string; message: string }
  | { op: "rename"; thread_id: string; title: string }
  | { op: "connect"; thread_id: string; repo: string }
  | { op: "archive" | "restore"; thread_id: string };

export { newBrief } from "../../../packages/pons-client/src/newBrief.ts";

/** Reuse a key only for a retry of the same unacknowledged request. */
export async function requestKey(scope: string, text: string) {
  // A retry token must not keep a second plaintext copy of a discarded draft.
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  const message = Array.from(new Uint8Array(digest)).join(".");
  const storage = `pons.request:${scope}`;
  try {
    const prior = JSON.parse(sessionStorage.getItem(storage) ?? "null");
    if (prior?.message === message && prior.id) return prior.id as string;
  } catch { /* storage unavailable */ }
  const id = crypto.randomUUID();
  try { sessionStorage.setItem(storage, JSON.stringify({ id, message })); } catch { /* this attempt only */ }
  return id;
}

export function acknowledge(scope: string, id: string) {
  const storage = `pons.request:${scope}`;
  try {
    if (JSON.parse(sessionStorage.getItem(storage) ?? "null")?.id === id) sessionStorage.removeItem(storage);
  } catch { /* storage unavailable */ }
}
