import { useLayoutEffect, useRef, useState } from "react";
import { matchesBrowserFrame, matchesBrowserReview, type BrowserAction, type BrowserControl } from "../browserReview";
import "../approvals.css";

export function BrowserReviewCard({ control, repo, conversation }: {
  control: BrowserControl; repo: string; conversation: string;
}) {
  if (!matchesBrowserReview(control, repo, conversation)) return null;
  const { revision, approved } = control.card;
  return <Review key={JSON.stringify([repo, conversation, revision, approved, control.card.origin, control.card.actor, control.card.run])} control={control} />;
}

function Review({ control }: { control: BrowserControl }) {
  const { actor, run, origin, approved, revision } = control.card;
  const pending = useRef<BrowserAction | null>(null);
  const [active, setActive] = useState<BrowserAction | null>(null);
  // Review is keyed by the full card identity. Keep the opted-in snapshot
  // across equivalent refreshes, but revoke it when the owner source changes.
  const [shown, setShown] = useState<BrowserControl | null>(null);
  if (shown && shown.preview !== control.preview) setShown(null);
  const show = shown !== null && shown.preview === control.preview;
  const busy = active !== null;
  const [uncertain, setUncertain] = useState(false);
  async function act(action: BrowserAction) {
    if (pending.current && (action !== "take_over" || pending.current === "take_over")) return;
    setShown(null);
    pending.current = action;
    setActive(action);
    try {
      await control.act(revision, action);
      // Keep this instance locked until the owner source changes the card.
    } catch {
      if (pending.current !== action) return;
      pending.current = null;
      setActive(null);
      setUncertain(true);
    }
  }
  return (
    <section className="chat-approval browser-review" aria-label="Browser access" aria-busy={busy}>
      <strong role="status">{uncertain ? "Browser access unconfirmed" :
        approved ? "Browser access active" : "Allow access to this site?"}</strong>
      <bdi className="browser-origin" dir="ltr">{origin}</bdi>
      <div className="browser-run">Requested by <bdi>{actor}</bdi> · Run <bdi>{run}</bdi></div>
      {uncertain ? <div role="alert">Check the latest request or take over to stop access.</div> :
        <div>Access covers page text on this site for this run. Form input and screenshots stay under your control.</div>}
      <div className="chat-approval-actions">
        {!approved && !uncertain && <>
          <button className="btn primary" type="button" disabled={busy} onClick={() => void act("allow")}>Allow for this run</button>
          <button className="btn" type="button" disabled={busy} onClick={() => void act("deny")}>Deny</button>
        </>}
        {approved && control.preview && !uncertain && !busy &&
          <button className="btn" type="button" aria-expanded={show} onClick={() => setShown(show ? null : control)}>
            {show ? "Hide preview" : "Show preview"}
          </button>}
        <button className={approved || uncertain ? "btn primary" : "btn"} type="button" disabled={active === "take_over"}
          onClick={() => void act("take_over")}>Take over</button>
      </div>
      {show && approved && control.preview && !busy && !uncertain &&
        <Preview control={shown} />}
    </section>
  );
}

function Preview({ control }: { control: BrowserControl }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const paused = useRef(false);
  const [status, setStatus] = useState("Loading preview…");
  useLayoutEffect(() => {
    if (paused.current) return;
    const node = canvas.current!;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    function stop() {
      controller.abort();
      window.clearTimeout(timer);
      node.width = 0;
      node.hidden = true;
    }
    function pause() {
      paused.current = true;
      stop();
      setStatus("Preview paused. Hide and reopen to refresh.");
    }
    async function update() {
      if (signal.aborted) return;
      if (document.hidden) return pause();
      const start = performance.now();
      timer = window.setTimeout(pause, 2000);
      try {
        const frame = await control.preview!(control.card.revision, signal);
        if (signal.aborted) return;
        if (document.hidden || performance.now() - start >= 2000 || !matchesBrowserFrame(control, frame)) return pause();
        const context = node.getContext("2d");
        if (!context) return pause();
        node.width = frame.width;
        node.height = frame.height;
        context.putImageData(new ImageData(frame.rgba, frame.width, frame.height), 0, 0);
        node.hidden = false;
        setStatus("Live preview · View only");
        window.clearTimeout(timer);
        timer = window.setTimeout(update, 500);
      } catch {
        if (!signal.aborted) pause();
      }
    }
    const visibility = () => { if (document.hidden) pause(); };
    document.addEventListener("visibilitychange", visibility);
    window.addEventListener("pagehide", pause);
    setStatus("Loading preview…");
    void update();
    return () => {
      stop();
      document.removeEventListener("visibilitychange", visibility);
      window.removeEventListener("pagehide", pause);
    };
  }, [control]);
  return <div className="browser-preview">
    <span role="status">{status}</span>
    <canvas ref={canvas} hidden aria-label="Browser preview" role="img" />
  </div>;
}
