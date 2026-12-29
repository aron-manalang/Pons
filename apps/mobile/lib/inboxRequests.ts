import type { ChatApproval, ChatThread, ThreadApproval, PonsClient, SecretRequest } from "@pons/client";

type RequestReader = Pick<PonsClient, "chatStatus" | "chatApprovals" | "chatSecrets">;

// Keep the authenticated route with the result. A request's repo field can
// be a host-local workspace path, which is never a phone routing key.
export async function inboxRequests(client: RequestReader, route: string, owner: boolean, legacy: boolean) {
  const [status, all] = await Promise.all([
    client.chatStatus(route).catch(() => null),
    owner && !legacy ? client.chatSecrets(route).catch(() => null) : undefined,
  ]);
  const offset = status?.host_now == null ? 0 : status.host_now - Date.now();
  const approvals = status?.approvals ?? await client.chatApprovals(route).catch(() => null);
  const secrets = owner ? all ?? status?.secret_requests ?? [] : [];
  return {
    decisions: status?.decisions ?? [],
    approvals: (approvals ?? []).filter(a => a.status === "pending"),
    secrets: secrets.filter(r => r.status === "open"),
    incomplete: !status || !approvals || all === null,
    offset,
  };
}

export function requestKey(route: string, item: ChatApproval | SecretRequest) {
  return JSON.stringify([route, item.lane, item.id, item.created_at]);
}

export function requestExpiry(expires: number | null | undefined, now: number) {
  if (expires == null || expires <= 0) return { expired: false, label: "" };
  const ms = expires - now;
  return {
    expired: ms <= 0,
    label: ms <= 0 ? "Expired" : ms <= 300_000 ? `Expires in ${Math.ceil(ms / 60_000)} min` : "",
  };
}

type ThreadRow = {
  thread: ChatThread;
  card: ThreadApproval;
  offset: number;
};

// A project can have many independent conversations. Only an explicit,
// unique history route identifies the original owner of an older request.
export function earlierTarget(catalog: ChatThread[], route: string): string | null | undefined {
  const matches = catalog.filter(t => t.legacy_route === route);
  if (!matches.length) return undefined;
  const id = matches[0]?.thread_id;
  if (!id || matches.length !== 1 || catalog.filter(t => t.thread_id === id).length !== 1) return null;
  return id;
}

// A project shortcut opens its original chat, never an independent thread
// that merely happens to be connected to the same repository.
export function projectShortcut(catalog: ChatThread[] | null | undefined, repo: string, hostId?: string) {
  const legacyId = hostId && catalog ? earlierTarget(catalog, repo) : undefined;
  if (legacyId === null) return null;
  return { repo, ...(hostId ? { hostId } : {}), ...(legacyId ? { legacyId } : {}) };
}

export function sameHost(expected: string | undefined, current: string | undefined) {
  return expected === undefined || (!!expected && expected === current);
}

// Waiting only returns approvals. Decisions and other holds still need a
// way back to the conversation, without downloading every transcript.
export function blockedChats(catalog: ChatThread[], visible: Pick<ThreadRow, "thread">[]) {
  const represented = new Set(visible.map(row => row.thread.thread_id));
  return catalog.filter(thread => thread.blocked && !thread.legacy_route && !represented.has(thread.thread_id));
}

// Reuse the catalog read for earlier history. Limit simultaneous requests
// even if a host has many blocked conversations.
export async function conversationInbox(client: Pick<PonsClient, "threads">, legacy: string) {
  const api = client.threads;
  const rows: ThreadRow[] = [];
  if (!api) return { rows, blocked: [], catalog: [], earlier: true, incomplete: false, conflict: false };
  // A failed diagnostic must not hide actionable requests on older hosts.
  let incomplete = false;
  const report = await api.inboxCatalog?.().catch(error => {
    incomplete = !/unknown variant .inbox_catalog./i.test(String(error));
    return null;
  });
  const valid = report && Array.isArray(report.threads) && typeof report.ownership_conflict === "boolean";
  if (api.inboxCatalog && report !== null && !valid) incomplete = true;
  const conflict = valid ? report.ownership_conflict : false;
  const catalog = valid ? report.threads : await api.list().catch(() => null);
  if (!catalog) return { rows, blocked: [], catalog: [], earlier: true, incomplete: true, conflict };
  const earlier = catalog.some(t => t.legacy_route === legacy);
  const seen = new Set<string>();
  const ambiguous = new Set<string>();
  for (const { thread_id } of catalog) {
    if (!thread_id || seen.has(thread_id)) ambiguous.add(thread_id);
    seen.add(thread_id);
  }
  const blocked = blockedChats(catalog, []).filter(thread => !ambiguous.has(thread.thread_id));
  for (let i = 0; i < blocked.length; i += 4) {
    const batch = await Promise.all(blocked.slice(i, i + 4).map(async thread => {
      try {
        const result = await api.waiting(thread.thread_id);
        if (result.truncated) incomplete = true;
        const offset = result.host_now - Date.now();
        return result.approvals.map(card => ({ thread, card, offset }));
      } catch {
        incomplete = true;
        return [];
      }
    }));
    rows.push(...batch.flat());
  }
  return { rows, catalog, earlier, incomplete, conflict: conflict || ambiguous.size > 0, blocked };
}
