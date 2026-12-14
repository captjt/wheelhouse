import { useReducer, useRef, useState } from "react";
import {
  elsewhereWords,
  enrollCommand,
  inviteProblem,
  inviteStep,
  inviteWords,
  ROLES,
  sendInvite,
  sendWorkerCommand,
  TTLS,
  workerActions,
  workerActionView,
  workerCommandReady,
  workerDoneWords,
  type Elsewhere,
  type InviteEvent,
  type InviteStep,
  type WorkerAction,
  type WorkerSent,
} from "./enroll";
import type { Change } from "./follow";
import { ago, useClock, useData } from "./live";
import { fetchV1, since } from "./book";
import { attemptShort, kindWords, newCommandId, runHref, seenNote, slotsWords, workerSeen, workerTone, type WorkerView } from "./runs";
import { useToast } from "./ui";

// The workers runs go to (docs/fleet-v2.md §9.2, §10.3, `wh workers`): on one
// Mac, its own; with more, each Mac invited here. It sits in Settings beside
// Runtimes, where the app keeps the terminals agents run in: a worker is
// where those runs go. An invite, a drain, an undrain and a revoke are asked
// here, and the runs another control plane placed on this Mac are listed.

/** A worker's live attempts change with its runs: their `run` events, and the stream reopening. */
const followRuns = (c: Change) => c.runs.size > 0;

/** How often a worker's view is read when nothing happens: its observation ages (unreachable past 30 s). */
const EVERY = 30_000;

export function WorkersSection() {
  useClock();
  const { data, error, reload } = useData<{ workers: WorkerView[] }>("/api/v1/workers", followRuns, { every: EVERY });
  const [open, setOpen] = useState<string | null>(null);
  const [invite, dispatch] = useReducer(inviteStep, { at: "closed" } as InviteStep);
  const workers = data?.workers ?? [];
  return (
    <section className="set-section" id="set-workers">
      <div className="set-head">
        <h2>Workers</h2>
        <span className="spacer" />
        {invite.at === "closed" && (
          <button className="btn btn-small" onClick={() => dispatch({ e: "open" })}>
            Invite a Mac
          </button>
        )}
      </div>
      <p className="set-lead">Where runs go: each worker drives its own Rex. On one Mac, it's this Mac's own. Invite another Mac to run work here too.</p>
      {invite.at !== "closed" && (
        <InviteFlow
          step={invite}
          dispatch={dispatch}
          onDone={() => {
            dispatch({ e: "done" });
            reload();
          }}
        />
      )}
      {error && !data ? (
        <div className="set-err">{error}</div>
      ) : !data ? (
        <p className="muted small">Reading the workers…</p>
      ) : workers.length === 0 ? (
        <p className="muted small">No workers yet: this hub's own starts when it does.</p>
      ) : (
        <ul className="worker-list">
          {workers.map((w) => (
            <WorkerRow key={w.worker} w={w} open={open === w.worker} onToggle={() => setOpen(open === w.worker ? null : w.worker)} onChanged={reload} />
          ))}
        </ul>
      )}
      <ElsewhereRuns />
    </section>
  );
}

// ---- the invite (§10.3 step 1) -------------------------------------------------

/**
 * Invite another Mac: its name, the projects and roles it may run, how long
 * the code works. The code is shown once, here, with the control key's
 * fingerprint and what to run on that Mac; Done drops it for good.
 */
function InviteFlow({ step, dispatch, onDone }: { step: InviteStep; dispatch: (e: InviteEvent) => void; onDone: () => void }) {
  // One invite per press: a second click before the button greys out makes none.
  const sending = useRef(false);
  const make = async () => {
    if (step.at !== "form" || sending.current) return;
    const ask = step.ask;
    dispatch({ e: "send" });
    // A bad ask stays on the form with why (the step says it), and nothing is sent.
    if (inviteProblem(ask)) return;
    sending.current = true;
    const r = await sendInvite(fetchV1, ask).finally(() => (sending.current = false));
    dispatch(r.ok ? { e: "sent", invited: r.invited } : { e: "refused", message: r.message });
  };
  if (step.at === "shown") return <InviteCode step={step} dispatch={dispatch} onDone={onDone} />;
  if (step.at === "closed") return null;
  const ask = step.ask;
  const busy = step.at === "sending";
  const error = step.at === "form" ? step.error : null;
  const set = (patch: Partial<typeof ask>) => dispatch({ e: "edit", ask: { ...ask, ...patch } });
  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void make();
  };
  return (
    <div className="worker-invite" role="group" aria-label="Invite a Mac">
      <label className="run-field">
        <span className="muted small">Its name, as runs will say it</span>
        <input className="set-input run-input" autoFocus disabled={busy} value={ask.label} placeholder="mbp" onChange={(e) => set({ label: e.target.value })} onKeyDown={onEnter} />
      </label>
      <label className="run-field">
        <span className="muted small">Projects it may run (optional: folders only when none)</span>
        <input className="set-input run-input" disabled={busy} value={ask.projects} placeholder="captjt/*" onChange={(e) => set({ projects: e.target.value })} onKeyDown={onEnter} />
      </label>
      <div className="run-field">
        <span className="muted small">Roles it may run</span>
        <div className="run-seg">
          {ROLES.map((r) => (
            <label key={r} className={`run-check${ask.roles.includes(r) ? " on" : ""}`}>
              <input type="checkbox" disabled={busy} checked={ask.roles.includes(r)} onChange={(e) => set({ roles: e.target.checked ? [...ask.roles, r] : ask.roles.filter((x) => x !== r) })} />
              <span>{r}</span>
            </label>
          ))}
        </div>
      </div>
      <label className="run-field">
        <span className="muted small">The code works for</span>
        <select className="set-input run-input" disabled={busy} value={ask.ttl_s} onChange={(e) => set({ ttl_s: Number(e.target.value) })}>
          {TTLS.map((t) => (
            <option key={t.s} value={t.s}>
              {t.words}
            </option>
          ))}
        </select>
      </label>
      {error && (
        <div className="set-err run-said" role="alert">
          {error}
        </div>
      )}
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={() => dispatch({ e: "done" })}>
          Cancel
        </button>
        <button className="btn btn-small btn-primary" disabled={busy} onClick={() => void make()}>
          {busy ? "Making it…" : "Make the invite"}
        </button>
      </div>
    </div>
  );
}

/** The code, once: Copy it, what to run on the other Mac, the control key's fingerprint, and Done. */
function InviteCode({ step, dispatch, onDone }: { step: Extract<InviteStep, { at: "shown" }>; dispatch: (e: InviteEvent) => void; onDone: () => void }) {
  const toast = useToast();
  const codeEl = useRef<HTMLElement>(null);
  const w = inviteWords(step.label, step.invited);
  const copy = (text: string, what: string, el?: HTMLElement | null) =>
    (navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"))).then(
      () => {
        if (what === "code") dispatch({ e: "copied", ok: true });
        toast(what === "code" ? "Copied the code" : "Copied the command");
      },
      () => {
        if (what === "code") dispatch({ e: "copied", ok: false });
        // Selected, to copy by hand.
        if (el) window.getSelection()?.selectAllChildren(el);
      },
    );
  return (
    <div className="worker-invite worker-code" role="group" aria-label={`The invite for ${step.label}`}>
      <p className="run-ask">
        <strong>Invite for {step.label}</strong> <span className="muted">· good until {w.until}</span>
      </p>
      <div className="worker-code-row">
        <code ref={codeEl} className="worker-code-text" aria-label="The invite code">
          {step.invited.code}
        </code>
        <button className="btn btn-small btn-primary" autoFocus onClick={() => void copy(step.invited.code, "code", codeEl.current)}>
          {step.copied === "yes" ? "Copied" : "Copy"}
        </button>
      </div>
      <p className="worker-code-once">
        {step.copied === "failed" ? "Copying didn't work here: it's selected, so copy it by hand. " : ""}
        {w.once}
      </p>
      <p className="muted small worker-code-on">On {step.label}:</p>
      <CommandLine text={enrollCommand(step.invited.control?.endpoint ?? "")} onCopy={(t, el) => void copy(t, "command", el)} />
      <p className="muted small">{w.asks}</p>
      <dl className="run-facts">
        <dt>key</dt>
        <dd>
          <span className="mono-s">{w.fingerprint}</span>
          <span className="muted"> · this hub's control key. The code carries it, and {step.label} checks it before it joins.</span>
        </dd>
        <dt>server</dt>
        <dd className="mono-s">{step.invited.control?.endpoint || "this hub's tailnet address"}</dd>
      </dl>
      <div className="run-form-foot">
        <button className="btn btn-small" onClick={onDone}>
          Done: forget the code
        </button>
      </div>
    </div>
  );
}

function CommandLine({ text, onCopy }: { text: string; onCopy: (t: string, el: HTMLElement | null) => void }) {
  const el = useRef<HTMLElement>(null);
  return (
    <div className="worker-code-row">
      <code ref={el} className="worker-code-text worker-code-cmd">
        {text}
      </code>
      <button className="btn btn-small" onClick={() => onCopy(text, el.current)}>
        Copy
      </button>
    </div>
  );
}

// ---- a worker, and drain, undrain, revoke ----------------------------------------

function WorkerRow({ w, open, onToggle, onChanged }: { w: WorkerView; open: boolean; onToggle: () => void; onChanged: () => void }) {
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
      {open && <WorkerDetail id={w.worker} onChanged={onChanged} />}
    </li>
  );
}

/** One worker's view: what it runs on, when it was last heard, its live attempts (each linking to its run), and what an owner may do to it. */
function WorkerDetail({ id, onChanged }: { id: string; onChanged: () => void }) {
  const { data: w, error, reload } = useData<WorkerView>(`/api/v1/workers/${encodeURIComponent(id)}`, followRuns, { every: EVERY });
  const [asking, setAsking] = useState<WorkerAction | null>(null);
  if (!w) return <div className="worker-detail muted small">{error ?? "Reading…"}</div>;
  const caps = w.capabilities;
  const runtimes = (caps?.runtimes ?? []).map((r) => [r.kind, r.version].filter(Boolean).join(" ")).join(", ");
  const acts = workerActions(w);
  return (
    <div className="worker-detail">
      <dl className="run-facts">
        <dt>kind</dt>
        <dd>
          {w.kind}
          {w.grant?.trust ? ` · trust ${w.grant.trust}` : ""}
          {w.enrollment && w.kind !== "embedded" ? ` · enrollment ${w.enrollment}` : ""}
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
      {asking ? (
        <WorkerCommandForm
          key={asking}
          w={w}
          action={asking}
          onBack={() => setAsking(null)}
          onDone={() => {
            setAsking(null);
            reload();
            onChanged();
          }}
        />
      ) : (
        acts.length > 0 && (
          <div className="run-actions">
            {acts.map((a) => (
              <button key={a} className={`btn btn-small${a === "revoke" ? " worker-revoke" : ""}`} onClick={() => setAsking(a)}>
                {workerActionView(w, a).label}
              </button>
            ))}
          </div>
        )
      )}
    </div>
  );
}

/**
 * A drain, undrain or revoke, asked once, against the enrollment shown.
 * Revoke asks why and says what happens to the live runs. Its command ID
 * stays while what it would send stays, so pressing again after "it may
 * have gone through" gets the hub's first answer. A worker that enrolled
 * again meanwhile is shown as it is now, and asked again.
 */
function WorkerCommandForm({ w: shown, action, onBack, onDone }: { w: WorkerView; action: WorkerAction; onBack: () => void; onDone: () => void }) {
  const toast = useToast();
  const [w, setW] = useState(shown);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<Exclude<WorkerSent, { kind: "done" }> | null>(null);
  const id = useRef<{ key: string; id: string } | null>(null);
  const view = workerActionView(w, action);
  const ready = workerCommandReady(action, reason) && !busy;
  const send = async () => {
    if (!ready) return;
    const key = JSON.stringify([w.worker, w.enrollment, action, reason.trim()]);
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendWorkerCommand(fetchV1, w, action, reason, id.current.id);
    setBusy(false);
    if (out.kind === "done") {
      toast(workerDoneWords(out.worker.label, action));
      onDone();
      return;
    }
    if (out.kind === "stale" && out.worker) setW(out.worker);
    setSaid(out);
  };
  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void send();
  };
  return (
    <div className="run-form">
      {said && (
        <div className={said.kind === "stale" ? "callout callout-blocked run-said" : "set-err run-said"} role={said.kind === "stale" ? "status" : "alert"}>
          {said.message}
          {said.kind === "stale" && !said.worker ? " Reading it again failed: close it and open it again." : ""}
        </div>
      )}
      <p className="run-ask">
        <strong>{view.ask}</strong> <span className="muted">{view.detail}</span>
      </p>
      <label className="run-field">
        <span className="muted small">{view.needsReason ? "Why (kept in the audit log)" : "Reason (optional)"}</span>
        <input className="set-input run-input" autoFocus value={reason} onChange={(e) => setReason(e.target.value)} onKeyDown={onEnter} placeholder={action === "revoke" ? "Sold the Mac" : "Why"} />
      </label>
      {view.needsReason && !reason.trim() && <p className="muted small run-why-not">Say why it's revoked.</p>}
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onBack}>
          Back
        </button>
        <button className={`btn btn-small btn-primary${action === "revoke" ? " worker-revoke-go" : ""}`} disabled={!ready} onClick={() => void send()}>
          {busy ? "Sending…" : action === "revoke" ? `Revoke ${w.label}` : view.label}
        </button>
      </div>
    </div>
  );
}

// ---- the runs another control plane placed here (M2-B's `elsewhere`) ----------------

/** On a laptop that's also the Studio's worker: the Studio's runs on this Mac, as `wh run ls` lists them, "on studio". */
function ElsewhereRuns() {
  // `elsewhere` comes with the first page of live runs for no docket; one run is enough to ask.
  const { data } = useData<{ elsewhere?: Elsewhere[] }>("/api/v1/runs?status=live&limit=1", followRuns, { every: EVERY });
  const rows = data?.elsewhere ?? [];
  if (rows.length === 0) return null;
  return (
    <div className="worker-elsewhere">
      <div className="artifacts-head">
        <span className="artifacts-label">Placed on this Mac by another control plane</span>
        <span className="muted small">{rows.length} live</span>
      </div>
      <ul className="run-list">
        {rows.map((e) => {
          const s = elsewhereWords(e);
          return (
            <li key={`${e.run}.${e.attempt}`} className="run-row">
              <div className="run-line" title={`run ${e.run}, attempt ${e.attempt}${e.block ? `, ${e.block}` : ""}`}>
                <span className="run-top">
                  <span className="run-alias mono-s">{s.id}</span>
                  <span className={`run-chip run-${e.state === "running" ? "working" : "progress"}`}>{s.state}</span>
                  <span className="spacer" />
                  <span className="run-worker">{s.on}</span>
                  <span className="run-when">{e.since ? ago(e.since) : ""}</span>
                </span>
                <span className="run-why">{[s.pane, `wh run show ${s.id.split(".")[0]} asks ${e.name || "it"}`].filter(Boolean).join(" · ")}</span>
              </div>
            </li>
          );
        })}
      </ul>
    </div>
  );
}
