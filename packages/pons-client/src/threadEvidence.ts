interface Choice {
  id: number;
  state: string;
  recommended_option: number | null;
  selected_option: number | null;
  custom_answer: boolean;
}

export interface ThreadEvidence {
  thread_id: string;
  worker_mode?: "Ask" | "Auto" | null;
  observe_cursor?: string | null;
  release_cursor?: string | null;
  saved_revision?: string | null;
  current: {
    held: boolean;
    observed_ms: number;
    source_revision: string | null;
    decisions: Choice[];
    landing_receipts?: { outcome: { status: string; commit_id?: string } }[];
    landing_history_truncated?: boolean;
  };
  blockers: string[];
}

const reasons = new Map([
  ["interrupted_checkpoint", "Checkpoint write interrupted. Review recovery evidence."],
  ["evidence_changed", "Evidence changed since the saved checkpoint."],
  ["pending_approval", "Approval pending"],
  ["pending_decision", "Decision pending"],
  ["unverified_landing", "Check the landing before retrying."],
  ["unknown_source_revision", "Source revision unknown"],
  ["checks_unconfirmed", "Checks unconfirmed"],
  ["unknown_deployment_base", "Deployed revision unknown"],
]);

function revision(value?: string | null) {
  return typeof value === "string" && !/^0+$/.test(value) && /^(?:[a-f0-9]{40}|[a-f0-9]{64})$/i.test(value) ? value : null;
}

function option(n: number | null) {
  return n && Number.isSafeInteger(n) && n > 0 ? n : null;
}

// Build display text only from known fields. Never turn a proposal into an
// answer, a local commit into a deployment, or an unknown outcome into success.
export function describeEvidence(id: string, evidence: ThreadEvidence) {
  const { current, thread_id, blockers } = evidence;
  if (thread_id !== id || typeof current?.held !== "boolean" || !Number.isSafeInteger(current.observed_ms))
    throw new Error("Could not verify this conversation’s checkpoint.");
  const lines: string[] = [];
  const targetIssue = blockers.includes("origin_mismatch")
    ? "The GitHub repository has changed. Verify the checkout’s origin before continuing."
    : blockers.includes("origin_unverified")
      ? "Pons couldn’t verify the GitHub repository. Check that the original checkout is available."
      : null;
  if (targetIssue) lines.push(targetIssue);
  const source = targetIssue ? null : revision(current.source_revision);
  const saved = revision(evidence.saved_revision);
  const showSaved = (targetIssue || blockers.includes("evidence_changed")) && saved
    && source?.toLowerCase() !== saved.toLowerCase();
  // Extend colliding prefixes just enough to distinguish two verified IDs.
  let width = 12;
  if (showSaved && source && saved) {
    while (width < Math.max(source.length, saved.length)
      && source.slice(0, width).toLowerCase() === saved.slice(0, width).toLowerCase()) width++;
  }
  if (source) lines.push("Checkout " + source.slice(0, width));
  if (showSaved && saved) lines.push("Last saved checkpoint · " + saved.slice(0, width));
  if (evidence.worker_mode !== undefined && !targetIssue) {
    if (evidence.worker_mode === "Ask" || evidence.worker_mode === "Auto") {
      lines.push(evidence.worker_mode === "Ask"
        ? "Worker permissions · Ask applies when either this chat or the project requires it."
        : "Worker permissions · Auto is the maximum, even with Full access.");
      lines.push("You approve each delegation. Provider approval rules still apply.");
    } else {
      lines.push("Worker permissions could not be verified.");
    }
  }
  for (const d of current.decisions) {
    if (!option(d.id)) throw new Error("Invalid decision number.");
    const proposal = option(d.recommended_option);
    const selected = option(d.selected_option);
    let result = "Answer unavailable";
    if (d.state === "answered") {
      if (d.custom_answer) result = "Custom answer";
      else if (selected) result = "Selected option " + selected;
    } else if (d.state === "open") result = "Awaiting answer";
    else if (d.state === "dismissed") result = "Dismissed";
    else if (d.state === "withdrawn") result = "Withdrawn";
    lines.push("Decision " + d.id + " · " + result + (proposal ? " · Suggested option " + proposal : ""));
  }
  if (current.landing_history_truncated) lines.push("Earlier landings omitted");
  for (const { outcome } of current.landing_receipts ?? []) {
    const commit = revision(outcome.commit_id);
    lines.push(outcome.status === "recorded_locally" && commit
      ? "Landed locally · " + commit.slice(0, 12) : "Landing unverified");
  }
  for (const b of blockers) {
    if (targetIssue && ["origin_mismatch", "origin_unverified", "unknown_source_revision", "evidence_changed"].includes(b)) continue;
    if (b !== "owner_hold") lines.push(reasons.get(b) ?? "Unrecognized blocker");
  }
  const save = evidence.observe_cursor;
  const observe = current.held && !targetIssue && evidence.release_cursor == null &&
    typeof save === "string" && /^[0-9a-f]{64}$/.test(save) ? save : null;
  const cursor = evidence.release_cursor;
  const reviewBlocked = !!targetIssue || blockers.includes("interrupted_checkpoint") || blockers.includes("evidence_changed");
  const release = current.held && save == null && !reviewBlocked && typeof cursor === "string" && /^[0-9a-f]{64}$/.test(cursor) ? cursor : null;
  return { held: current.held, at: current.observed_ms, lines, release, observe, targetIssue };
}
