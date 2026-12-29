import type { TourState } from "../api";
import { missedEntries, type WhatsNewEntry } from "../whatsnew/index.ts";

export type LaunchOffer =
  | { kind: "first-run" }
  | { kind: "whats-new"; entries: WhatsNewEntry[]; markSeen: true }
  | { kind: "cli"; inTour: false };

// Discovery has no navigation, keyboard or persistence effects. A slow host
// cannot open a dialog over a conversation that has already started.
export async function launchOffer(
  version: string, state: TourState | null, needsTools: () => Promise<boolean>,
): Promise<LaunchOffer | null> {
  if (!state?.firstRunDone) return { kind: "first-run" };
  const entries = state.lastSeenVersion ? missedEntries(state.lastSeenVersion, version) : [];
  if (entries.length) return { kind: "whats-new", entries, markSeen: true };
  if (state.cliOfferedVersion !== version && await needsTools()) return { kind: "cli", inTour: false };
  return null;
}

export function acknowledgeOffer(version: string, state: TourState | null, cli: boolean): TourState {
  return { ...state, firstRunDone: true, lastSeenVersion: version, ...(cli ? { cliOfferedVersion: version } : {}) };
}
