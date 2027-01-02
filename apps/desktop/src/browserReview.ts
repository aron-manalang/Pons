// The owner transport binds the host and conversation. The revision only
// detects stale actions and is never a credential.
export interface BrowserReview {
  readonly conversation: string;
  readonly actor: string;
  readonly run: string;
  readonly origin: string;
  readonly revision: string;
  readonly approved: boolean;
}
export type BrowserAction = "allow" | "deny" | "take_over";
export interface BrowserControl {
  readonly repo: string;
  readonly card: BrowserReview;
  // A local owner source must recheck the lease and review before delivery.
  // Supply a stable, bound callback per owner connection. Rotate it on
  // reconnect so an earlier opt-in cannot carry over to another source.
  readonly preview?: (this: void, revision: string, signal: AbortSignal) => Promise<BrowserFrame>;
  // Resolve after refreshing the authoritative card, including on takeover.
  act(revision: string, action: BrowserAction): Promise<void>;
}

export function matchesBrowserReview(control: BrowserControl, repo: string, conversation: string): boolean {
  const c = control.card;
  if (repo !== control.repo || !conversation || c.conversation !== conversation ||
      typeof c.approved !== "boolean" || !/^[a-f0-9]{32}$/.test(c.revision) ||
      [c.actor, c.run, c.conversation].some((s) => typeof s !== "string" || !s.trim() ||
        /[\p{Cc}\p{Cf}]/u.test(s))) return false;
  try {
    const url = new URL(c.origin);
    return url.protocol === "https:" && url.origin === c.origin;
  } catch {
    return false;
  }
}

/** Trusted local owner source only. Never cache these pixels in chat state. */
export interface BrowserFrame {
  readonly repo: string;
  readonly conversation: string;
  readonly revision: string;
  readonly width: number;
  readonly height: number;
  readonly rgba: Uint8ClampedArray<ArrayBuffer>;
}

export function matchesBrowserFrame(control: BrowserControl, frame: BrowserFrame): boolean {
  const { card } = control;
  return card.approved && matchesBrowserReview(control, frame.repo, frame.conversation)
    && frame.revision === card.revision
    && Number.isInteger(frame.width) && frame.width > 0 && frame.width <= 2560
    && Number.isInteger(frame.height) && frame.height > 0 && frame.height <= 1600
    && frame.rgba instanceof Uint8ClampedArray && frame.rgba.buffer instanceof ArrayBuffer
    && frame.rgba.length === frame.width * frame.height * 4;
}
