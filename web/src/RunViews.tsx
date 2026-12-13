import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { Docket } from "./api";
import { docketFrom } from "./hubs";
import { ago, go, useChanges, useClock, useHub, useRoute } from "./live";
import {
  actionsFor,
  actionView,
  attemptShort,
  COMMAND_TIMEOUT_MS,
  CommandIds,
  commandFor,
  commandReady,
  currentAttempt,
  endWords,
  RunBook,
  runTone,
  seenNote,
  seenWords,
  sendCommand,
  statusWord,
  whyWords,
  type Action,
  type AttemptState,
  type Command,
  type Fetcher,
  type RunState,
  type Sent,
} from "./runs";
import { Modal, useToast } from "./ui";

// A docket's runs (docs/fleet-v2.md §3, §9): what `wh run ls --docket` and
// `wh run show` say, with the commands a run permits. The runs come from the
// owner API and follow its `run` event: only the run it names is read again.

/** The owner API from the browser: JSON both ways, `If-None-Match` when an ETag is held. */
export const fetchV1: Fetcher = async (path, init = {}) => {
  const headers: Record<string, string> = { Accept: "application/json" };
  if (init.etag) headers["If-None-Match"] = init.etag;
  if (init.method === "POST") {
    headers["Content-Type"] = "application/json";
    headers["X-Wheelhouse"] = "web";
  }
  const res = await fetch(path, {
    method: init.method ?? "GET",
    headers,
    body: init.body === undefined ? undefined : JSON.stringify(init.body),
    // A command that doesn't come back in time has an unknown outcome (sendCommand says so).
    signal: init.method === "POST" ? AbortSignal.timeout(COMMAND_TIMEOUT_MS) : undefined,
  });
  const text = res.status === 304 ? "" : await res.text();
  let body: unknown = text;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    /* plain text */
  }
  return { status: res.status, etag: res.headers.get("ETag"), body };
};

/** How long ago, as a phrase: `4m ago`, or `just now`. */
export const since = (iso?: string | null) => {
  const a = ago(iso);
  return a === "now" ? "just now" : a ? `${a} ago` : "";
};

/** Every view of runs reads through this one book. */
export const runBook = new RunBook(fetchV1);

const subscribe = (fn: () => void) => runBook.subscribe(fn);
const version = () => runBook.version;

/** Renders again when the book changes, and gives each burst of the hub's events to it. */
function useBook(): number {
  useChanges((c) => void runBook.follow(c));
  return useSyncExternalStore(subscribe, version);
}

/** A docket's runs, live ones first, read once and then as `run` events name them. Null: none to read here. */
export function useDocketRuns(docket: string | null): { runs: RunState[] | undefined; more: boolean; error: string | null } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!docket) return;
    const hide = runBook.showList(docket);
    runBook.readList(docket).then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
    return hide;
  }, [docket]);
  if (!docket) return { runs: undefined, more: false, error: null };
  return { runs: runBook.list(docket), more: runBook.more(docket), error };
}

/**
 * One run with what it permits. It's read once as it's shown (a 304 when
 * what's held is current), and again whenever what's held doesn't say what
 * it permits (a command's answer).
 */
export function useRun(id: string | null): { run: RunState | undefined; error: string | null } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const run = id ? runBook.run(id) : undefined;
  const needs = !!id && !run?.permitted;
  const rev = run?.revision;
  const readFor = useRef<string | null>(null);
  useEffect(() => (id ? runBook.showRun(id) : undefined), [id]);
  useEffect(() => {
    if (!id || (readFor.current === id && !needs)) return;
    readFor.current = id;
    runBook.readRun(id).then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
  }, [id, needs, rev]);
  return { run, error };
}

/** A run's status as a chip, in the CLI's words and the app's colors. */
export function RunChip({ r }: { r: RunState }) {
  return <span className={`run-chip run-${runTone(r)}`}>{statusWord(r)}</span>;
}

/** What the current attempt is doing and why: `r1.1 quarantined · stalled`; or how it ended: `r1.2 canceled: canceled by owner`. */
function attemptLine(a: AttemptState | undefined): string {
  if (!a) return "";
  const end = endWords(a);
  if (a.phase === "ended" && end) return `${attemptShort(a)} ${end}`;
  const why = whyWords(a);
  const seen = seenNote(a);
  return [`${attemptShort(a)} ${a.phase.replace(/_/g, " ")}`, why, seen && `seen: ${seen}`].filter(Boolean).join(" · ");
}

/** How many ended runs show before "Show more". */
const ENDED_SHOWN = 5;

/** The docket page's Runs: each run's alias, status, worker, its attempt's phase and why, and when it was asked for. */
export function RunsPanel({ d }: { d: Docket }) {
  useClock();
  const route = useRoute();
  // Another Mac's docket (fleet phase 8) has its runs on that Mac's hub, not this one.
  const { runs, more } = useDocketRuns(docketFrom(d.id) ? null : d.id);
  const [open, setOpen] = useState<{ id: string; action?: Action } | null>(null);
  const [all, setAll] = useState(false);
  // `#/d/D-57/run/r1` opens r1's detail (the workers view and the Inbox link here).
  const routed = route[0] === "d" && route[1] === d.id && route[2] === "run" && route[3] ? runs?.find((r) => r.alias === `${d.id}/${route[3]}`) : undefined;
  // Quiet by default: a docket with no runs (or a hub that has none to say) shows nothing.
  if (!runs || runs.length === 0) return null;
  const live = runs.filter((r) => r.status !== "ended");
  const ended = runs.filter((r) => r.status === "ended");
  const shown = all ? runs : [...live, ...ended.slice(0, ENDED_SHOWN)];
  const hidden = runs.length - shown.length;
  const detail = open ?? (routed ? { id: routed.run } : null);
  return (
    <section className="runs" aria-label="Runs">
      <div className="artifacts-head">
        <span className="artifacts-label">Runs</span>
        <span className="muted small">
          {live.length > 0 ? `${live.length} live · ` : ""}
          {runs.length} in all
        </span>
      </div>
      <ul className="run-list">
        {shown.map((r) => {
          const a = currentAttempt(r);
          const why = attemptLine(a);
          return (
            <li key={r.run} className={`run-row run-row-${runTone(r)}`}>
              <button className="run-line" onClick={() => setOpen({ id: r.run })} title={`${r.alias}: run ${r.run.slice(0, 8)}, revision ${r.revision}`}>
                <span className="run-top">
                  <span className="run-alias">{r.alias}</span>
                  <RunChip r={r} />
                  <span className="spacer" />
                  {a?.worker_label && <span className="run-worker">{a.worker_label}</span>}
                  <span className="run-when" title={`requested ${r.created_at}`}>
                    {ago(r.created_at)}
                  </span>
                </span>
                {(why || r.queue?.text || (r.desired === "cancel" && r.status !== "ended")) && (
                  <span className="run-why">
                    {r.desired === "cancel" && r.status !== "ended" ? "canceling · " : ""}
                    {r.queue?.text ? `waiting: ${r.queue.text}` : why}
                  </span>
                )}
              </button>
            </li>
          );
        })}
      </ul>
      {(hidden > 0 || all) && ended.length > ENDED_SHOWN && (
        <button className="btn btn-small btn-ghost run-more" onClick={() => setAll(!all)}>
          {all ? "Show the latest only" : `Show ${hidden} more ended run${hidden === 1 ? "" : "s"}`}
        </button>
      )}
      {more && <p className="muted small">The newest 200 runs. wh run ls --docket {d.id} --all lists every one.</p>}
      {detail && (
        <RunDetail
          key={detail.id}
          id={detail.id}
          action={detail.action}
          onClose={() => {
            setOpen(null);
            if (routed) go(`/d/${d.id}`);
          }}
        />
      )}
    </section>
  );
}

/** One attempt, as `wh run show` lists it. */
function AttemptRow({ a, current }: { a: AttemptState; current: boolean }) {
  const why = whyWords(a);
  const seen = seenWords(a);
  const end = endWords(a);
  return (
    <li className={`run-attempt${current ? " current" : ""}`}>
      <div className="run-attempt-top">
        <span className="run-alias">{a.alias}</span>
        <span className={`run-phase run-phase-${a.phase}`}>{a.phase.replace(/_/g, " ")}</span>
        {a.worker_label && <span className="run-worker">on {a.worker_label}</span>}
      </div>
      <dl className="run-facts">
        {a.binding?.block && (
          <>
            <dt>pane</dt>
            <dd className="mono-s">{a.binding.block}</dd>
          </>
        )}
        {why && (
          <>
            <dt>why</dt>
            <dd>{why}</dd>
          </>
        )}
        {seen && (
          <>
            <dt>seen</dt>
            <dd>{seen}</dd>
          </>
        )}
        {a.placement?.text && (
          <>
            <dt>placed</dt>
            <dd>{a.placement.text}</dd>
          </>
        )}
        {end && (
          <>
            <dt>ended</dt>
            <dd>
              {end}
              {a.end?.at ? <span className="muted"> · {since(a.end.at)}</span> : null}
            </dd>
          </>
        )}
      </dl>
    </li>
  );
}

/**
 * A run in full, as `wh run show` says it, with what it permits now. With
 * `action`, that command's form is open from the start (the Inbox's Retry
 * and Mark lost).
 */
export function RunDetail({ id, action, onClose }: { id: string; action?: Action; onClose: () => void }) {
  useClock();
  const { run: r, error } = useRun(id);
  const [asking, setAsking] = useState<Action | null>(action ?? null);
  return (
    <Modal onClose={onClose} className="ask-modal run-modal">
      <div className="nd-head run-head">
        <span className="run-alias">{r?.alias ?? "Run"}</span>
        {r && <RunChip r={r} />}
        <span className="spacer" />
        <button className="btn btn-small btn-ghost run-close" onClick={onClose} aria-label="Close">
          Close
        </button>
      </div>
      <div className="ask-pad run-body">
        {!r ? (
          <p className="muted">{error ?? "Reading the run…"}</p>
        ) : (
          <>
            <p className="run-sub muted small">
              {r.role.instance ? `${r.role.kind.replace(/_/g, " ")} ${r.role.instance}` : r.role.kind.replace(/_/g, " ")} on {r.docket} · requested {since(r.created_at)} · run{" "}
              <span className="mono-s">{r.run.slice(0, 8)}</span>, revision {r.revision}
            </p>
            {r.desired === "cancel" && r.status !== "ended" && <p className="run-note">Canceling: it stops once its pane is shown closed.</p>}
            {r.queue?.text && <p className="run-note">Waiting: {r.queue.text}</p>}
            <ul className="run-attempts">
              {(r.attempts ?? []).map((a) => (
                <AttemptRow key={a.alias} a={a} current={a.attempt.n === r.current && r.status !== "ended"} />
              ))}
              {(r.attempts ?? []).length === 0 && <li className="muted small">No attempt yet.</li>}
            </ul>
            {asking ? (
              <CommandForm key={asking} r={r} action={asking} onDone={() => setAsking(null)} />
            ) : (
              <RunActions r={r} onPick={setAsking} />
            )}
          </>
        )}
      </div>
    </Modal>
  );
}

/** The run's `permitted` list as buttons; the first has the focus. */
function RunActions({ r, onPick }: { r: RunState; onPick: (a: Action) => void }) {
  if (!r.permitted) return <p className="muted small">Reading what it permits…</p>;
  const acts = actionsFor(r);
  if (acts.length === 0) return <p className="muted small run-none">Nothing to do on it now.</p>;
  return (
    <div className="run-actions">
      {acts.map((a, i) => (
        <button key={a.action} autoFocus={i === 0} className={`btn btn-small${a.action === "retry" ? " btn-primary" : ""}`} onClick={() => onPick(a.action)}>
          {a.label}
        </button>
      ))}
    </div>
  );
}

/**
 * One command, asked once: its choices (keep the pane, a reason, lost or
 * canceled), then sent with the revision shown and the attempt shown when
 * the form opened (`expected_attempt`). Its command ID stays while what it
 * would send stays, so pressing again after "it may have gone through" gets
 * the hub's first answer. On a stale revision the run as it is now is shown
 * above, with the hub's words, and the question is asked again, as `wh run`
 * does.
 */
function CommandForm({ r, action, onDone }: { r: RunState; action: Action; onDone: () => void }) {
  const toast = useToast();
  const hub = useHub();
  const [cmd, setCmd] = useState<Command>(() => commandFor(r, action));
  const [attempt, setAttempt] = useState<number | null>(() => r.current ?? null);
  const [busy, setBusy] = useState(false);
  const [rereading, setRereading] = useState(false);
  const [said, setSaid] = useState<Sent | null>(null);
  const ids = useRef(new CommandIds());
  const view = actionView(r, action);
  const permitted = !!r.permitted?.includes(action);
  // A retry's supersede follows the run as it is now, not as it was first read.
  useEffect(() => {
    if (cmd.action === "retry") setCmd(commandFor(r, "retry"));
  }, [r.revision]);
  const send = async () => {
    if (busy) return;
    setBusy(true);
    const out = await sendCommand(fetchV1, r, cmd, ids.current.for(r, cmd, attempt), attempt);
    setBusy(false);
    if (out.kind === "done") {
      runBook.put(out.run);
      // Its attention item may go with it, and with the pen away no docket event says so.
      hub.reload();
      toast(`${out.run.alias} ${statusWord(out.run)}`);
      onDone();
      return;
    }
    if (out.kind === "stale" && out.run) {
      runBook.put(out.run, null);
      // Asked again on the run as it's shown now: its attempt now.
      setAttempt(out.run.current ?? null);
    }
    setSaid(out);
  };
  const reread = () => {
    setRereading(true);
    runBook.readRun(r.run).then(
      () => (setRereading(false), setSaid(null), setAttempt(runBook.run(r.run)?.current ?? null)),
      (e: Error) => (setRereading(false), setSaid((was) => (was?.kind === "stale" ? { ...was, reread: e.message } : was))),
    );
  };
  const ready = commandReady(cmd) && permitted && !busy;
  const needsReason = cmd.action === "resolve" || cmd.action === "mark_lost";
  const onEnter = (e: React.KeyboardEvent) => {
    // Never while an input method is still composing the word.
    if (e.key === "Enter" && !e.nativeEvent.isComposing && ready) void send();
  };
  return (
    <div className="run-form">
      {said?.kind === "stale" && said.run && (
        <div className="callout callout-blocked run-said" role="status">
          <div>{said.message}</div>
        </div>
      )}
      {said?.kind === "stale" && !said.run && (
        <div className="callout callout-blocked run-said" role="status">
          <div>
            {said.message} Reading it again failed: {said.reread}.
          </div>
          <button className="btn btn-small" disabled={rereading} onClick={reread}>
            {rereading ? "Reading…" : "Read it again"}
          </button>
        </div>
      )}
      {(said?.kind === "refused" || said?.kind === "unknown") && (
        <div className="set-err run-said" role="alert">
          {said.message}
        </div>
      )}
      <p className="run-ask">
        <strong>{view.ask}</strong> <span className="muted">{view.detail}</span>
      </p>
      {cmd.action === "cancel" && (
        <>
          <label className="run-check">
            <input type="checkbox" checked={cmd.keep_pane} onChange={(e) => setCmd({ ...cmd, keep_pane: e.target.checked })} />
            <span>Keep the pane open</span>
          </label>
          <label className="run-field">
            <span className="muted small">Reason (optional)</span>
            <input className="set-input run-input" value={cmd.reason ?? ""} onChange={(e) => setCmd({ ...cmd, reason: e.target.value })} onKeyDown={onEnter} placeholder="Why it stops" />
          </label>
        </>
      )}
      {cmd.action === "resolve" && (
        <div className="run-seg" role="radiogroup" aria-label="Resolve as">
          {(["lost", "canceled"] as const).map((as) => (
            <label key={as} className={`run-check${cmd.as === as ? " on" : ""}`}>
              <input type="radio" name="resolve-as" checked={cmd.as === as} onChange={() => setCmd({ ...cmd, as })} />
              <span>As {as}</span>
            </label>
          ))}
        </div>
      )}
      {needsReason && (
        <label className="run-field">
          <span className="muted small">Reason (kept with it)</span>
          <input
            className="set-input run-input"
            autoFocus
            value={cmd.reason}
            onChange={(e) => setCmd({ ...cmd, reason: e.target.value })}
            placeholder={cmd.action === "mark_lost" ? "Why it's gone" : "How you know its pane stopped"}
            onKeyDown={onEnter}
          />
        </label>
      )}
      {!permitted && !busy && r.permitted && <p className="muted small run-why-not">The run changed: it doesn't take this now.</p>}
      {cmd.action === "resolve" && cmd.as === null && permitted && <p className="muted small run-why-not">Say whether it ended lost or canceled.</p>}
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onDone}>
          Back
        </button>
        <button
          className="btn btn-small btn-primary"
          autoFocus={!needsReason}
          disabled={!ready}
          title={!permitted && r.permitted ? "The run changed: it doesn't take this now." : undefined}
          onClick={() => void send()}
        >
          {busy ? "Sending…" : view.label}
        </button>
      </div>
    </div>
  );
}
