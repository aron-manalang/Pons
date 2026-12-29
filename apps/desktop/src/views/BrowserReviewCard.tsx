import { useRef, useState } from "react";
import { matchesBrowserReview, type BrowserAction, type BrowserControl } from "../browserReview";
import "../approvals.css";

export function BrowserReviewCard({ control, repo, conversation }: {
  control: BrowserControl; repo: string; conversation: string;
}) {
  if (!matchesBrowserReview(control, repo, conversation)) return null;
  const { revision, approved } = control.card;
  return <Review key={JSON.stringify([repo, conversation, revision, approved])} control={control} />;
}

function Review({ control }: { control: BrowserControl }) {
  const { actor, run, origin, approved, revision } = control.card;
  const pending = useRef<BrowserAction | null>(null);
  const [active, setActive] = useState<BrowserAction | null>(null);
  const busy = active !== null;
  const [uncertain, setUncertain] = useState(false);
  async function act(action: BrowserAction) {
    if (pending.current && (action !== "take_over" || pending.current === "take_over")) return;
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
        <button className={approved || uncertain ? "btn primary" : "btn"} type="button" disabled={active === "take_over"}
          onClick={() => void act("take_over")}>Take over</button>
      </div>
    </section>
  );
}
