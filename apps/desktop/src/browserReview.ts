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

function validSize(width: number, height: number): boolean {
  return Number.isInteger(width) && width > 0 && width <= 2560
    && Number.isInteger(height) && height > 0 && height <= 1600;
}

export function matchesBrowserFrame(control: BrowserControl, frame: BrowserFrame): boolean {
  const { card } = control;
  return card.approved && matchesBrowserReview(control, frame.repo, frame.conversation)
    && frame.revision === card.revision
    && validSize(frame.width, frame.height)
    && frame.rgba instanceof Uint8ClampedArray && frame.rgba.buffer instanceof ArrayBuffer
    && frame.rgba.length === frame.width * frame.height * 4;
}

// Create once per trusted local connection and conversation. WebKit may
// expand binary IPC responses to JSON arrays with one number per byte.
export function localBrowserPreview(
  repo: string,
  conversation: string,
  read: (revision: string, signal: AbortSignal) => Promise<Omit<BrowserFrame, "rgba"> & { rgba: string }>,
): NonNullable<BrowserControl["preview"]> {
  return async (revision, signal) => {
    signal.throwIfAborted();
    if (!repo || !conversation || !/^[a-f0-9]{32}$/.test(revision)) throw new Error("Invalid preview request");
    const frame = await read(revision, signal);
    signal.throwIfAborted();
    const { width, height, rgba: encoded } = frame;
    if (frame.repo !== repo || frame.conversation !== conversation || frame.revision !== revision ||
        !validSize(width, height) || typeof encoded !== "string" ||
        encoded.length !== 4 * Math.ceil(width * height * 4 / 3)) throw new Error("Invalid preview response");
    const bytes = atob(encoded);
    if (bytes.length !== width * height * 4) throw new Error("Incomplete preview");
    const rgba = new Uint8ClampedArray(bytes.length);
    for (let i = 0; i < bytes.length; i++) rgba[i] = bytes.charCodeAt(i);
    return { repo, conversation, revision, width, height, rgba };
  };
}
