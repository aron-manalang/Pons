type Row = { thread_id: string; title: string; created_ms: number };

/** Display hints only. Use one host's full catalog, before filtering or splitting archives. */
export function duplicateLabels(rows: readonly Row[]) {
  const groups = new Map<string, Row[]>();
  for (const row of rows) {
    const key = row.title.normalize().trim().replace(/\s+/g, " ").toLowerCase();
    const group = groups.get(key);
    if (group) group.push(row);
    else groups.set(key, [row]);
  }
  const labels = new Map<string, string>();
  for (const group of groups.values()) {
    if (group.length < 2) continue;
    // Activity can reorder Recents. Break creation-time ties identically on every device.
    group.sort((a, b) => a.created_ms - b.created_ms ||
      (a.thread_id < b.thread_id ? -1 : a.thread_id > b.thread_id ? 1 : 0));
    group.forEach((row, index) => labels.set(row.thread_id, "Chat " + (index + 1)));
  }
  return labels;
}
