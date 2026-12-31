import { turnOutcome } from "../../../packages/pons-client/src/turnActivity.ts";
import type { ChatEntry, ChatStatus } from "./api";

// The daemon's thread_open is a snapshot, not a long poll. A send may be
// acknowledged while a snapshot is in flight. Keep that wakeup until the
// next read starts instead of letting a stale idle snapshot put it to sleep.
export function threadPolling() {
  let pending = false;
  let reviewReads = 0;
  let resume: (() => void) | undefined;
  const initial = [55, 65, 200, 250];
  let attempt = initial.length;
  return {
    // A paired owner may be asking about this card. Refresh only while
    // expanded, with a finite budget independent of the send burst.
    reviewing(open: boolean) {
      reviewReads = open ? 30 : 0;
      if (open) resume?.();
    },
    wake() {
      attempt = 0;
      if (resume) resume();
      else pending = true;
    },
    async wait(active: boolean, pendingResult = false) {
      if (pending) {
        pending = false;
        return;
      }
      const reviewing = reviewReads > 0;
      if (reviewing) reviewReads--;
      const delay = active ? initial[attempt++] ?? 400 : pendingResult || reviewing ? 400 : 2500;
      await new Promise<void>((resolve) => {
        const timer = setTimeout(done, delay);
        function done() {
          clearTimeout(timer);
          resume = undefined;
          resolve();
        }
        resume = done;
      });
    },
  };
}

export function previewTurn(status: Pick<ChatStatus, "running" | "turn" | "prose_preview">) {
  const preview = status.prose_preview;
  return status.running && preview && preview.turn === status.turn && preview.text.trim()
    ? preview.turn : undefined;
}

type Phase = "acknowledged" | "preview-received" | "first-text" | "saved-text" | "complete";
type Measure = (phase: Phase, start: number) => void;
function measure(phase: Phase, start: number) {
  // Local User Timing entries only. No host timestamps, message IDs, tool
  // names, prompts or responses. Unsupported webviews still send normally.
  const name = `pons.thread.submit-to-${phase}`;
  try {
    if (performance.getEntriesByName(name, "measure").length >= 100) performance.clearMeasures(name);
    performance.measure(name, { start });
  } catch { /* User Timing Level 3 is optional */ }
}

/** One tracker per mounted conversation. The provider's first delta is not
 * necessarily visible. Track the React commit of the first assistant text
 * separately from the turn end. Never attribute an unrelated turn to a send. */
export function threadTimings(record: Measure = measure) {
  const pending = new Map<number, {
    start: number; turn?: number; inputSeq?: number; initial?: boolean;
    received?: boolean; first?: boolean; saved?: boolean;
  }>();
  return {
    acknowledged(message: number, start: number) {
      record("acknowledged", start);
      if (pending.size >= 100) pending.delete(pending.keys().next().value!);
      pending.set(message, { start });
    },
    received(entries: ChatEntry[], turn?: number) {
      if (!pending.size || turn === undefined) return;
      // An incremental read may contain only status. Use either a previously
      // committed turn start or the one in this response, never a steer.
      const start = entries.find(e => e.kind === "turn_start" && e.turn === turn);
      for (const [id, sample] of pending) {
        if (sample.received || sample.first) continue;
        if (sample.turn !== undefined ? !sample.initial || sample.turn !== turn
          : start?.kind !== "turn_start" || !start.messages.includes(id)) continue;
        record("preview-received", sample.start);
        sample.received = true;
      }
    },
    committed(entries: ChatEntry[], previewTurn?: number) {
      if (!pending.size) return;
      for (const e of entries) {
        if (e.kind === "message_unsent") pending.delete(e.id);
        if (e.turn === undefined) continue;
        if (e.kind === "turn_start" || e.kind === "turn_input") {
          for (const id of e.messages ?? []) {
            const sample = pending.get(id);
            if (sample) {
              sample.turn = e.turn;
              sample.inputSeq = e.seq;
              sample.initial = e.kind === "turn_start";
            }
          }
        }
        if (e.kind !== "assistant" && e.kind !== "turn_end") continue;
        for (const [id, sample] of pending) {
          if (sample.turn !== e.turn || sample.inputSeq === undefined || e.seq <= sample.inputSeq) continue;
          const text = e.kind === "assistant" ? e.text : turnOutcome(e).reply;
          if (!sample.saved && text?.trim()) {
            if (!sample.first) record("first-text", sample.start);
            sample.first = true;
            record("saved-text", sample.start);
            sample.saved = true;
          }
          if (e.kind === "turn_end") {
            record("complete", sample.start);
            pending.delete(id);
          }
        }
      }
      // Steering may join text already in flight. Attribute a preview only
      // to messages that started its turn, once per message.
      if (previewTurn !== undefined) for (const sample of pending.values()) {
        if (sample.initial && sample.turn === previewTurn && !sample.first) {
          record("first-text", sample.start);
          sample.first = true;
        }
      }
    },
  };
}

// Build fresh for each transcript render. A live reply occupies the next
// prose slot until its saved entry arrives, even with intervening tool rows.
export function replyKeys(repo: string) {
  const previous = new Map<number, number>();
  return (turn: number | undefined, seq?: number) => {
    if (turn === undefined) return seq;
    const key = `reply-${repo}-${turn}-${previous.get(turn) ?? "first"}`;
    if (seq !== undefined) previous.set(turn, seq);
    return key;
  };
}
