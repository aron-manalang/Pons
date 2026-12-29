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
