import { useState } from "react";
import type { Change } from "./follow";
import { useClock, useData } from "./live";
import { since } from "./RunViews";
import { attemptShort, kindWords, runHref, seenNote, slotsWords, workerSeen, workerTone, type WorkerView } from "./runs";

// The workers runs go to (docs/fleet-v2.md §9.2, `wh workers`): on one Mac,
// its own. It sits in Settings beside Runtimes, where the app keeps the
// terminals agents run in: a worker is where those runs go. M2's invite,
// drain and revoke come here too.

/** A worker's live attempts change with its runs: their `run` events, and the stream reopening. */
const followRuns = (c: Change) => c.runs.size > 0;

/** How often a worker's view is read when nothing happens: its observation ages (unreachable past 30 s). */
const EVERY = 30_000;

export function WorkersSection() {
  useClock();
  const { data, error } = useData<{ workers: WorkerView[] }>("/api/v1/workers", followRuns, { every: EVERY });
  const [open, setOpen] = useState<string | null>(null);
  const workers = data?.workers ?? [];
  return (
    <section className="set-section" id="set-workers">
      <div className="set-head">
        <h2>Workers</h2>
      </div>
      <p className="set-lead">Where runs go: each worker drives its own Rex. On one Mac, it's this Mac's own.</p>
      {error && !data ? (
        <div className="set-err">{error}</div>
      ) : !data ? (
        <p className="muted small">Reading the workers…</p>
      ) : workers.length === 0 ? (
        <p className="muted small">No workers yet: this hub's own starts when it does.</p>
      ) : (
        <ul className="worker-list">
          {workers.map((w) => (
            <WorkerRow key={w.worker} w={w} open={open === w.worker} onToggle={() => setOpen(open === w.worker ? null : w.worker)} />
          ))}
        </ul>
      )}
    </section>
  );
}

function WorkerRow({ w, open, onToggle }: { w: WorkerView; open: boolean; onToggle: () => void }) {
  const live = w.attempts.length;
  return (
    <li className={`worker-row${open ? " open" : ""}`}>
      <button className="worker-line" onClick={onToggle} aria-expanded={open}>
        <span className="worker-top">
          <span className="worker-label">{w.label}</span>
          <span className={`run-chip run-${workerTone(w)}`}>{w.state}</span>
          <span className="spacer" />
          <span className="run-when">{live} live</span>
        </span>
        <span className="run-why">
          {kindWords(w.kind)} · seen: {workerSeen(w)}
          {w.observation.quality === "unreachable" && w.last_seen_at ? `, last heard ${since(w.last_seen_at)}` : ""} · {slotsWords(w)}
        </span>
      </button>
      {open && <WorkerDetail id={w.worker} />}
    </li>
  );
}

/** One worker's view: what it runs on, when it was last heard, and its live attempts, each linking to its run. */
function WorkerDetail({ id }: { id: string }) {
  const { data: w, error } = useData<WorkerView>(`/api/v1/workers/${encodeURIComponent(id)}`, followRuns, { every: EVERY });
  if (!w) return <div className="worker-detail muted small">{error ?? "Reading…"}</div>;
  const caps = w.capabilities;
  const runtimes = (caps?.runtimes ?? []).map((r) => [r.kind, r.version].filter(Boolean).join(" ")).join(", ");
  return (
    <div className="worker-detail">
      <dl className="run-facts">
        <dt>kind</dt>
        <dd>
          {w.kind}
          {w.grant?.trust ? ` · trust ${w.grant.trust}` : ""}
        </dd>
        {caps && (
          <>
            <dt>runs on</dt>
            <dd>{[caps.os, runtimes, (caps.agents ?? []).join(", ")].filter(Boolean).join(" · ")}</dd>
          </>
        )}
        <dt>heard</dt>
        <dd>{w.last_seen_at ? since(w.last_seen_at) : w.observation.quality === "current" ? "just now" : "never"}</dd>
        <dt>worker</dt>
        <dd className="mono-s">{w.worker}</dd>
      </dl>
      {(w.live ?? []).length === 0 ? (
        <p className="muted small">Nothing runs on it now.</p>
      ) : (
        <ul className="worker-attempts">
          {(w.live ?? []).map((a) => {
            const seen = seenNote(a);
            return (
              <li key={a.alias}>
                <a className="worker-attempt" href={runHref(a.alias)}>
                  <span className="run-alias">{a.alias.split("/")[0]}</span>
                  <span>{attemptShort(a)}</span>
                  <span className={`run-phase run-phase-${a.phase}`}>{a.phase.replace(/_/g, " ")}</span>
                  {a.binding?.block && <span className="mono-s muted">{a.binding.block}</span>}
                  {seen && <span className="muted small">seen: {seen}</span>}
                </a>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
