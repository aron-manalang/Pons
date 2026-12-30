/** Only a direct composer instruction transfers text. No history, files,
 * repository or permissions are inherited from the sending conversation. */
export function newBrief(text: string): string | undefined {
  const body = text.trim();
  const direct = /^(?:please[ \t]+)?(?:start|open|create)[ \t]+(?:a(?:[ \t]+new)?|another|new)[ \t]+(?:thread|chat|conversation)(?:[ \t]+(?:to|for|about)[ \t]+|[ \t]*:[ \t\r\n]*)/i;
  const prefix = direct.exec(body) ?? /^new[ \t]+chat[ \t]*:[ \t\r\n]*/i.exec(body);
  return prefix ? body.slice(prefix[0].length).trim() || undefined : undefined;
}

export function needsCheckout(error: unknown) {
  const detail = error instanceof Error ? error.message : String(error);
  return detail.startsWith("Multiple repositories match. Connect the intended checkout first (");
}

// Only select registered matches. Never parse paths from a host error.
export async function matchingCheckouts(
  message: string, registry: () => Promise<{ name: string; path: string }[]>,
  originChoices?: (message: string) => Promise<string[]>,
) {
  const rest = message.replace(/^(?:i want to work on |work on |connect (?:the )?(?:repository |repo )?)/i, "");
  const name = rest.split(/\. |[:,\n]/, 1)[0].trim().replace(/[.!]+$/, "");
  if (rest === message) return [];
  // A checkout may have a local alias. Never infer its owner from the
  // display name. Limit verified host results to the same registry.
  if (name.includes("/") || rest.startsWith("https://github.com/")) {
    if (!originChoices) return [];
    const paths = await originChoices(message);
    if (!Array.isArray(paths) || paths.some(p => typeof p !== "string" || !p)) return [];
    const registered = new Set((await registry()).map(r => r.path));
    return [...new Set(paths.filter(p => registered.has(p)))];
  }
  const entries = await registry();
  return [...new Set(entries.filter(r => r.name.toLowerCase() === name.toLowerCase()).map(r => r.path))];
}

// A running conversation may already own workers, approvals or a hold.
// Correct the destination without moving its work or replaying its brief.
type ConnectedChat = { thread_id: string; repo: string | null; archived: boolean };
export async function separateCheckout(
  source: ConnectedChat, path: string, choices: { path: string }[], request: string,
  create: (id: string, options: { repo: string }) => Promise<ConnectedChat>,
) {
  if (!source.repo || source.archived || !path || path === source.repo || !choices.some(r => r.path === path)) {
    throw new Error("Choose another registered repository.");
  }
  const next = await create(request, { repo: path });
  if (!next.thread_id || next.thread_id === source.thread_id || next.repo !== path || next.archived) {
    throw new Error("Could not verify the new chat. Check Recents before retrying.");
  }
  return next.thread_id;
}
