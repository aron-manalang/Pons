import { CheckoutComparison } from "./CheckoutComparison";
import { workerReadWindow } from "../../../../packages/pons-client/src/workerNotice.ts";
import { separateCheckout } from "../../../../packages/pons-client/src/newBrief.ts";
import { archiveLabel, earlierWork } from "../../../../packages/pons-client/src/earlierWork.ts";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Go, Route } from "../App";
import { api, errorText, GENERAL_CHAT, type RepoEntry } from "../api";
import { PlusIcon } from "../icons";
import { matchesSearch } from "../sidebarAdd";
import { acknowledge, conversationReads, requestKey, submitWithCheckout, type Conversation } from "../threadRules";
import { confirmDialog, ErrorBox, repoLabels } from "../ui";
import { ChatPanel, type ChatSource } from "./ChatPanel";
import { previewTurn, threadPolling, threadTimings } from "../threadPolling";
import { TopBar } from "./LaneView";


export function NewChat({ created, route }: { created: (thread: Conversation) => void; route: Route | null }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const current = useRef(route);
  current.current = route;
  const create = async () => {
    setBusy(true);
    setError(null);
    try {
      const request_id = await requestKey("new", "");
      const result = await api.thread({ op: "create", request_id });
      acknowledge("new", request_id);
      if (current.current === route) created(result);
    } catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  };
  return (
    <div className="thread-new">
      <button type="button" data-tour="new-chat" className="side-item repo-row" disabled={busy} onClick={create}>
        <span className="side-icon"><PlusIcon /></span>New Chat
      </button>
      <ErrorBox error={error} />
    </div>
  );
}

export function ConversationRows({ labels, threads, route, query, go }: {
  labels: ReadonlyMap<string, string>; threads: Conversation[]; query: string; route: Route | null; go: Go;
}) {
  useLayoutEffect(() => conversationReads.baseline(threads), [threads]);
  const matches = threads.filter((t) => matchesSearch(t.title, query));
  const row = (t: Conversation) => {
    const active = (route?.kind === "thread" && route.id === t.thread_id)
      || (route?.kind === "repo" && route.tab === "chat" && route.repo === t.legacy_route)
      || (route?.kind === "general" && route.chat === GENERAL_CHAT && t.legacy_route === GENERAL_CHAT);
    const label = labels.get(t.thread_id);
    const work = earlierWork(t);
    const unread = !active && conversationReads.unread(t);
    const select = () => {
      if (t.legacy_route === GENERAL_CHAT) go({ kind: "general", chat: GENERAL_CHAT });
      else if (t.legacy_route) go({ kind: "repo", repo: t.legacy_route, tab: "chat" });
      else go({ kind: "thread", id: t.thread_id });
    };
    return (
      <button type="button" key={t.thread_id} className={`side-item ${active ? "active" : ""}`} onClick={select} title={label ? t.title + " · " + label : t.title} aria-current={active ? "page" : undefined}>
        <span className="grow">{t.title}</span>
        {label && <span className="meta">{label}</span>}
        {work && <span className="meta">{work}</span>}
        {t.held && <span className="meta" title="New operations on hold">On hold</span>}
        {t.blocked && <span className="meta" title="Waiting for you">Waiting</span>}
        {t.running && <span className="dot acc pulse" title="Running" />}
        {unread && <span className="dot acc" role="img" aria-label="Unread" title="Unread" />}
      </button>
    );
  };
  if (!matches.length) return null;
  const archived = matches.filter((t) => t.archived);
  return (
    <div className="thread-list">
      <div className="side-sub small-text muted">Recents</div>
      {matches.filter((t) => !t.archived).map(row)}
      {archived.length > 0 && <details><summary className="side-sub small-text muted">{archiveLabel(archived)}</summary>{archived.map(row)}</details>}
    </div>
  );
}

function OperationDetails({ displayTitle, thread, reload }: { displayTitle: string; thread: Conversation; reload: () => Promise<void> }) {
  const [report, setReport] = useState<Awaited<ReturnType<typeof api.threadEvidence>>>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);
  useLayoutEffect(() => {
    alive.current = true;
    return () => { alive.current = false; };
  }, []);
  const [saved, setSaved] = useState(false);
  const inspect = async (op: "checkpoint" | "hold" | "release_reviewed" | "observe_reviewed") => {
    if (busy) return;
    setBusy(true);
    try {
      if (op === "hold" && !(await confirmDialog(
        "Place new operations in “" + displayTitle + "” on hold? Active processes continue. Only the owner can release the hold.",
        "Place hold",
      ))) return;
      const cursor = op === "observe_reviewed" ? report?.observe : report?.release;
      if (op === "observe_reviewed" && (!cursor || !(await confirmDialog(
        "Save the current evidence for “" + displayTitle + "”? Pons keeps the previous checkpoint and any interrupted write. The hold stays in place and no work resumes.",
        "Save checkpoint",
      )))) return;
      if (op === "release_reviewed" && (!cursor || !(await confirmDialog(
        "Release the hold in “" + displayTitle + "”? This allows new requests. No work resumes automatically and pending approvals stay unanswered.",
        "Release hold",
      )))) return;
      if (!alive.current) return;
      setError(null);
      setSaved(false);
      setReport(undefined);
      const next = await api.threadEvidence(thread.thread_id,
        op === "release_reviewed" || op === "observe_reviewed" ? { op, cursor: cursor! } : { op });
      if (!alive.current) return;
      if (op === "observe_reviewed") {
        if (!next.held) throw new Error("Hold changed");
        setSaved(true);
        setReport(await api.threadEvidence(thread.thread_id, { op: "checkpoint" }));
      } else setReport(next);
    } catch {
      setError("Could not verify the checkpoint. Refresh to check the current hold.");
    } finally {
      setBusy(false);
      if (op !== "checkpoint" && alive.current) void reload();
    }
  };
  return (
    <details className="small-text" onToggle={(e) => { if (e.currentTarget.open) void inspect("checkpoint"); }}>
      <summary>{thread.held ? "Operations on hold" : thread.held === null ? "Hold status unknown" : "Operation details"}</summary>
      <div style={{ maxHeight: "24vh", overflowY: "auto" }} aria-live="polite">
        {report && thread.held !== report.held && <div>Hold status differs from the chat list. Refresh to check.</div>}
        {report && <>
          <strong>{report.held ? "On hold" : "No owner hold"}</strong>
          <span className="muted"> · Checked {new Date(report.at).toLocaleString()}</span>
          {report.lines.map((line, i) => <div key={i}>{line}</div>)}
        </>}
        {saved && <div>Checkpoint saved. No work resumed.</div>}
        {report?.held && !report.release && !report.observe && !report.targetIssue && <div>Review changed or incomplete evidence with the owner’s checkpoint tools before releasing.</div>}
        <ErrorBox error={error} />
        <div className="row">
          <button type="button" className="btn small ghost" disabled={busy} onClick={() => inspect("checkpoint")}>Refresh evidence</button>
          {report?.observe && thread.held &&
            <button type="button" className="btn small" disabled={busy} onClick={() => inspect("observe_reviewed")}>Save checkpoint</button>}
          {report?.release && thread.held &&
            <button type="button" className="btn small" disabled={busy} onClick={() => inspect("release_reviewed")}>Release hold</button>}
          {report && !report.held && !thread.held &&
            <button type="button" className="btn small" disabled={busy} onClick={() => inspect("hold")}>Hold new operations</button>}
        </div>
      </div>
    </details>
  );
}

export function ConversationView({ label, thread, repos, reload, go }: {
  label?: string;
  thread: Conversation; repos: RepoEntry[]; reload: () => Promise<void>; go: Go;
}) {
  const id = thread.thread_id;
  const displayTitle = label ? thread.title + " · " + label : thread.title;
  const labels = useMemo(() => repoLabels(repos), [repos]);
  const [choosing, setChoosing] = useState(false);
  const [editing, setEditing] = useState(false);
  const [name, setName] = useState(thread.title);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const alive = useRef(true);
  useLayoutEffect(() => {
    alive.current = true;
    return () => { alive.current = false; };
  }, []);
  const source = useMemo<ChatSource>(() => {
    const poll = threadPolling();
    const workerRead = workerReadWindow();
    let pendingResult = false;
    const timings = threadTimings();
    let active = !!thread.running;
    const read = async (since?: number) => {
      const next = await api.threadOpen(id, since);
      if (next.thread.thread_id !== id) throw new Error("Unexpected conversation. Reopen the chat.");
      if (alive.current) timings.received(next.log.entries, previewTurn(next.log.status));
      pendingResult = workerRead(next.log.status);
      active = next.log.status.running || next.log.status.queued > 0;
      return next.log;
    };
    return {
      thread: { id, reviewing: poll.reviewing, answered: () => {
        if (!alive.current) return;
        poll.wake();
        void reload();
      } },
      committed: timings.committed,
      open: () => read(),
      log: async ({ since }) => {
        await poll.wait(active, pendingResult);
        if (!alive.current) throw new Error("Conversation closed");
        return read(since);
      },
      send: async (message, _extras, checkout) => {
        const started = performance.now();
        const request_id = await requestKey(id, message);
        // The daemon resolves intent against the current authorized registry
        // in the same operation as send, including retries and handoffs.
        const receipt = await submitWithCheckout(id, request_id, message, checkout.active,
          repo => api.threadSend({ op: "send", request_id, thread_id: id, message, ...(repo && { repo }) }),
          api.repos, checkout.choose, api.originChoices);
        if (!receipt) return false;
        timings.acknowledged(receipt.message_id, started);
        acknowledge(id, request_id);
        active = true;
        poll.wake();
        void reload();
      },
      canClearQueue: false,
      stop: async () => {
        const status = await api.threadStop(id);
        poll.wake();
        void reload();
        return status;
      },
    };
  }, [id, reload]);
  const alternatives = repos.filter(r => r.path !== thread.repo);
  const changeCheckout = async (path: string) => {
    setBusy(true);
    setError(null);
    try {
      const scope = "checkout:" + id;
      const request = await requestKey(scope, path);
      if (!alive.current) return;
      const next = await separateCheckout(thread, path, alternatives, request,
        (request_id, options) => api.thread({ op: "create", request_id, ...options }));
      acknowledge(scope, request);
      if (alive.current) go({ kind: "thread", id: next });
    } catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  };
  const update = async (op: "rename" | "archive" | "restore" | "connect", repo?: string) => {
    if (op === "archive" && !(await confirmDialog(
      "Move this chat to Archived? Running and queued work continues. Restore the chat to send another message.", "Archive",
    ))) return;
    setBusy(true);
    setError(null);
    try {
      await api.thread(op === "connect" ? { op, repo: repo!, thread_id: id }
        : op === "rename" ? { op, title: name, thread_id: id } : { op, thread_id: id });
      setEditing(false);
      await reload();
    } catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  };
  useEffect(() => { if (!editing) setName(thread.title); }, [thread.title, editing]);
  return (
    <>
      <TopBar title={displayTitle} tip={displayTitle}>
        <button type="button" className="btn ghost small" onClick={() => setEditing(!editing)}>Rename</button>
        <button type="button" className="btn ghost small" disabled={busy}
          onClick={() => update(thread.archived ? "restore" : "archive")}>{thread.archived ? "Restore" : "Archive"}</button>
      </TopBar>
      <div className="thread-actions chat-column">
        {!thread.archived && <CheckoutComparison source={id} go={go} repos={repos} />}
        <OperationDetails displayTitle={displayTitle} key={id} thread={thread} reload={reload} />
        {thread.origin === "discord" && (
          <details className="muted small-text">
            <summary>Started in Discord · Private replies</summary>
            Discord requests can use this conversation’s history. Only replies to those requests go back to you in Discord.
            Messages you send here stay in Pons.
          </details>
        )}
        {editing && (
          <form className="row" onSubmit={(e) => { e.preventDefault(); void update("rename"); }}>
            <input className="grow" aria-label="Chat title" autoFocus value={name} onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => { if (e.key === "Escape") setEditing(false); }} />
            <button type="submit" className="btn small" disabled={busy || !name.trim()}>Save</button>
            <button type="button" className="btn ghost small" onClick={() => setEditing(false)}>Cancel</button>
          </form>
        )}
        {!thread.archived && !thread.repo && repos.length > 0 && (
          <select aria-label="Connect repository" value="" disabled={busy} onChange={(e) => void update("connect", e.target.value)}>
            <option value="" disabled>Connect repository</option>
            {repos.map((r) => <option key={r.path} value={r.path}>{r.name} · {r.path}</option>)}
          </select>
        )}
        {thread.repo && (
          <div className="row muted small-text">
            <span className="ellipsis" title={thread.repo}>{labels.get(thread.repo) ?? thread.repo}</span>
            <span>Review worker requests here. Manage workers in Activity.</span>
            {!thread.archived && alternatives.length > 0 &&
              <button type="button" className="btn ghost small" aria-expanded={choosing} disabled={busy}
                onClick={() => setChoosing(!choosing)}>{choosing ? "Cancel" : "Use another repository"}</button>}
          </div>
        )}
        {choosing && thread.repo && !thread.archived && alternatives.length > 0 && <>
          <span className="muted small-text">Choose a repository to open a blank chat. Messages, drafts and running work stay here.</span>
          <select aria-label="Repository for a separate chat" value="" disabled={busy}
            onChange={e => void changeCheckout(e.target.value)}>
            <option value="" disabled>Choose repository</option>
            {alternatives.map(r => <option key={r.path} value={r.path}>{r.name} · {r.path}</option>)}
          </select>
        </>}
        <ErrorBox error={error} />
      </div>
      <div className="content">
        <ChatPanel kind="thread" workerThread={thread.repo ? id : undefined} repo={`@thread:${id}`} reloadKey={id} draftKey={`thread:${id}`} source={source}
          go={go} noun="this chat" historyHint="Showing recent messages."
          readOnly={() => thread.archived ? "Restore this chat to continue." : null}
          empty={<div className="chat-empty"><h3>What would you like to work on?</h3></div>} />
      </div>
    </>
  );
}
