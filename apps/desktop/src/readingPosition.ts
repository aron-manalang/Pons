// In-memory only. Keep a sequence number and geometry, never a copy of
// a message or a tool result. Activity details can collapse on remount.
export type ReadingPosition = { seq: number; inset: number } | { offset: number };

export function readingPosition(view: HTMLElement): ReadingPosition {
  const bounds = view.getBoundingClientRect();
  let best: ReadingPosition = { offset: view.scrollTop };
  let visible = 0;
  for (const reply of view.querySelectorAll<HTMLElement>(".chat-log > [data-reply]")) {
    const box = reply.getBoundingClientRect();
    if (box.top >= bounds.bottom) break;
    const height = Math.min(box.bottom, bounds.bottom) - Math.max(box.top, bounds.top);
    if (height > visible) {
      visible = height;
      best = { seq: Number(reply.dataset.reply), inset: box.top - bounds.top };
    }
  }
  return best;
}

export function readingOffset(view: HTMLElement, saved: ReadingPosition): number | undefined {
  if ("offset" in saved) return saved.offset;
  const reply = view.querySelector<HTMLElement>(`.chat-log > [data-reply="${saved.seq}"]`);
  // A reset or a shorter history page can remove the anchor. In that
  // case start at the latest message rather than an unrelated offset.
  if (!reply) return undefined;
  return view.scrollTop + reply.getBoundingClientRect().top - view.getBoundingClientRect().top - saved.inset;
}
