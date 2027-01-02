import { removeAttachmentToken, type RefFile } from "../../../packages/pons-client/src/attachmentRefs.ts";
import { matchingCheckouts, needsCheckout, newBrief, separateCheckout } from "../../../packages/pons-client/src/newBrief.ts";
import type { ChatThread, ChatThreads } from "@pons/client";

// Keep unsent text and request receipts in this paired session only.
// Never store chat text in navigation URLs or the device's public storage.
export interface ThreadMemory {
  text: string;
  titleHint?: { title: string; label: string };
  offset?: number;
  seen?: number;
  checkoutRequest?: { path: string; id: string };
  sending?: { text: string; request: string; checkout?: string };
}

const clientIds = new WeakMap<object, number>();
let nextId = 1;
export function sessionKey(client: object): number {
  if (!clientIds.has(client)) clientIds.set(client, nextId++);
  return clientIds.get(client)!;
}

const sessions = new WeakMap<object, Map<string, ThreadMemory>>();
export function threadMemory(client: object, id: string): ThreadMemory {
  let chats = sessions.get(client);
  if (!chats) sessions.set(client, chats = new Map());
  let memory = chats.get(id);
  if (!memory) chats.set(id, memory = { text: "" });
  return memory;
}

// Carry the selected row's hint without putting titles in navigation URLs
// or polling the entire host catalog while following a single chat.
export function rememberLabel(memory: ThreadMemory, title: string, label?: string) {
  memory.titleHint = label ? { title, label } : undefined;
}

export function displayTitle(memory: ThreadMemory, title: string) {
  const hint = memory.titleHint;
  return hint && hint.title === title ? hint.label + " · " + title : title;
}

// Attachments remain in the mounted composer. Restored text must not refer
// to files that will no longer be sent.
export function draftText(text: string, files: RefFile[]): string {
  for (let i = files.length - 1; i >= 0; i--) {
    text = removeAttachmentToken(text, files.slice(0, i + 1), i);
  }
  return text;
}

// Uniqueness for deduplication only. Authorization comes from the paired client.
export function requestId() {
  return `phone-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}-${Math.random().toString(36).slice(2)}`;
}

function receipt(memory: ThreadMemory, text: string) {
  if (memory.sending?.text !== text) memory.sending = { text, request: requestId() };
  return memory.sending;
}

function acknowledge(memory: ThreadMemory, attempt: NonNullable<ThreadMemory["sending"]>) {
  if (memory.sending !== attempt) return false;
  delete memory.sending;
  if (memory.text.trim() === attempt.text) memory.text = "";
  return true;
}

interface CheckoutPicker {
  originChoices?: (message: string) => Promise<string[]>;
  registry: () => Promise<{ name: string; path: string }[]>;
  choose: (paths: string[]) => Promise<string | undefined>;
}

async function withCheckout<T>(
  attempt: NonNullable<ThreadMemory["sending"]>, message: string,
  submit: (path?: string) => Promise<T>, current: () => boolean, picker?: CheckoutPicker,
) {
  // A lost acknowledgement must never redirect a retry to another checkout.
  if (attempt.checkout) return submit(attempt.checkout);
  try {
    return await submit();
  } catch (error) {
    if (!picker || !needsCheckout(error)) throw error;
    if (!current()) return;
    const paths = await matchingCheckouts(message.trim(), picker.registry, picker.originChoices);
    if (!current()) return;
    if (paths.length < 2) throw error;
    const selected = await picker.choose(paths);
    if (!selected || !paths.includes(selected) || !current()) return;
    attempt.checkout = selected;
    return submit(selected);
  }
}

// Snapshot the guard when the owner taps Send, before any checkout picker.
export function replyGuard(thread: ChatThread, cursor: unknown, stale: boolean) {
  if (thread.held === true) return { reason: "Replies are on hold. Review the hold on the owning Mac." };
  if (stale || thread.held !== false || thread.archived !== false || thread.legacy_route != null ||
      typeof cursor !== "string" || !/^[a-f0-9]{64}$/.test(cursor)) {
    return { reason: "Can’t verify that replies are allowed. Open the chat on the owning Mac to reply." };
  }
  return { cursor };
}

export async function sendOnce(
  memory: ThreadMemory, text: string, send: (id: string, repo?: string) => Promise<{ message_id: number }>,
  picker?: CheckoutPicker & { active: () => boolean },
) {
  const attempt = receipt(memory, text);
  const sent = await withCheckout(attempt, text, repo => send(attempt.request, repo),
    () => memory.sending === attempt && !!picker?.active(), picker);
  if (!sent) return false as const;
  acknowledge(memory, attempt);
  return sent.message_id;
}

export { newBrief };

/** A false result means the current chat should handle the message.
 * Never fall back to sending a failed handoff to the original conversation. */
export async function handoff(
  memory: ThreadMemory, text: string, attachmentCount: number, api: Pick<ChatThreads, "create"> | undefined,
  active: () => boolean, open: (id: string) => void,
  picker?: CheckoutPicker,
): Promise<boolean | "cancelled"> {
  const message = newBrief(text);
  if (!message) return false;
  if (attachmentCount) throw new Error("Remove attachments to start a new chat. Only the written brief will be sent.");
  if (!api) throw new Error("Starting a new chat needs a paired owner device.");
  const attempt = receipt(memory, text);
  const current = () => active() && memory.sending === attempt;
  const create = (repo?: string) => api.create(attempt.request, repo ? { message, repo } : { message });
  const child = await withCheckout(attempt, message, create, current, picker);
  if (!child) return "cancelled";
  if (!child.thread_id) throw new Error("The host did not return a conversation ID. Retry to recover this chat.");
  if (acknowledge(memory, attempt) && active()) open(child.thread_id);
  return true;
}

export async function openCheckout(
  memory: ThreadMemory, source: ChatThread, path: string, choices: { path: string }[],
  api: Pick<ChatThreads, "create">, active: () => boolean, open: (id: string) => void,
) {
  if (memory.checkoutRequest?.path !== path) memory.checkoutRequest = { path, id: requestId() };
  const attempt = memory.checkoutRequest;
  const next = await separateCheckout(source, path, choices, attempt.id, (id, options) => api.create(id, options));
  if (memory.checkoutRequest !== attempt) return;
  delete memory.checkoutRequest;
  if (active()) open(next);
}
