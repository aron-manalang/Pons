import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api } from "../api";
import { peerCatalog, peerMessages, projectLabel, replyOnPeer, startPairedChat, type Destination } from "../pairedChat";
import type { Conversation } from "../threadRules";

export function PairedChat({ target, name, project, close }: {
  target: Destination; name: string; project: string; close: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const live = useRef(false);
  const dismiss = () => { live.current = false; close(); };
  const [text, edit] = useState("");
  const [busy, wait] = useState(false);
  const [error, fail] = useState("");
  const [rows, list] = useState<Conversation[]>();
  const [revision, refresh] = useState(0);
  const [selected, select] = useState<string>();
  const [messages, show] = useState<ReturnType<typeof peerMessages>>();
  const {machine, path} = target;
  useLayoutEffect(() => {
    const el = dialog.current!;
    live.current = true;
    el.showModal();
    return () => { live.current = false; el.close(); };
  }, []);

  useEffect(() => {
    let cancelled = false;
    let timer: number;
    const read = async () => {
      try {
        const catalog = peerCatalog(await api.pairedChat(machine, {op:"list"}), path);
        if (cancelled) return;
        list(catalog);
        if (selected) {
          const row = catalog.find(r => r.thread_id === selected);
          if (!row) throw new Error("Missing conversation");
          const view = await api.pairedChat(machine, {op:"open", thread_id:selected});
          if (cancelled) return;
          show(peerMessages(view, path, selected));
          if (row.running || row.blocked) timer = window.setTimeout(read, row.running ? 1200 : 5000);
        }
      } catch {
        if (!cancelled) { list(undefined); show(undefined); fail("Could not verify the conversation. Reopen chats on this computer."); }
      }
    };
    void read();
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [machine, path, selected, revision]);

  const start = async () => {
    if (busy || !text.trim()) return;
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
  const current = rows?.find(r => r.thread_id === selected);
  return <dialog className="paired-chat" ref={dialog} aria-label="Chats on paired computer"
    onCancel={e => { e.preventDefault(); dismiss(); }}>
    <div className="row"><strong className="grow">{name}</strong>
      <button type="button" className="btn ghost small" onClick={dismiss}>Close</button></div>
    <bdi dir="ltr" className="muted">{path}</bdi>
    {error && <div role="alert">{error}</div>}
    {selected ? <>
      <button className="btn ghost small" onClick={() => { select(undefined); show(undefined); fail(""); }}>Back to chats</button>
      <h3>{current?.title}</h3>
      {messages?.map(m => <p key={m.seq}><strong>{m.kind === "user" ? "You" : "Assistant"}</strong><br />{m.text}</p>)}
      <div role="status" className="muted">{current?.blocked ? "Waiting for input" : current?.running ? "Working…" : "Recent messages"}</div>
      {current && !current.archived && !current.held && !current.blocked &&
        <FollowUp key={current.thread_id} target={target} row={current} name={name} sent={() => refresh(n => n + 1)} />}
      {(current?.held || current?.blocked) && <div className="muted">Review holds and requests on {name}.</div>}
    </> : <>
      <p>Start a separate chat on {name}. Only the project and the brief below will be sent.</p>
      {projectLabel(project) && <strong>Work on {project.trim()}</strong>}
      {projectLabel(project) ? <>
        <textarea aria-label="Brief for paired computer" rows={4} disabled={busy} value={text}
          placeholder="What should this computer work on?" onChange={e => edit(e.target.value)} />
        <button className="btn" disabled={!rows || busy || !text.trim()} onClick={() => void start()}>
          {busy ? "Starting…" : "Start on " + name}
        </button>
      </> : <p>Compare again using just the project name or owner/repository to start work.</p>}
      <h3>Recent chats</h3>
      {rows?.length === 0 && <div className="muted">No chats here yet.</div>}
      {rows?.map(row => <button key={row.thread_id} className="btn ghost small" disabled={busy}
        onClick={() => { fail(""); select(row.thread_id); }}>
        {row.title}{row.archived ? " · Archived" : ""}</button>)}
    </>}
  </dialog>;
}

function FollowUp({target, row, name, sent}: {
  target: Destination; row: Conversation; name: string; sent: () => void;
}) {
  const [draft, edit] = useState("");
  const [busy, wait] = useState(false);
  const [error, fail] = useState(false);
  const live = useRef(false);
  useLayoutEffect(() => {
    live.current = true;
    return () => { live.current = false; };
  }, []);
  const send = async () => {
    if (busy || !draft.trim()) return;
    wait(true);
    fail(false);
    try {
      const id = await replyOnPeer(target, row, draft,
        selector => api.peerCheckoutProbe(target.machine, selector),
        op => api.pairedChat(target.machine, op), () => live.current);
      if (id && live.current) { edit(""); sent(); }
    } catch {
      if (live.current) fail(true);
    } finally {
      if (live.current) wait(false);
    }
  };
  return <>
    <textarea aria-label="Follow-up on paired computer" rows={3} value={draft} disabled={busy}
      placeholder={`Reply on ${name}`} onChange={e => edit(e.target.value)} />
    {error && <div role="alert">Delivery unconfirmed. Check the conversation or retry the same message.</div>}
    <button type="button" className="btn" disabled={busy || !draft.trim()} onClick={() => void send()}>
      {busy ? "Sending…" : "Send to " + name}
    </button>
  </>;
}
