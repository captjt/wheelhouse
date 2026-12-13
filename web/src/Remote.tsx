import { useRef, useState } from "react";
import { promptWords, sendAnswer, Taps, type Answered, type Choice, type PromptAsk } from "./bindings";
import { useHub } from "./live";
import { fetchV1, since } from "./book";
import { useToast } from "./ui";

// A run's agent on another Mac (docs/fleet-v2.md §9.2's binding rows, M2-D):
// its permission prompt answered from here, by its binding, once per tap.

// ---- a remote prompt, answered ------------------------------------------------

/**
 * A remote agent's permission prompt, with Approve and Deny. Each tap is
 * one nonce: a double tap sends once, and Check again (after an answer
 * that didn't settle) sends that tap again, so the hub answers with its
 * first word and the key is never pressed twice. Each result is said as
 * the hub said it. `row`: the Inbox's compact form, inside its link.
 */
export function PromptCard({ p, row }: { p: PromptAsk; row?: boolean }) {
  const hub = useHub();
  const toast = useToast();
  const taps = useRef(new Taps());
  const [busy, setBusy] = useState<Choice | null>(null);
  // What the last tap came to, and on which prompt: the card lives across a prompt that changes.
  const [said, setSaid] = useState<{ choice: Choice; a: Answered; digest: string } | null>(null);
  const press = async (choice: Choice, again = false) => {
    const nonce = again ? taps.current.again(p, choice) : taps.current.tap(p, choice);
    if (!nonce) return;
    setBusy(choice);
    try {
      const a = await sendAnswer(fetchV1, p, choice, nonce);
      setSaid({ choice, a, digest: p.prompt.digest });
      // Said in a toast too: the item may leave as the pane's prompt goes.
      if (a.result === "confirmed") toast(a.headline, a.cleared ? undefined : "error");
      if (a.result === "uncertain") toast(`${a.headline} Look at ${p.alias}'s pane on ${p.worker}.`, "error");
      // Its item goes once the hub says so. A stale one waits for Look again,
      // so what changed is read before the new prompt takes its place.
      if (a.result !== "uncertain" && a.result !== "stale") hub.reload();
    } finally {
      taps.current.done();
      setBusy(null);
    }
  };
  const stop = (e: React.MouseEvent) => {
    // Inside the Inbox's row link: a button never opens the docket too.
    e.preventDefault();
    e.stopPropagation();
  };
  // A tap on an earlier prompt: only a stale one is still worth saying, above the prompt now.
  const changed = !!said && said.digest !== p.prompt.digest && said.a.result === "stale";
  const now = said && said.digest === p.prompt.digest ? said : null;
  const settled = now && (now.a.result === "confirmed" || now.a.result === "unavailable");
  const tone = !now ? "" : now.a.result === "confirmed" ? " ok" : now.a.result === "uncertain" || now.a.result === "stale" ? " warn" : " bad";
  const El = row ? "span" : "div";
  return (
    <El className={`prompt-card${row ? " prompt-row" : ""}`}>
      {!row && (
        <El className="prompt-head">
          <strong>
            {p.alias} on {p.worker} asks
          </strong>
          {p.at && <span className="muted small"> · {since(p.at)}</span>}
        </El>
      )}
      {changed && (
        <El className="prompt-said warn" role="status">
          <strong>It changed since you tapped.</strong> <span>This is the prompt now: nothing was sent for the last one.</span>
        </El>
      )}
      <El className="prompt-words">{promptWords(p)}</El>
      {now && (
        <El className={`prompt-said${tone}`} role={now.a.result === "confirmed" ? "status" : "alert"}>
          <strong>{now.a.headline}</strong>
          {now.a.detail && <span> {now.a.detail}</span>}
        </El>
      )}
      {!settled && (
        <El className="prompt-actions">
          {now?.a.result === "stale" ? (
            <button
              type="button"
              className="btn btn-small btn-primary"
              onClick={(e) => {
                stop(e);
                hub.reload();
              }}
            >
              Look again
            </button>
          ) : now?.a.result === "uncertain" ? (
            <button
              type="button"
              className="btn btn-small btn-primary"
              disabled={!!busy}
              onClick={(e) => {
                stop(e);
                void press(now.choice, true);
              }}
            >
              {busy ? "Checking…" : "Check again"}
            </button>
          ) : (
            (["approve", "deny"] as const).map((c) => (
              <button
                key={c}
                type="button"
                className={`btn btn-small${c === "approve" ? " btn-primary" : ""}`}
                disabled={!!busy}
                onClick={(e) => {
                  stop(e);
                  void press(c);
                }}
              >
                {busy === c ? (c === "approve" ? "Approving…" : "Denying…") : c === "approve" ? "Approve" : "Deny"}
              </button>
            ))
          )}
        </El>
      )}
    </El>
  );
}
