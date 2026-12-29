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
) {
  const rest = message.replace(/^(?:i want to work on |work on |connect (?:the )?(?:repository |repo )?)/i, "");
  const name = rest.split(/\. |[:,\n]/, 1)[0].trim().replace(/[.!]+$/, "");
  if (rest === message || name.includes("/")) return [];
  const entries = await registry();
  return [...new Set(entries.filter(r => r.name.toLowerCase() === name.toLowerCase()).map(r => r.path))];
}
