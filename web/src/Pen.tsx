/**
 * Passing a docket's pen from this Mac to the other (fleet phase 6,
 * docs/fleet.md): a person's action. The hub refuses while agents here
 * work the docket, naming them; then you're asked, by name, whether to
 * hand it anyway (what they write after is counted, not kept).
 */
import { useState } from "react";
import { post, type ApiError } from "./api";
import { macName } from "./fleet";
import { useHub } from "./live";
import { Kbd, Modal, useToast } from "./ui";

type Given = { to?: string; seq?: number; agents_here?: string[]; kept?: string | null };

function said(id: string, to: string, r: Given): string {
  const kept = r.kept ? `; your worktree here is kept as it was (${r.kept})` : "";
  return `${id}'s pen went to ${macName(r.to ?? to)}: it writes ${id} now${kept}`;
}

/** Hand `id`'s pen to `to`. Refused for agents at work here: asks you first, naming them. */
export function useHandPen() {
  const hub = useHub();
  const toast = useToast();
  return (id: string, to: string, done?: () => void) =>
    post<Given>(`/api/dockets/${encodeURIComponent(id)}/pen`, { action: "give", to }).then(
      (r) => {
        toast(said(id, to, r));
        done?.();
        hub.reload();
      },
      (e: ApiError) => {
        const agents = (e.body as { agents?: unknown } | undefined)?.agents;
        if (e.status === 409 && Array.isArray(agents) && agents.length)
          return hub.setDialog({ kind: "pen", id, to, agents: agents.filter((a): a is string => typeof a === "string") });
        toast(e.message, "error");
      },
    );
}

/** Agents at work on a docket here: hand its pen anyway? */
export function PenDialog({ id, to, agents, onClose }: { id: string; to: string; agents: string[]; onClose: () => void }) {
  const hub = useHub();
  const toast = useToast();
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const mac = macName(to);
  const give = () => {
    if (busy) return;
    setBusy(true);
    post<Given>(`/api/dockets/${encodeURIComponent(id)}/pen`, { action: "give", to, force: true }).then(
      (r) => {
        toast(said(id, to, r));
        hub.reload();
        onClose();
      },
      (e: Error) => (setBusy(false), setErr(e.message)),
    );
  };
  const one = agents.length === 1;
  return (
    <Modal onClose={onClose} className="ask-modal">
      <div className="nd-head">
        <span>
          Hand {id} to {mac}?
        </span>
      </div>
      <div className="ask-pad">
        <p>
          {one ? "An agent is" : `${agents.length} agents are`} at work on {id} here:
        </p>
        <ul className="pen-agents">
          {agents.map((a) => (
            <li key={a}>
              <code>{a}</code>
            </li>
          ))}
        </ul>
        <p className="muted small">
          Once the pen leaves, nothing {one ? "it writes" : "they write"} on {id} is kept: {one ? "it's" : "they're"} told first, and what {one ? "it writes" : "they write"} after is counted as
          skipped. Stop {one ? "it" : "them"} first to keep {one ? "its" : "their"} work on the record.
        </p>
      </div>
      {err && <div className="set-err ask-pad">{err}</div>}
      <div className="nd-foot">
        <span className="spacer" />
        <button className="btn" onClick={onClose}>
          Cancel
        </button>
        <button className="btn btn-primary" autoFocus disabled={busy} onClick={give}>
          {busy ? "Handing…" : `Hand to ${mac} anyway`} <Kbd>↩</Kbd>
        </button>
      </div>
    </Modal>
  );
}
