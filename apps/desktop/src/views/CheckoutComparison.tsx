import { useLayoutEffect, useRef, useState } from "react";
import type { Go } from "../App";
import { api, machineUp, type Machine, type RepoEntry } from "../api";
import { listsProjects, useMachines } from "../machines";
import { activityRoute, compareCheckouts, type CheckoutReport } from "../checkoutCompare";

export function CheckoutComparison({ go, repos }: { go: Go; repos: RepoEntry[] }) {
  const peers = (useMachines() ?? []).filter(listsProjects);
  const [open, setOpen] = useState(false);
  const [selected, select] = useState("");
  if (!peers.length) return null;
  const peer = peers.find(m => m.id === selected) ?? (!selected ? peers[0] : undefined);
  return <details className="checkout-comparison small-text" onToggle={e => setOpen(e.currentTarget.open)}>
    <summary>Compare repositories across computers</summary>
    <label>Compare this computer with{" "}
      <select value={peer?.id ?? ""} onChange={e => select(e.target.value)}>
        {!peer && <option disabled value="">Choose a computer</option>}
        {peers.map(m => <option key={m.id} value={m.id}>
          {m.name}{peers.some(p => p.id !== m.id && p.name === m.name) ? " · " + m.id : ""}
        </option>)}
      </select>
    </label>
    {open && peer && (machineUp(peer)
      ? <Compare key={peer.id} peer={peer} repos={repos} go={go} />
      : <p role="status">{peer.name} is offline or connecting. No comparison available.</p>)}
  </details>;
}

function Compare({ peer, repos, go }: { peer: Machine; repos: RepoEntry[]; go: Go }) {
  const [project, edit] = useState("");
  const [result, show] = useState<Awaited<ReturnType<typeof compareCheckouts>>>();
  const [busy, wait] = useState(false);
  const [error, fail] = useState("");
  const generation = useRef(0);
  useLayoutEffect(() => () => { generation.current++; }, []);
  const currentRepos = useRef({peer, repos});
  useLayoutEffect(() => { currentRepos.current = {peer, repos}; }, [peer, repos]);
  const readPeer = (selector: string) => api.peerCheckoutProbe(peer.id, selector);
  const run = async (action: (active: () => boolean) => Promise<void>) => {
    const id = ++generation.current;
    const active = () => generation.current === id;
    fail("");
    wait(true);
    try { await action(active); }
    catch { if (active()) fail("Could not verify this checkout. Check the project name and compare again."); }
    finally { if (active()) wait(false); }
  };
  const group = (machine: Machine | null, report: CheckoutReport | null) => {
    const known = new Set((machine?.repos ?? repos).map(r => r.path));
    const paths = report?.paths.filter(p => known.has(p)) ?? [];
    return <section>
      <strong>{machine?.name ?? "This computer"}</strong>
      {!report ? <div>Could not check this computer.</div> : <>
        {!report.paths.length && !report.unavailable && <div>No matching repository</div>}
        {(report.unavailable > 0 || paths.length !== report.paths.length) &&
          <div>Some checkouts could not be verified.</div>}
        {paths.map(path => <button type="button" key={path} className="btn ghost small" disabled={busy}
          onClick={() => void run(async active => {
            const repo = await activityRoute(machine?.id ?? null, report, path,
              machine ? readPeer : api.recheckCheckout, active);
            if (!repo || !active()) return;
            const latest = currentRepos.current;
            const entries = machine ? latest.peer.repos : latest.repos;
            if (!entries.some(r => r.path === path)) throw new Error("Checkout removed");
            go({ kind: "repo", repo, tab: "activity" });
          })}>View activity · <bdi dir="ltr">{path}</bdi></button>)}
      </>}
    </section>;
  };
  return <>
    <form className="row" onSubmit={e => {
      e.preventDefault();
      if (busy || !project.trim()) return;
      show(undefined);
      void run(async active => {
        const next = await compareCheckouts(project, api.localCheckoutProbe, readPeer, active);
        if (active()) show(next);
      });
    }}>
      <input aria-label="Project name or GitHub repository" placeholder="Project or owner/repo" value={project}
        onChange={e => { generation.current++; wait(false); edit(e.target.value); show(undefined); fail(""); }} />
      <button className="btn small" disabled={busy || !project.trim()}>{busy ? "Checking…" : "Compare"}</button>
    </form>
    <div className="muted">Only a project fingerprint goes to {peer.name}. Viewing activity keeps this chat on this computer.</div>
    {error && <div role="alert">{error}</div>}
    {result && <div aria-live="polite">{group(null, result.here)}{group(peer, result.there)}</div>}
  </>;
}
