// Presentation only. Worker output stays plain text and cannot add actions.
export function workerNotice(text: string) {
  const [heading, ...lines] = text.split("\n");
  if (!/^(?:\d+ workers finished successfully|\d+ worker results · \d+ needs? attention|Worker .+ (?:finished|exited with code -?\d+|stopped without a confirmed exit code))\.$/.test(heading)) return;
  return { heading, body: lines.join("\n").replace(/^\n/, "") };
}

type Entry = { kind: string; seq: number; ts: number; turn?: number; text?: string; worker_group?: string };

// Only inspect the daemon heading. An answer can itself contain status lines.
function counts(entry: Entry) {
  if (entry.kind !== "notice" || entry.turn != null || !entry.text) return;
  const end = entry.text.indexOf("\n");
  const heading = end < 0 ? entry.text : entry.text.slice(0, end);
  const single = /^Worker .+ (finished|exited with code -?\d+|stopped without a confirmed exit code)\.$/.exec(heading);
  if (single) return { count: 1, failed: Number(single[1] !== "finished"), body: entry.text };
  const batch = /^([2-4]) (?:workers finished successfully|worker results · ([1-4]) needs? attention)\.$/.exec(heading);
  if (!batch || end < 0) return;
  const count = Number(batch[1]);
  const failed = Number(batch[2] ?? 0);
  const body = entry.text.slice(end + 1).replace(/^\n/, "");
  if (failed <= count && body.startsWith("Worker ")) return { count, failed, body };
}

// Read-only views must discard unrelated notices before retaining any text.
export function isWorkerReturn(entry: Entry): boolean {
  return counts(entry) !== undefined;
}

// Fold only adjacent returns in one thread, up to its four worker slots.
// Keep the first row's key stable. Cursors and approval handling use the raw log.
export function groupWorkerReturns<T extends Entry>(entries: T[]): T[] {
  let rows: T[] | undefined;
  for (let i = 0; i < entries.length; i++) {
    const first = entries[i];
    const result = counts(first);
    if (!result) {
      rows?.push(first);
      continue;
    }
    let { count, failed, body } = result;
    let last = i;
    while (count < 4 && last + 1 < entries.length) {
      const next = entries[last + 1];
      if (next.seq !== entries[last].seq + 1 || next.ts < entries[last].ts) break;
      // New delegated launches carry the initiating request across restarts.
      // Only untagged notices use the historical one-minute window.
      if (next.worker_group !== first.worker_group) break;
      if (!first.worker_group && next.ts - first.ts > 60_000) break;
      const more = counts(next);
      if (!more || count + more.count > 4) break;
      count += more.count;
      failed += more.failed;
      body += "\n\n" + more.body;
      last++;
    }
    if (last === i) {
      rows?.push(first);
      continue;
    }
    const heading = failed
      ? `${count} worker results · ${failed} ${failed === 1 ? "needs" : "need"} attention.`
      : `${count} workers finished successfully.`;
    rows ??= entries.slice(0, i);
    rows.push({ ...first, text: heading + "\n\n" + body });
    i = last;
  }
  return rows ?? entries;
}

// One budget per selected conversation. A pending receipt is not proof
// that a process is alive. Back off if a result cannot be delivered.
export function workerReadWindow() {
  let reads = 0;
  return (status: {
    worker_result_pending?: boolean;
    running: boolean;
    queued: number;
    approvals?: { status: string }[];
  }) => {
    if (!status.worker_result_pending) {
      reads = 0;
      return false;
    }
    if (status.running || status.queued || status.approvals?.some(a => a.status === "pending")) return false;
    if (reads >= 30) return false;
    reads++;
    return true;
  };
}
