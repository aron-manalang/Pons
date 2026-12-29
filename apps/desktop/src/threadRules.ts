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

// Only the host determines ambiguity. Never treat paths in an error message
// as selectable projects. Limit choices to registered exact display names.
export async function createHandoff(
  scope: string, request_id: string, message: string, active: () => boolean,
  create: (operation: Extract<ThreadAction, { op: "create" }>) => Promise<Conversation>,
  registry: () => Promise<{ name: string; path: string }[]>,
  choose: (paths: string[]) => Promise<string | undefined>,
): Promise<Conversation | undefined> {
  const storage = `pons.request:${scope}`;
  const operation = { op: "create" as const, request_id, message };
  const digest = async (path: string) => Array.from(new Uint8Array(
    await crypto.subtle.digest("SHA-256", new TextEncoder().encode(path)),
  )).join(".");
  let saved: string | undefined;
  try {
    const prior = JSON.parse(sessionStorage.getItem(storage) ?? "null");
    if (prior?.id === request_id) saved = prior.checkout;
  } catch { /* session storage is optional */ }
  const paths = async () => {
    const rest = message.replace(/^(?:i want to work on |work on |connect (?:the )?(?:repository |repo )?)/i, "");
    const name = rest.split(/\. |[:,\n]/, 1)[0].trim().replace(/[.!]+$/, "");
    if (rest === message || name.includes("/")) return [];
    const entries = await registry();
    return [...new Set(entries.filter(r => r.name.toLowerCase() === name.toLowerCase()).map(r => r.path))];
  };
  if (!active()) return;
  if (saved) {
    for (const path of await paths()) {
      if (await digest(path) === saved && active()) return create({ ...operation, repo: path });
    }
    throw new Error("The selected checkout is no longer available. Check Recents before starting another chat.");
  }
  try {
    return await create(operation);
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    if (!detail.startsWith("Multiple repositories match. Connect the intended checkout first (")) throw err;
    const choices = await paths();
    if (!active()) return;
    if (choices.length < 2) throw err;
    const repo = await choose(choices);
    if (!repo || !choices.includes(repo) || !active()) return;
    const checkout = await digest(repo);
    if (!active()) return;
    try {
      const prior = JSON.parse(sessionStorage.getItem(storage) ?? "null");
      if (prior?.id === request_id) sessionStorage.setItem(storage, JSON.stringify({ ...prior, checkout }));
    } catch { /* same storage policy as requestKey */ }
    return create({ ...operation, repo });
  }
}
