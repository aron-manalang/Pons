import { decisionNotice } from "../decisionFollowUp";
import { workerNotice } from "../../../../packages/pons-client/src/workerNotice.ts";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { activityRoute } from "../checkoutCompare";
import { api, onEvent, type MachineEvent } from "../api";
import { peerWorkers, peerRows, type PeerRow, peerWindow, peerMessages, projectLabel, replyOnPeer, startPairedChat, type Destination, type PeerDecision } from "../pairedChat";

export function PairedChat({ target, name, project, close, online }: {
  online: boolean;
  target: Destination; name: string; project: string; close: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const live = useRef(false);
  const dismiss = () => { live.current = false; close(); };
  const [text, edit] = useState("");
  const [busy, wait] = useState(false);
  const [error, fail] = useState("");
  const [rows, list] = useState<PeerRow[]>();
  const [revision, refresh] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  const [selected, select] = useState<string>();
  const [messages, show] = useState<ReturnType<typeof peerMessages>>();
  const [cards, setCards] = useState<PeerDecision[]>([]);
  const [resultSeq, setResultSeq] = useState(0);
  const {machine, path} = target;
  useLayoutEffect(() => {
    const el = dialog.current!;
    live.current = true;
    el.showModal();
    return () => { live.current = false; el.close(); };
  }, []);

  const feed = useRef<ReturnType<typeof peerWindow> | undefined>(undefined);
  const [stale, markStale] = useState(false);
  const [latest, update] = useState<PeerRow & { preview?: string }>();
  const unavailable = stale || !online;
  const recheck = useRef(false);
  const { report } = target;

  useEffect(() => {
    if (!online) { recheck.current = true; markStale(true); return; }
    let cancelled = false;
    let timer: number;
    let reading = false;
    let notified = false;
    let catalog: PeerRow[] = [];
    let nextCatalog = 0;
    // Reopen after a send attempt or reconnect, even if no entries changed.
    let refreshGuard = true;
    // Give a newly acknowledged reply two early reads. Worker-only
    // polling and steady streams keep their existing cadence.
    let earlyReads = 0;
    let paused = false;
    if (!selected) feed.current = undefined;
    else if (!feed.current?.matches(machine, path, selected)) feed.current = peerWindow(machine, path, selected);
    const windowForChat = feed.current;
    const read = async () => {
      reading = true;
      notified = false;
      try {
        if (recheck.current) {
          const route = await activityRoute(machine, report, path,
            selector => api.peerCheckoutProbe(machine, selector), () => !cancelled);
          if (cancelled) return;
          if (!route) throw new Error("Missing checkout");
          recheck.current = false;
        }
        const checkCatalog = performance.now() >= nextCatalog;
        if (checkCatalog) {
          const value = await api.pairedChat(machine, {op:"list"});
          if (cancelled) return;
          catalog = peerRows(value, path);
          nextCatalog = performance.now() + 5000;
          list(catalog);
        }
        if (selected && windowForChat) {
          const row = catalog.find(r => r.thread_id === selected);
          if (!row) throw new Error("Missing conversation");
          // An idle catalog with the same last sequence needs no transcript read.
          const unchanged = !refreshGuard && !(paused && row.held === false && !row.archived) &&
            checkCatalog && !windowForChat.needsStatus(row) && !windowForChat.waiting() && !row.running && row.last_seq !== undefined &&
            row.last_seq === windowForChat.cursor();
          let current = row;
          let preview: string | undefined;
          if (!unchanged) {
            const value = await api.pairedChat(machine, windowForChat.operation());
            if (cancelled) return;
            const next = windowForChat.append(value);
            preview = next.preview;
            setCards(next.cards);
            setResultSeq(next.resultSeq);
            show(next.messages);
            current = {...row, running:next.running, archived:next.archived,
              // Older peers only report holds in the catalog. Null means unknown.
              held:next.held === undefined ? row.held : next.held, blocked:row.blocked || next.blocked};
          }
          paused = current.held !== false || current.archived;
          refreshGuard = false;
          setRefreshing(false);
          update({...current, preview, sendCursor: paused ? undefined : windowForChat.sendCursor()});
          const fast = (current.running || windowForChat.waiting()) && !current.blocked;
          if (!fast) nextCatalog = 0;
          // An event during the request needs at most one follow-up, and
          // none if this response already included the committed result.
          const starting = current.running && fast && !paused && !preview && earlyReads < 2;
          const delay = notified && windowForChat.behind() ? 0 :
            starting ? [75, 140][earlyReads++] : fast ? 400 : 5000;
          if (!starting) earlyReads = 2;
          timer = window.setTimeout(read, delay);
        }
        markStale(false);
      } catch {
        if (cancelled) return;
        nextCatalog = 0;
        refreshGuard = true;
        recheck.current = true;
        markStale(true);
        timer = window.setTimeout(read, 2500);
      } finally {
        reading = false;
      }
    };
    const stop = windowForChat && onEvent<MachineEvent>("pons://machine-event", event => {
      if (cancelled || recheck.current || !windowForChat.wake(event)) return;
      if (reading) { notified = true; return; }
      window.clearTimeout(timer);
      timer = window.setTimeout(read, 0);
    });
    void read();
    return () => { cancelled = true; stop?.(); window.clearTimeout(timer); };
  }, [machine, path, selected, revision, online, report]);

  const start = async () => {
    if (busy || unavailable || !text.trim()) return;
    wait(true);
    fail("");
    try {
      const child = await startPairedChat(target, project, text,
        selector => api.peerCheckoutProbe(machine, selector),
        op => api.pairedChat(machine, op), () => live.current);
      if (!child || !live.current) return;
      edit("");
      select(child.thread_id);
    } catch {
      if (live.current) fail("Could not confirm delivery. Check recent chats here or retry the same brief.");
    } finally {
      if (live.current) wait(false);
    }
  };
  const current = selected && latest?.thread_id === selected ? latest : undefined;
  return <dialog className="paired-chat" ref={dialog} aria-label="Chats on paired computer"
    onCancel={e => { e.preventDefault(); dismiss(); }}>
    <div className="row"><strong className="grow">{name}</strong>
      <button type="button" className="btn ghost small" onClick={dismiss}>Close</button></div>
    <bdi dir="ltr" className="muted">{path}</bdi>
    {error && <div role="alert">{error}</div>}
    {unavailable && <div role="status">Waiting to reconnect to {name}. Sending is paused.</div>}
    {selected ? <>
      <button className="btn ghost small" onClick={() => { select(undefined); update(undefined); show(undefined); setCards([]); fail(""); }}>Back to chats</button>
      <h3>{!unavailable && current?.displayTitle}</h3>
      {current && <PeerWorkers paused={unavailable} key={JSON.stringify([machine, path, selected])}
        machine={machine} path={path} thread={selected} resultSeq={resultSeq} />}
      {!unavailable && current && !current.held && cards.map(card => (
        <details className="peer-decision selectable" key={card.id} data-decision={card.id}>
          <summary>Decision {card.id} · {card.question}</summary>
          <div className="muted small-text">Read only · Answer on {name}</div>
          {card.context && <p>{card.context}</p>}
          <ol>{card.options.map((option, index) => (
            <li key={index}><strong>{option.label}</strong>{option.description && <> — {option.description}</>}</li>
          ))}</ol>
          {card.recommended && <p>Recommended: <strong>{card.recommended}</strong>{card.reason && <> — {card.reason}</>}</p>}
        </details>
      ))}
      {!unavailable && messages?.map(m => {
        if (m.kind === "decision") {
          const note = decisionNotice(m.text);
          const target = note && current && !current.held &&
            cards.find(card => card.id === note.id && card.created_at <= m.ts);
          return note && <p key={m.seq} className="decision-explanation">
            <strong>Decision {note.id} · {note.heading}</strong>
            {target && <button type="button" className="btn small ghost" onClick={() => {
              const panel = dialog.current?.querySelector<HTMLDetailsElement>(`details[data-decision="${target.id}"]`);
              if (!panel) return;
              panel.open = true;
              panel.querySelector("summary")?.focus();
              panel.scrollIntoView({block:"nearest"});
            }}>View decision {target.id}</button>}
            <br />{note.text}
          </p>;
        }
        if (m.kind === "notice") {
          const result = workerNotice(m.text);
          return result && <div key={m.seq} className="chat-worker-result">
            <strong>{result.heading}</strong>
            {result.body && <div>{result.body}</div>}
          </div>;
        }
        return <p key={m.seq}><strong>{m.kind === "user" ? "You" : "Assistant"}</strong><br />{m.text}</p>;
      })}
      {!unavailable && !refreshing && current?.preview &&
        <p className="peer-preview"><strong>Assistant</strong><br />{current.preview}</p>}
      {!unavailable && <div role="status" className="muted">{current?.blocked ? "Waiting for input" : current?.running ? "Working…" : "Recent messages"}</div>}
      {current &&
        <FollowUp paused={unavailable || refreshing || !current.sendCursor || current.archived || current.held !== false || !!current.blocked} key={current.thread_id} target={target} row={current} name={name} reload={() => { setRefreshing(true); refresh(n => n + 1); }} />}
      {current && !unavailable && !current.archived && current.held === false && !current.sendCursor &&
        <div role="status">This computer couldn’t verify that replies are allowed. Open the chat on {name} to reply.</div>}
      {current && typeof current.held !== "boolean" && <div role="status">Could not verify holds on {name}. Sending is paused.</div>}
      {(current?.held === true || current?.blocked) && <div className="muted">Review holds and requests on {name}.</div>}
    </> : <>
      <p>Start a separate chat on {name}. Only the project and the brief below will be sent.</p>
      {projectLabel(project) && <strong>Work on {project.trim()}</strong>}
      {projectLabel(project) ? <>
        <textarea aria-label="Brief for paired computer" rows={4} disabled={busy} value={text}
          placeholder="What should this computer work on?" onChange={e => edit(e.target.value)} />
        <button className="btn" disabled={unavailable || !rows || busy || !text.trim()} onClick={() => void start()}>
          {busy ? "Starting…" : "Start on " + name}
        </button>
      </> : <p>Compare again using just the project name or owner/repository to start work.</p>}
      <h3>Recent chats</h3>
      {rows?.length === 0 && <div className="muted">No chats here yet.</div>}
      {!unavailable && rows?.map(row => <button key={row.thread_id} className="btn ghost small" disabled={busy}
        onClick={() => { fail(""); select(row.thread_id); }}>
        {row.displayTitle}{row.archived ? " · Archived" : ""}</button>)}
    </>}
  </dialog>;
}

function PeerWorkers({ machine, path, thread, resultSeq, paused }: {
  paused: boolean;
  machine: string; path: string; thread: string; resultSeq: number;
}) {
  const [request, refresh] = useState(0);
  const [reply, setReply] = useState<{
    request: number; resultSeq: number;
    view?: { data: Awaited<ReturnType<typeof peerWorkers>>; time: string };
  }>();
  useEffect(() => {
    // Keep the user’s request across reconnects, never the old response.
    if (paused) { setReply(undefined); return; }
    if (!request) return;
    let cancelled = false;
    const check = async () => {
      try {
        const value = await api.pairedChat(machine, { op: "snapshot", thread_id: thread });
        const data = await peerWorkers(value, path, thread, resultSeq);
        if (!cancelled) setReply({ request, resultSeq, view: { data, time: new Date().toLocaleTimeString() } });
      } catch {
        if (!cancelled) setReply({ request, resultSeq });
      }
    };
    void check();
    return () => { cancelled = true; };
  }, [machine, path, thread, resultSeq, request, paused]);

  if (paused) return null;

  const current = reply?.request === request && reply.resultSeq === resultSeq ? reply : undefined;
  const busy = request > 0 && !current;
  const view = current?.view;
  return <section aria-label="Worker status">
    <button type="button" className="btn ghost small" disabled={busy} onClick={() => refresh(n => n + 1)}>
      {busy ? "Checking workers…" : view ? "Refresh workers" : "Check workers"}
    </button>
    <div role="status">
      {current && !view && "Worker status unavailable. Try again."}
      {view && <>
        <span className="muted">Checked at {view.time}</span>
        {view.data.partial && <div>Some worker details are unavailable.</div>}
        {!view.data.partial && !view.data.rows.length && <div>No workers reported.</div>}
        {view.data.rows.map(({ lane, status }, i) =>
          <div key={i}><bdi>{lane}</bdi> · {status}</div>)}
      </>}
    </div>
  </section>;
}

function FollowUp({target, row, name, reload, paused}: {
  paused: boolean;
  target: Destination; row: PeerRow; name: string; reload: () => void;
}) {
  const [draft, edit] = useState("");
  const [busy, wait] = useState(false);
  const [error, fail] = useState(false);
  const live = useRef(false);
  useLayoutEffect(() => {
    live.current = true;
    return () => { live.current = false; };
  }, []);
  const allowed = useRef(!paused);
  useLayoutEffect(() => { allowed.current = !paused; }, [paused]);
  const send = async () => {
    if (paused || busy || !draft.trim()) return;
    wait(true);
    fail(false);
    try {
      const id = await replyOnPeer(target, row, draft,
        selector => api.peerCheckoutProbe(target.machine, selector),
        op => api.pairedChat(target.machine, op), () => live.current && allowed.current);
      if (id && live.current) { edit(""); reload(); }
    } catch {
      if (live.current) { fail(true); reload(); }
    } finally {
      if (live.current) wait(false);
    }
  };
  return <>
    <textarea aria-label="Follow-up on paired computer" rows={3} value={draft} disabled={busy}
      placeholder={`Reply on ${name}`} onChange={e => edit(e.target.value)} />
    {error && <div role="alert">Delivery unconfirmed. Check the conversation or retry the same message.</div>}
    <button type="button" className="btn" disabled={paused || busy || !draft.trim()} onClick={() => void send()}>
      {busy ? "Sending…" : "Send to " + name}
    </button>
  </>;
}
