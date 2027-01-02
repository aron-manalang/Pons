// Decisions (L116): questions a chat leaves for the owner without stopping.
// They come with the chat's status; the owner answers with a click (or their
// own words), which is sent to that chat as their message, or dismisses them.
// Shown by the chat's composer (ChatDecisions) and, for every chat, on the
// Decisions page. The questions are the agent's: always plain text.
// The page and its sidebar row also have what blocks work, approvals and
// waiting questions (L119): WaitingList's, answered its way, never decisions.

import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { api, errorText, type ChatStatus, type Decision } from "../api";
import type { Conversation } from "../threadRules";
import type { Go } from "../App";
import { chatRead, decisionClosed, decisionKey, newestDecision, NO_DECISIONS, type ChatDecisionsState, type DecisionsByChat } from "../decisionRules";
import { askDecision, inboxDecisions, decisionBinding, draftKey, readQuestion, saveQuestion } from "../decisionFollowUp";
import { DecisionIcon, FoldIcon } from "../icons";
import { isGeneral } from "../machineRoute";
import { confirmDialog, Empty, ErrorBox, usePoll } from "../ui";
import { justMoved, moved, useWaiting, waitingCount } from "../waiting";
import { decisionsCount } from "../waitingRules";
import { TopBar } from "./LaneView";
import { WaitingList } from "./WaitingList";

/** Told after a decision is answered or dismissed: the decision as the reply
 * gave it (with its `rev`), and the chat's status when answered. */
type OnDone = (decision: Decision, status: ChatStatus | null) => void;

// When the last one left the list. The next one moves up under the pointer, so
// a double click's second half must not answer it too.
let lastDone = 0;

function DecisionItem({ repo, decision: d, onDone, onAsked, focus, threadId }: {
  threadId?: string;
  repo: string; decision: Decision; onDone: OnDone; onAsked?: () => void; focus?: { id: number };
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const key = draftKey(repo, d);
  const [other, setOther] = useState(() => readQuestion(key));
  const field = useRef<HTMLInputElement>(null);
  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);
  useLayoutEffect(() => {
    if (focus?.id !== d.id || !field.current) return;
    // A closed disclosure cannot receive focus. Open only this card's panel.
    const panel = field.current.closest<HTMLDetailsElement>("details.thread-decisions");
    if (panel) panel.open = true;
    field.current.focus();
  }, [focus, d.id]);
  const edit = (value: string) => {
    setOther(value);
    saveQuestion(key, value);
  };
  const ask = async (shortcut = false) => {
    if (busy || (!shortcut && !other.trim())) return;
    setBusy(true);
    setError(null);
    try {
      await askDecision(repo, d, shortcut ? "ELI5" : other, threadId === undefined
        ? api.decisionAnswer : (_, __, choice) => api.threadDecision(threadId, d, choice));
      if (!active.current) return;
      if (!shortcut) edit("");
      onAsked?.();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };
  const act = async (f: () => Promise<{ decision: Decision; status: ChatStatus | null }>) => {
    if (busy || Date.now() - lastDone < 500 || justMoved()) return;
    setBusy(true);
    setError(null);
    try {
      const { decision, status } = await f();
      if (readQuestion(key) === other) saveQuestion(key, "");
      lastDone = Date.now();
      // An older host's reply may lack what's needed to key it.
      onDone({ ...d, ...decision, id: d.id, created_at: d.created_at }, status);
    } catch (err) {
      setError(errorText(err));
      setBusy(false);
    }
  };
  const answer = (choice: { option: string } | { text: string }) =>
    void act(() => threadId === undefined
      ? api.decisionAnswer(repo, d.id, { ...choice, expected_rev: d.rev ?? 0 })
      : api.threadDecision(threadId, d, { ...choice, expected_rev: d.rev ?? 0 }));
  const dismiss = () => void act(async () => threadId === undefined
    ? { decision: await api.decisionDismiss(repo, d.id), status: null }
    : api.threadDecision(threadId, d, "dismiss"));
  // Keep the same numbering as the explanation in the owning chat.
  return (
    <div className="decision" role="group" aria-label={d.question}>
      <div className="row decision-head">
        <span className="grow decision-question selectable">{threadId && `Decision ${d.id} · `}{d.question}</span>
        <button type="button" className="btn ghost small" disabled={busy} title="Close it without answering; nothing is sent"
          onClick={dismiss}>Dismiss</button>
      </div>
      {d.context && <div className="decision-context small-text muted selectable">{d.context}</div>}
      {d.options.map((o, i) => {
        const recommended = o.label === d.recommended;
        return (
          <button key={o.label} type="button" className={`decision-option ${recommended ? "recommended" : ""}`} disabled={busy}
            title="Send this answer to the chat" onClick={() => answer({ option: o.label })}>
            <span className="decision-label">{i + 1}. {o.label}</span>
            {o.description && <span className="muted small-text">{o.description}</span>}
            {recommended && <span className="decision-mark small-text">Recommended{d.reason ? `: ${d.reason}` : ""}</span>}
          </button>
        );
      })}
      <form className="decision-follow-up" onSubmit={(e) => { e.preventDefault(); void ask(); }}>
        <div className="row">
          <input ref={field} className="chat-question-other grow" placeholder="Ask about these choices…"
            aria-label={`Follow-up question: ${d.question}`} value={other} disabled={busy} onChange={(e) => edit(e.target.value)} />
          <button type="submit" className="btn small" disabled={busy || !other.trim()}>Ask in chat</button>
        </div>
        <div className="row">
          <button type="button" className="btn ghost small" disabled={busy} onClick={() => void ask(true)}>Explain simply</button>
          <span className="grow" />
          {other.trim() && <button type="button" className="btn ghost small" disabled={busy}
            onClick={() => answer({ text: other.trim() })}>Submit as my answer</button>}
        </div>
      </form>
      <ErrorBox error={error} />
    </div>
  );
}

// A project can have the same numeric decision ID. Keep this view separate
// from project actions even when an older host omits the binding.
export function ThreadDecisions({ decisions, thread, onDone, focus }: {
  focus?: { id: number };
  decisions: Decision[]; thread: { id: string; answered(): void; reviewing(open: boolean): void }; onDone: OnDone;
}) {
  const panel = useRef<HTMLDetailsElement>(null);
  const pending = decisions.filter(d => d.state === "open");
  const latest = newestDecision(pending);
  const hasCards = !!latest;
  useEffect(() => () => thread.reviewing(false), [thread, hasCards]);
  if (!latest) return null;
  return (
    <details ref={panel} className="decisions thread-decisions"
      onToggle={event => thread.reviewing(event.currentTarget.open)}>
      <summary className="decisions-toggle small-text">
        <span className="decisions-count">Decisions · {pending.length}</span>
        <span className="decisions-preview">— {latest.question}</span>
      </summary>
      <div className="decisions-panel selectable">
        {pending.map(d => decisionBinding(thread.id, d) ? (
          <DecisionItem key={d.thread_decision!.receipt} repo={`@thread:${thread.id}`} threadId={thread.id}
            decision={d} focus={focus} onDone={onDone} onAsked={() => {
              if (panel.current) panel.current.open = false;
              thread.answered();
            }} />
        ) : (
          <section className="decision" key={decisionKey(d)} aria-label={`Decision ${d.id}`}>
            <span className="small-text muted">Read only. Answers and dismissals are unavailable in this chat.</span>
            <strong className="decision-question">Decision {d.id} · {d.question}</strong>
            {d.context && <div className="decision-context small-text muted">{d.context}</div>}
            <ol>
              {d.options.map(o => (
                <li key={o.label}>
                  <span className="decision-label">{o.label}</span>
                  {o.description && <div className="muted small-text">{o.description}</div>}
                  {o.label === d.recommended && (
                    <div className="decision-mark small-text">Recommended{d.reason && ` — ${d.reason}`}</div>
                  )}
                </li>
              ))}
            </ol>
          </section>
        ))}
      </div>
    </details>
  );
}

/** By the composer: "Decisions · N" and, while closed, the newest question.
 * It opens the chat's open ones. */
export function ChatDecisions({ repo, decisions, onDone, focus }: {
  repo: string; decisions: Decision[]; onDone: OnDone; focus?: { id: number };
}) {
  const [open, setOpen] = useState(false);
  const id = useId();
  const latest = newestDecision(decisions);
  const none = !latest;
  useLayoutEffect(() => { if (focus) setOpen(true); }, [focus]);
  useEffect(() => { if (none) setOpen(false); }, [none]);
  // The General chat's waiting approvals are above this: it moves them.
  useLayoutEffect(moved, [decisions.map((d) => d.id).join()]); // eslint-disable-line react-hooks/exhaustive-deps
  if (!latest) return null;
  return (
    <div className="decisions" onKeyDown={(e) => { if (e.key === "Escape") setOpen(false); }}>
      {open && (
        <div id={id} className="decisions-panel">
          {decisions.map((d) => <DecisionItem key={`${decisionKey(d)}:${d.rev ?? 0}`} repo={repo} decision={d} onDone={onDone} focus={focus} onAsked={() => setOpen(false)} />)}
        </div>
      )}
      <button type="button" className="decisions-toggle small-text" aria-expanded={open} aria-controls={id}
        title="Questions the chat left for you; answer when you like" onClick={() => setOpen(!open)}>
        <FoldIcon folded={!open} size={12} />
        <span className="decisions-count">Decisions · {decisions.length}</span>
        {!open && <span className="decisions-preview">— {latest.question}</span>}
      </button>
    </div>
  );
}

/** Every chat's open decisions, keyed by repo (or General's). Each
 * sidebar row polls its own chat and reports here, so one project failing
 * leaves the others alone. */
export function useDecisions() {
  const [{ byChat }, set] = useState(NO_DECISIONS);
  const report = useCallback((repo: string, state: ChatDecisionsState | null) => set((all) => chatRead(all, repo, state)), []);
  const close = useCallback((repo: string, d: Decision) => set((all) => decisionClosed(all, repo, d)), []);
  return { byChat, report, close };
}

/** Nothing to report: the chat's computer is away (L117), so its decisions can't be answered. */
export const NO_CHAT = { data: null, error: null };

/** Report a sidebar row's chat (see useDecisions); it keeps the last ones read when a poll fails. */
export function useReportDecisions(
  repo: string, chat: { data: ChatStatus | null; error: string | null },
  report: (repo: string, state: ChatDecisionsState | null) => void,
) {
  useEffect(() => {
    report(repo, { decisions: chat.data?.decisions ?? [], error: chat.error, rev: chat.data?.decisions_rev });
  }, [repo, chat.data, chat.error, report]);
  useEffect(() => () => report(repo, null), [repo, report]);
}

/** A chat listed on the page, in sidebar order. */
export interface DecisionChat {
  repo: string;
  name: string;
}

/** The Inbox remains reachable when all decisions have been handled. */
export function DecisionsRow({ open, active, go, blocked, conflict }: { blocked: number; conflict: boolean; open: number; active: boolean; go: Go }) {
  const waiting = waitingCount(useWaiting()) + blocked;
  const count = decisionsCount(waiting, open);
  return (
    <button className={`side-item repo-row decisions-row ${active ? "active" : ""}`} onClick={() => go({ kind: "decisions" })}
      title={[waiting && `${waiting} blocking work until you answer`, open && `${open} open decision${open === 1 ? "" : "s"}`].filter(Boolean).join(", ")}>
      <span className="side-icon faint"><DecisionIcon /></span>
      <span className="grow">Inbox</span>
      {conflict && <span className="meta waiting-mark" title="Conflicting chat records">Check chats</span>}
      <span className={`meta ${waiting ? "waiting-mark" : ""}`}>{count || ""}</span>
    </button>
  );
}

const OUTCOME: Record<string, string> = { dismissed: "Dismissed", withdrawn: "Withdrawn by the chat" };

function CatalogConflict({ reload }: { reload: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);
  const review = async () => {
    setBusy(true);
    setNotice("");
    try {
      const { copies, chats, cursor } = await api.previewRepair();
      if (!active.current) return;
      if (!copies || !chats || !cursor) {
        setNotice("No identical copies can be combined safely. The records need manual review.");
        return;
      }
      const summary = `Remove ${copies} duplicate ${copies === 1 ? "entry" : "entries"} for ${chats} ${chats === 1 ? "chat" : "chats"}? One identical record per chat will remain. This can make pending work visible again. History, messages and permissions stay in place.`;
      if (!await confirmDialog(summary, "Combine copies") || !active.current) return;
      await api.applyRepair(cursor);
      await reload();
      if (active.current) setNotice("Identical copies combined. Other conflicts may still need review.");
    } catch (error) {
      if (active.current) setNotice(errorText(error));
      await reload();
    } finally {
      if (active.current) setBusy(false);
    }
  };
  return (
    <div className="banner acc">
      <div className="grow" role="status">
        Some chats are hidden because their records conflict on this Mac. Their history is saved.
        {notice && <div>{notice}</div>}
      </div>
      <button type="button" className="btn small" disabled={busy} onClick={review}>Review copies</button>
    </div>
  );
}

function InboxCards({ row, open, done }: {
  row: Conversation; open: () => void; done: () => void;
}) {
  const cards = usePoll(() => inboxDecisions(row, api.threadOpen), [row.thread_id, row.repo], 5000);
  if (cards.error) return <ErrorBox error={cards.error} />;
  if (cards.loading) return <div role="status">Checking decisions…</div>;
  if (!cards.data?.length) return <div className="muted small-text">Open the chat to review other requests.</div>;
  return <div className="decisions-panel">
    {cards.data.map(card => (
      <DecisionItem key={card.thread_decision!.receipt} repo={`@thread:${row.thread_id}`}
        threadId={row.thread_id} decision={card} onAsked={open} onDone={done} />
    ))}
  </div>;
}

/** The Decisions page: what waits for the owner, then every chat's open decisions. */
export function DecisionsPage({ labels, chats, byChat, onDone, go, blocked, conflict, catalogUnavailable, reloadCatalog }: {
  labels: ReadonlyMap<string, string>;
  reloadCatalog: () => Promise<void>;
  blocked: Conversation[];
  conflict: boolean;
  catalogUnavailable: boolean;
  chats: DecisionChat[];
  byChat: DecisionsByChat;
  onDone: (repo: string, decision: Decision) => void;
  go: Go;
}) {
  const [review, setReview] = useState<string>();
  const open = chats.filter((c) => byChat[c.repo]?.decisions.length);
  const waiting = useWaiting();
  // Either poll can fail to read a project.
  const failed = chats.flatMap((c) => {
    const error = byChat[c.repo]?.error ?? waiting.failed.find((p) => p.repo === c.repo)?.error;
    return error ? [{ ...c, error }] : [];
  });
  const openChat = (repo: string) => go(isGeneral(repo) ? { kind: "general", chat: repo } : { kind: "repo", repo, tab: "chat" });
  return (
    <>
      <TopBar title="Inbox" tip="Everything that needs your answer" />
      <div className="content">
        <div className="page decisions-page">
          {conflict && <CatalogConflict reload={reloadCatalog} />}
          {blocked.length > 0 && (
            <section>
              <h3>Chats waiting for you</h3>
              {blocked.map(t => {
                const label = labels.get(t.thread_id);
                const open = () => go({ kind: "thread", id: t.thread_id });
                const available = !catalogUnavailable && t.has_decisions === true && !t.archived &&
                  t.held === false && t.legacy_route == null && Number.isSafeInteger(t.last_seq);
                const expanded = available && review === t.thread_id;
                return <div className="inbox-thread" key={JSON.stringify([t.thread_id, t.repo])}>
                  <div className="row">
                    <span className="grow">{label ? t.title + " · " + label : t.title}</span>
                    {t.archived && <span className="muted small-text">Archived</span>}
                    {available && <button type="button" className="btn small" aria-expanded={expanded}
                      onClick={() => setReview(expanded ? undefined : t.thread_id)}>
                      {expanded ? "Hide decisions" : "Review decisions"}
                    </button>}
                    <button type="button" className="btn ghost small" onClick={open}>Open chat</button>
                  </div>
                  {expanded && <InboxCards row={t} open={open} done={() => {
                    setReview(current => current === t.thread_id ? undefined : current);
                    void reloadCatalog();
                  }} />}
                </div>;
              })}
            </section>
          )}
          <WaitingList go={go} page />
          {waitingCount(waiting) > 0 && open.length > 0 && (
            <div className="decisions-rest small-text muted"><b>Decisions</b> · nothing waits for these</div>
          )}
          {!conflict && !catalogUnavailable && !blocked.length && !failed.length && !open.length && !waitingCount(waiting) && (
            <Empty title="Nothing to decide">
              <p>Approvals and questions from your chats and agents show up here.</p>
            </Empty>
          )}
          {open.map((c) => (
            <section key={c.repo}>
              <div className="row">
                <h3 className="grow">{c.name}</h3>
                <button type="button" className="btn ghost small" onClick={() => openChat(c.repo)}>Open chat</button>
              </div>
              {byChat[c.repo].decisions.map((d) => (
                <DecisionItem key={`${decisionKey(d)}:${d.rev ?? 0}`} repo={c.repo} decision={d} onAsked={() => openChat(c.repo)} onDone={(done) => onDone(c.repo, done)} />
              ))}
            </section>
          ))}
          {failed.length > 0 && (
            <div className="faint small-text" title={failed.map((c) => `${c.name}: ${c.error}`).join("\n")}>
              Couldn't check {failed.map((c) => c.name).join(", ")}
            </div>
          )}
          <Recent chats={chats} changed={chats.map((c) => (byChat[c.repo]?.decisions ?? []).map((d) => `${c.repo}/${decisionKey(d)}`).join()).join("|")} />
        </div>
      </div>
    </>
  );
}

/** The latest closed ones, folded until asked for. While unfolded, read
 * again whenever the open ones change (`changed`), wherever they were decided. */
function Recent({ chats, changed }: { chats: DecisionChat[]; changed: string }) {
  const [rows, setRows] = useState<(Decision & { repo: string; chat: string })[] | null>(null);
  const [unfolded, setUnfolded] = useState(false);
  const sources = JSON.stringify(chats);
  useEffect(() => {
    if (!unfolded) return;
    let cancelled = false;
    const load = async () => {
      const current: DecisionChat[] = JSON.parse(sources);
      const lists = await Promise.all(current.map(async (c) => {
        const all = await api.decisions(c.repo, true).catch(() => []);
        return all.filter((d) => d.state !== "open").map((d) => ({ ...d, repo: c.repo, chat: c.name }));
      }));
      if (!cancelled) setRows(lists.flat().sort((a, b) => (b.closed_at ?? 0) - (a.closed_at ?? 0)).slice(0, 20));
    };
    void load();
    return () => { cancelled = true; };
  }, [unfolded, changed, sources]);
  return (
    <details className="decisions-recent" onToggle={(e) => setUnfolded(e.currentTarget.open)}>
      <summary className="faint small-text">Recently decided</summary>
      {rows?.length === 0 && <div className="faint small-text">Nothing yet.</div>}
      {rows?.map((d) => (
        <div key={`${d.repo}/${d.id}`} className="small-text muted selectable">
          <span className="faint">{d.chat} · </span>{d.question}{" "}
          <span className="decision-label">{d.answer ?? OUTCOME[d.state] ?? d.state}</span>
        </div>
      ))}
    </details>
  );
}
