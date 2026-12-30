import { useEffect, useReducer, useRef, useState } from "react";
import {
  canEditGrant,
  canEditWorkerConfig,
  canRotateWorker,
  controlPlaneCommit,
  diskWords,
  elsewhereWords,
  getWorkerConfig,
  grantAskFrom,
  grantProblem,
  inviteProblem,
  inviteStep,
  inviteWords,
  linkSummary,
  patchWorkerConfig,
  probedAgents,
  ROLES,
  rotateCommand,
  runtimeSummary,
  sendGrantCommand,
  sendInvite,
  sendRotateInvite,
  sendWorkerCommand,
  shortCommit,
  TTLS,
  WORKER_UPDATE_COMMAND,
  workerActions,
  workerActionView,
  workerAttemptItems,
  workerBuildSkew,
  workerCommandReady,
  workerConfigKeySource,
  workerConfigPatchProblem,
  workerConfigSourceLabel,
  workerConfigSourceTone,
  workerConfigSyncStatus,
  workerDoneWords,
  workerVersionText,
  type Elsewhere,
  type GrantAsk,
  type Invited,
  type InviteEvent,
  type InviteStep,
  type WorkerAction,
  type WorkerConfigPatch,
  type WorkerConfigSent,
  type WorkerSent,
} from "./enroll";
import type { Change } from "./follow";
import { ago, useClock, useData, useHub } from "./live";
import { fetchV1, runBook, since, usePools, useWorkers } from "./book";
import {
  attemptShort,
  kindWords,
  newCommandId,
  runHref,
  seenNote,
  slotsWords,
  workerRunsOn,
  workerSeen,
  workerTone,
  type WorkerConfigKey,
  type WorkerConfigView,
  type WorkerView,
} from "./runs";
import { isLegacyKeyAlgorithm, keyAlgorithmLabel } from "./recordKey";
import { useToast } from "./ui";

// The workers runs go to: full WorkerView (pools, labels, slots, backend, link, attempts),
// grant editing, key rotation by invite, drain, undrain, revoke, and invite
// with pools and labels. Backed by RunBook's change feed with a 10 s detail
// refresh for live capacity and link stats.

/** A worker's live attempts change with its runs: their `run` events, and the stream reopening. */
const followRuns = (c: Change) => c.runs.size > 0 || c.changesSeq !== null;

/** How often a detail view refreshes live capacity/link stats. */
const DETAIL_EVERY = 10_000;
const ELSEWHERE_EVERY = 30_000;

export function WorkersSection({ initialWorker }: { initialWorker?: string }) {
  useClock();
  const { workers: feedWorkers, resyncing, error: feedError, reload: reloadFeed } = useWorkers();
  const { pools: feedPools } = usePools();
  // Fallback read when feed hasn't populated yet or hub doesn't serve the feed.
  const { data: legacyData, error: legacyError, reload: reloadLegacy } = useData<{ workers: WorkerView[]; control_commit?: string | null }>(
    feedWorkers === undefined && !resyncing ? "/api/v1/workers" : null,
    followRuns,
    { every: DETAIL_EVERY },
  );
  const [open, setOpen] = useState<string | null>(initialWorker ?? null);
  const [invite, dispatch] = useReducer(inviteStep, { at: "closed" } as InviteStep);

  useEffect(() => {
    if (initialWorker) setOpen(initialWorker);
  }, [initialWorker]);

  const workers = feedWorkers ?? legacyData?.workers;
  const controlCommit = controlPlaneCommit(workers, legacyData?.control_commit);
  const error = feedError ?? legacyError;
  const hostPoolNames = (feedPools ?? []).filter((p) => p.kind === "host").map((p) => p.name);
  const reloadAll = () => {
    reloadFeed();
    reloadLegacy();
  };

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
          hostPools={hostPoolNames}
          onDone={() => {
            dispatch({ e: "done" });
            reloadAll();
          }}
        />
      )}
      {resyncing ? (
        <p className="muted small">Syncing workers from the hub…</p>
      ) : error && !workers ? (
        <div className="set-err">{error}</div>
      ) : !workers ? (
        <p className="muted small">Reading the workers…</p>
      ) : workers.length === 0 ? (
        <p className="muted small">No workers yet: this hub's own starts when it does.</p>
      ) : (
        <ul className="worker-list">
          {workers.map((w) => (
            <WorkerRow
              key={w.worker}
              w={w}
              controlCommit={controlCommit}
              hostPools={hostPoolNames}
              open={open === w.worker}
              onToggle={() => setOpen(open === w.worker ? null : w.worker)}
              onChanged={reloadAll}
            />
          ))}
        </ul>
      )}
      <ElsewhereRuns />
    </section>
  );
}

// ---- the invite (pools & labels) --------------------------------

function InviteFlow({
  step,
  dispatch,
  hostPools,
  onDone,
}: {
  step: InviteStep;
  dispatch: (e: InviteEvent) => void;
  hostPools: string[];
  onDone: () => void;
}) {
  const sending = useRef(false);
  const make = async () => {
    if (step.at !== "form" || sending.current) return;
    const ask = step.ask;
    dispatch({ e: "send" });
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
  const chosenPools = ask.pools ?? [];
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
      {hostPools.length > 0 && (
        <div className="run-field">
          <span className="muted small">Host pools (optional)</span>
          <div className="run-seg">
            {hostPools.map((pool) => (
              <label key={pool} className={`run-check${chosenPools.includes(pool) ? " on" : ""}`}>
                <input
                  type="checkbox"
                  disabled={busy}
                  checked={chosenPools.includes(pool)}
                  onChange={(e) => set({ pools: e.target.checked ? [...chosenPools, pool] : chosenPools.filter((x) => x !== pool) })}
                />
                <span>{pool}</span>
              </label>
            ))}
          </div>
        </div>
      )}
      <label className="run-field">
        <span className="muted small">Labels (optional, matched by requires label:&lt;name&gt;)</span>
        <input className="set-input run-input" disabled={busy} value={ask.labels ?? ""} placeholder="gpu, fast" onChange={(e) => set({ labels: e.target.value })} onKeyDown={onEnter} />
      </label>
      <label className="run-field">
        <span className="muted small">Slot limit (optional, default 4; 0 for no limit)</span>
        <input className="set-input run-input" disabled={busy} inputMode="numeric" value={ask.max_slots ?? ""} placeholder="4" onChange={(e) => set({ max_slots: e.target.value })} onKeyDown={onEnter} />
      </label>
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
  const isRotate = Boolean(step.invited.rotates);
  const copy = (text: string, what: string, el?: HTMLElement | null) =>
    (navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"))).then(
      () => {
        if (what === "code") dispatch({ e: "copied", ok: true });
        toast(what === "code" ? "Copied the code" : "Copied the command");
      },
      () => {
        if (what === "code") dispatch({ e: "copied", ok: false });
        if (el) window.getSelection()?.selectAllChildren(el);
      },
    );
  return (
    <div className="worker-invite worker-code" role="group" aria-label={isRotate ? `Rotation invite for ${step.label}` : `The invite for ${step.label}`}>
      <p className="run-ask">
        <strong>{isRotate ? `Rotation code for ${step.label}` : `Invite for ${step.label}`}</strong> <span className="muted">· good until {w.until}</span>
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
      <CommandLine text={w.enroll} onCopy={(t, el) => void copy(t, "command", el)} />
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

// ---- a worker, full WorkerView, grant, rotate, drain, undrain, revoke --------

function WorkerRow({
  w,
  controlCommit,
  hostPools,
  open,
  onToggle,
  onChanged,
}: {
  w: WorkerView;
  controlCommit: string | null;
  hostPools: string[];
  open: boolean;
  onToggle: () => void;
  onChanged: () => void;
}) {
  const live = w.attempts.length;
  const pools = w.pools ?? w.grant?.pools ?? [];
  const backend = w.config_report?.rex_backend ?? w.runtimes?.[0]?.backend;
  const sync = workerConfigSyncStatus({ desired: w.config, report: w.config_report });
  const skew = workerBuildSkew(w, controlCommit);
  return (
    <li className={`worker-row${open ? " open" : ""}`}>
      <button className="worker-line" onClick={onToggle} aria-expanded={open}>
        <span className="worker-top">
          <span className="worker-label">{w.label}</span>
          <span className={`run-chip run-${workerTone(w)}`}>{w.state}</span>
          {backend && <span className="run-chip run-idle where-kind-chip">{backend}</span>}
          {!sync.synced && <span className="run-chip run-warn where-kind-chip">pending sync</span>}
          {skew.outdated && <span className="run-chip run-warn where-kind-chip">outdated</span>}
          {pools.map((p) => (
            <span key={p} className="run-chip run-progress where-kind-chip">
              {p}
            </span>
          ))}
          <span className="spacer" />
          <span className="run-when">{live} live</span>
        </span>
        <span className="run-why">
          {kindWords(w.kind)} · seen: {workerSeen(w)}
          {w.observation.quality === "unreachable" && w.last_seen_at ? `, last heard ${since(w.last_seen_at)}` : ""} · {slotsWords(w)}
        </span>
      </button>
      {open && <WorkerDetail id={w.worker} fallback={w} controlCommit={controlCommit} hostPools={hostPools} onChanged={onChanged} />}
    </li>
  );
}

type DetailPanel = null | { kind: "action"; action: WorkerAction } | { kind: "grant" } | { kind: "config" } | { kind: "rotate" };

/** Full WorkerView: pools, labels, slots, backend, link, attempts, plus grant, rotate, drain, undrain, revoke. */
function WorkerDetail({
  id,
  fallback,
  controlCommit,
  hostPools,
  onChanged,
}: {
  id: string;
  fallback: WorkerView;
  controlCommit: string | null;
  hostPools: string[];
  onChanged: () => void;
}) {
  const toast = useToast();
  // Refresh full WorkerView (live attempts, link stats) on the 10 s timer or when this worker changes in the feed.
  const { data: liveW, error, reload } = useData<WorkerView>(`/api/v1/workers/${encodeURIComponent(id)}`, "none", { every: DETAIL_EVERY });
  const wSeq = runBook.workerSeq(id);
  const seenSeq = useRef(wSeq);
  useEffect(() => {
    if (wSeq !== seenSeq.current) {
      seenSeq.current = wSeq;
      reload();
    }
  }, [wSeq, reload]);
  const [panel, setPanel] = useState<DetailPanel>(null);
  const w = liveW ?? fallback;
  if (!w) return <div className="worker-detail muted small">{error ?? "Reading…"}</div>;

  const caps = w.capabilities;
  const runsOn = workerRunsOn(caps);
  const agents = probedAgents(caps);
  const missingHooks = agents.filter((a) => !a.hooks);
  const pools = w.pools ?? w.grant?.pools ?? [];
  const labels = w.grant?.labels ?? [];
  const projects = w.grant?.projects ?? [];
  const roles = w.grant?.roles ?? [];
  const tools = caps?.tools ?? [];
  const repos = caps?.workspace?.repos ?? [];
  const runtimes = w.runtimes ?? [];
  const attempts = workerAttemptItems(w);
  const disk = diskWords(w.capacity?.disk_free_mb ?? caps?.limits?.disk_free_mb);
  const report = w.config_report ?? null;
  const versionText = workerVersionText(report);
  const skew = workerBuildSkew(w, controlCommit);
  const sync = workerConfigSyncStatus({ desired: w.config, report });
  const acts = workerActions(w);
  const canGrant = canEditGrant(w);
  const canConfig = canEditWorkerConfig(w);
  const canRotate = canRotateWorker(w);

  const copyUpdateCommand = (text: string, el: HTMLElement | null) =>
    (navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"))).then(
      () => toast("Copied the command"),
      () => {
        if (el) window.getSelection()?.selectAllChildren(el);
      },
    );

  const done = () => {
    setPanel(null);
    reload();
    void runBook.pullChanges().catch(() => {});
    onChanged();
  };

  return (
    <div className="worker-detail">
      {w.quarantine_reason && (
        <div className="callout callout-blocked run-said" role="alert">
          Quarantined: {w.quarantine_reason}
        </div>
      )}
      {skew.outdated && (
        <div className="callout callout-blocked run-said" role="status">
          <p>
            {skew.status === "skewed" ? (
              <>
                Build mismatch on {w.label}: running <span className="mono-s">{shortCommit(skew.workerCommit)}</span> while the control plane is{" "}
                <span className="mono-s">{shortCommit(skew.controlCommit)}</span>. Update on {w.label}:
              </>
            ) : (
              <>
                Older build on {w.label}: commit not reported (control plane is <span className="mono-s">{shortCommit(skew.controlCommit)}</span>). Update on{" "}
                {w.label}:
              </>
            )}
          </p>
          <CommandLine text={WORKER_UPDATE_COMMAND} onCopy={(t, el) => void copyUpdateCommand(t, el)} />
        </div>
      )}
      {missingHooks.length > 0 && (
        <div className="callout callout-blocked run-said" role="status">
          Missing Wheelhouse hooks for {missingHooks.map((a) => a.app).join(", ")} on {w.label}. Run{" "}
          <span className="mono-s">wh hooks install</span> on {w.label} so live turn status and prompts report cleanly.
        </div>
      )}
      <dl className="run-facts">
        <dt>kind</dt>
        <dd>
          {w.kind}
          {w.grant?.trust ? ` · trust ${w.grant.trust}` : ""}
          {w.enrollment && w.kind !== "embedded" ? ` · enrollment ${w.enrollment}` : ""}
          {w.revision != null ? ` · rev ${w.revision}` : ""}
        </dd>
        {w.key_algorithm && (
          <>
            <dt>key</dt>
            <dd>
              <span className={`run-chip run-${isLegacyKeyAlgorithm(w.key_algorithm) ? "warn" : "working"}`}>
                {keyAlgorithmLabel(w.key_algorithm)}
              </span>
            </dd>
          </>
        )}
        {versionText && (
          <>
            <dt>version</dt>
            <dd className="mono-s">
              {versionText}
              {report?.branch && report.branch !== "unknown" && <span className="muted"> · {report.branch}</span>}
            </dd>
          </>
        )}
        <dt>config</dt>
        <dd>
          <span className="worker-chips">
            <span className={`run-chip run-${sync.tone}`}>{sync.label}</span>
            {sync.detail && <span className="muted small">{sync.detail}</span>}
            {report?.slots_ceiling != null && <span className="run-chip run-warn">local slots ceiling {report.slots_ceiling}</span>}
            {report?.locked_keys && report.locked_keys.length > 0 && (
              <span className="run-chip run-warn">locked: {report.locked_keys.join(", ")}</span>
            )}
          </span>
        </dd>
        <dt>slots</dt>
        <dd>
          {slotsWords(w)}
          {w.charged != null ? ` · ${w.charged} charged` : ""}
          {w.capacity?.unmanaged_agents ? ` · ${w.capacity.unmanaged_agents} unmanaged` : ""}
          {disk ? ` · ${disk}` : ""}
        </dd>
        <dt>pools</dt>
        <dd>
          {pools.length > 0 ? (
            <span className="worker-chips">
              {pools.map((p) => (
                <span key={p} className="run-chip run-progress">
                  {p}
                </span>
              ))}
            </span>
          ) : (
            <span className="muted">none</span>
          )}
        </dd>
        <dt>labels</dt>
        <dd>
          {labels.length > 0 ? (
            <span className="worker-chips">
              {labels.map((l) => (
                <span key={l} className="run-chip run-idle">
                  {l}
                </span>
              ))}
            </span>
          ) : (
            <span className="muted">none</span>
          )}
        </dd>
        <dt>grant</dt>
        <dd>
          {roles.length > 0 ? roles.join(", ") : "agent"} · {projects.length > 0 ? projects.join(", ") : "folders only"}
        </dd>
        {runsOn && (
          <>
            <dt>runs on</dt>
            <dd>{runsOn}</dd>
          </>
        )}
        {agents.length > 0 && (
          <>
            <dt>agents</dt>
            <dd>
              <span className="worker-chips">
                {agents.map((a) => (
                  <span key={a.app} className={`worker-agent-chip${a.hooks ? "" : " missing-hooks"}`}>
                    <span>{a.app}</span>
                    {a.version && <span className="mono-s muted">{a.version}</span>}
                    <span className={`run-chip run-${a.hooks ? "working" : "warn"} where-kind-chip`}>
                      {a.hooks ? "hooks ok" : "hooks missing"}
                    </span>
                  </span>
                ))}
              </span>
            </dd>
          </>
        )}
        {tools.length > 0 && (
          <>
            <dt>tools</dt>
            <dd>
              <span className="worker-chips">
                {tools.map((t) => (
                  <span key={t} className="run-chip run-idle">
                    {t}
                  </span>
                ))}
              </span>
            </dd>
          </>
        )}
        {repos.length > 0 && (
          <>
            <dt>repos</dt>
            <dd>{repos.join(", ")}</dd>
          </>
        )}
        {(report?.rex_backend || runtimes.length > 0) && (
          <>
            <dt>rex</dt>
            <dd>
              {report?.rex_backend ? (
                <>
                  <span>{report.rex_backend}</span>
                  {report.rex_reason && <span className="muted"> ({report.rex_reason})</span>}
                  {runtimes.length > 0 && <span className="muted"> · {runtimes.map(runtimeSummary).join("; ")}</span>}
                </>
              ) : (
                runtimes.map(runtimeSummary).join("; ")
              )}
            </dd>
          </>
        )}
        {w.link && (
          <>
            <dt>link</dt>
            <dd>
              {linkSummary(w.link)}
              {w.link.last_register_at ? ` · registered ${since(w.link.last_register_at)}` : ""}
            </dd>
          </>
        )}
        <dt>heard</dt>
        <dd>{w.last_seen_at ? since(w.last_seen_at) : w.observation.quality === "current" ? "just now" : "never"}</dd>
        <dt>worker</dt>
        <dd className="mono-s">{w.worker}</dd>
      </dl>

      {attempts.length === 0 ? (
        <p className="muted small">Nothing runs on it now.</p>
      ) : (
        <ul className="worker-attempts">
          {attempts.map((a) => {
            const seen = seenNote(a);
            return (
              <li key={a.alias}>
                <a className="worker-attempt" href={runHref(a.alias)}>
                  <span className="run-alias">{a.alias.split("/")[0]}</span>
                  <span>{attemptShort(a)}</span>
                  <span className={`run-phase run-phase-${a.phase}`}>{a.phase.replace(/_/g, " ")}</span>
                  {a.held && <span className="run-chip run-warn where-kind-chip">held</span>}
                  {a.block && <span className="mono-s muted">{a.block}</span>}
                  {seen && <span className="muted small">seen: {seen}</span>}
                </a>
              </li>
            );
          })}
        </ul>
      )}

      {panel?.kind === "action" ? (
        <WorkerCommandForm key={panel.action} w={w} action={panel.action} onBack={() => setPanel(null)} onDone={done} />
      ) : panel?.kind === "config" ? (
        <WorkerConfigPanel
          w={w}
          onBack={() => setPanel(null)}
          onChanged={() => {
            reload();
            void runBook.pullChanges().catch(() => {});
            onChanged();
          }}
        />
      ) : panel?.kind === "grant" ? (
        <WorkerGrantForm w={w} hostPools={hostPools} onBack={() => setPanel(null)} onDone={done} />
      ) : panel?.kind === "rotate" ? (
        <WorkerRotateFlow w={w} onBack={() => setPanel(null)} onDone={done} />
      ) : (
        (canConfig || canGrant || canRotate || acts.length > 0) && (
          <div className="run-actions">
            {canConfig && (
              <button className="btn btn-small" onClick={() => setPanel({ kind: "config" })}>
                Configure
              </button>
            )}
            {canGrant && (
              <button className="btn btn-small" onClick={() => setPanel({ kind: "grant" })}>
                Edit grant
              </button>
            )}
            {canRotate && (
              <button className="btn btn-small" onClick={() => setPanel({ kind: "rotate" })}>
                Rotate key
              </button>
            )}
            {acts.map((a) => (
              <button key={a} className={`btn btn-small${a === "revoke" ? " worker-revoke" : ""}`} onClick={() => setPanel({ kind: "action", action: a })}>
                {workerActionView(w, a).label}
              </button>
            ))}
          </div>
        )
      )}
    </div>
  );
}

// ---- centralized per-worker configuration (`GET`/`PATCH /api/v1/workers/{id}/config`) ----

type CheckoutRow = { repo: string; path: string };

type ConfigDraft = {
  slots: string;
  min_disk_mb: string;
  register_deadline_s: string;
  rex: string;
  power_keep_awake: boolean;
  power_on_battery: boolean;
  report_unmanaged: boolean;
  checkouts: CheckoutRow[];
  allowed_folders: string[];
  path_dirs: string[];
};

function draftFromConfigView(view: WorkerConfigView): ConfigDraft {
  const eff = view.effective;
  const desCheckouts = view.desired.checkouts ?? {};
  const checkouts = Object.entries(desCheckouts)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([repo, path]) => ({ repo, path }));
  return {
    slots: String(eff.slots ?? 0),
    min_disk_mb: String(eff.min_disk_mb ?? 2048),
    register_deadline_s: String(eff.register_deadline_s ?? 60),
    rex: eff.rex ?? "auto",
    power_keep_awake: eff.power_keep_awake ?? true,
    power_on_battery: eff.power_on_battery ?? false,
    report_unmanaged: eff.report_unmanaged ?? true,
    checkouts,
    allowed_folders: [...(eff.allowed_folders ?? [])],
    path_dirs: [...(eff.path_dirs ?? [])],
  };
}

function buildConfigPatch(view: WorkerConfigView, draft: ConfigDraft): { patch: WorkerConfigPatch; problem: string | null } {
  const base = draftFromConfigView(view);
  const locked = new Set(view.locked_keys);
  const patch: WorkerConfigPatch = {};

  const parseIntField = (raw: string, label: string): { n?: number; err?: string } => {
    const t = raw.trim();
    if (!t || !/^\d+$/.test(t)) return { err: `${label} must be a whole number.` };
    return { n: Number(t) };
  };

  if (!locked.has("slots") && draft.slots.trim() !== base.slots) {
    const r = parseIntField(draft.slots, "Slots");
    if (r.err) return { patch, problem: r.err };
    patch.slots = r.n;
  }
  if (!locked.has("min_disk_mb") && draft.min_disk_mb.trim() !== base.min_disk_mb) {
    const r = parseIntField(draft.min_disk_mb, "Min free disk");
    if (r.err) return { patch, problem: r.err };
    patch.min_disk_mb = r.n;
  }
  if (!locked.has("register_deadline_s") && draft.register_deadline_s.trim() !== base.register_deadline_s) {
    const r = parseIntField(draft.register_deadline_s, "Register deadline");
    if (r.err) return { patch, problem: r.err };
    patch.register_deadline_s = r.n;
  }
  if (!locked.has("rex") && draft.rex !== base.rex) {
    patch.rex = draft.rex;
  }
  if (!locked.has("power_keep_awake") && draft.power_keep_awake !== base.power_keep_awake) {
    patch.power_keep_awake = draft.power_keep_awake;
  }
  if (!locked.has("power_on_battery") && draft.power_on_battery !== base.power_on_battery) {
    patch.power_on_battery = draft.power_on_battery;
  }
  if (!locked.has("report_unmanaged") && draft.report_unmanaged !== base.report_unmanaged) {
    patch.report_unmanaged = draft.report_unmanaged;
  }
  if (!locked.has("checkouts")) {
    const cleanRows = draft.checkouts
      .map((r) => ({ repo: r.repo.trim().toLowerCase(), path: r.path.trim() }))
      .filter((r) => r.repo || r.path);
    const baseClean = base.checkouts.map((r) => ({ repo: r.repo.trim().toLowerCase(), path: r.path.trim() }));
    if (JSON.stringify(cleanRows) !== JSON.stringify(baseClean)) {
      if (cleanRows.length === 0) {
        patch.checkouts = null;
      } else {
        const map: Record<string, string> = {};
        for (const r of cleanRows) map[r.repo] = r.path;
        patch.checkouts = map;
      }
    }
  }
  if (!locked.has("allowed_folders")) {
    const clean = draft.allowed_folders.map((s) => s.trim()).filter(Boolean);
    const baseClean = base.allowed_folders.map((s) => s.trim()).filter(Boolean);
    if (JSON.stringify(clean) !== JSON.stringify(baseClean)) {
      patch.allowed_folders = clean;
    }
  }
  if (!locked.has("path_dirs")) {
    const clean = draft.path_dirs.map((s) => s.trim()).filter(Boolean);
    const baseClean = base.path_dirs.map((s) => s.trim()).filter(Boolean);
    if (JSON.stringify(clean) !== JSON.stringify(baseClean)) {
      patch.path_dirs = clean;
    }
  }

  return { patch, problem: workerConfigPatchProblem(patch) };
}

function WorkerConfigPanel({ w, onBack, onChanged }: { w: WorkerView; onBack: () => void; onChanged: () => void }) {
  const toast = useToast();
  const [view, setView] = useState<WorkerConfigView | null>(null);
  const [draft, setDraft] = useState<ConfigDraft | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<Exclude<WorkerConfigSent, { kind: "done" }> | null>(null);
  const idRef = useRef<{ key: string; id: string } | null>(null);

  const load = async (resetDraft: boolean) => {
    setLoading((prev) => prev || !view);
    const res = await getWorkerConfig(fetchV1, w.worker);
    setLoading(false);
    if (res.ok) {
      setView(res.view);
      setLoadErr(null);
      if (resetDraft) setDraft(draftFromConfigView(res.view));
    } else {
      setLoadErr(res.message);
    }
  };

  useEffect(() => {
    void load(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [w.worker]);

  // Keep sync status live when the worker reports applying a pushed revision.
  const appliedRev = w.config_report?.applied_revision;
  const desiredRev = w.config?.revision;
  useEffect(() => {
    if (!view || busy) return;
    if (appliedRev != null && view.report?.applied_revision !== appliedRev) {
      void load(false);
    } else if (desiredRev != null && view.revision !== desiredRev) {
      void load(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [appliedRev, desiredRev]);

  if (loading && !view) {
    return (
      <div className="worker-cfg">
        <p className="muted small">Reading configuration for {w.label}…</p>
      </div>
    );
  }
  if (loadErr && !view) {
    return (
      <div className="worker-cfg">
        <div className="set-err">{loadErr}</div>
        <div className="run-form-foot">
          <button className="btn btn-small" onClick={onBack}>
            Back
          </button>
          <button className="btn btn-small" onClick={() => void load(true)}>
            Retry
          </button>
        </div>
      </div>
    );
  }
  if (!view || !draft) return null;

  const sync = workerConfigSyncStatus({ desired: view.desired, report: view.report });
  const { patch, problem } = buildConfigPatch(view, draft);
  const dirtyKeys = Object.keys(patch) as WorkerConfigKey[];
  const dirty = dirtyKeys.length > 0;
  const localCheckouts = Object.entries(view.report?.local?.checkouts ?? {}).sort(([a], [b]) => a.localeCompare(b));
  const ceiling = view.report?.slots_ceiling;

  const sendPatch = async (sendBody: WorkerConfigPatch, toastWords: string) => {
    if (busy) return;
    const key = JSON.stringify([view.worker, view.revision, sendBody]);
    if (idRef.current?.key !== key) idRef.current = { key, id: newCommandId() };
    setBusy(true);
    setSaid(null);
    const out = await patchWorkerConfig(fetchV1, view.worker, view.revision, sendBody, idRef.current.id);
    setBusy(false);
    if (out.kind === "done") {
      setView(out.view);
      setDraft(draftFromConfigView(out.view));
      toast(toastWords);
      onChanged();
      return;
    }
    if (out.kind === "stale" && out.view) {
      setView(out.view);
      setDraft(draftFromConfigView(out.view));
    }
    setSaid(out);
  };

  const resetKey = (key: WorkerConfigKey, label: string) =>
    void sendPatch({ [key]: null }, `Reset ${label} on ${view.label} to worker local.`);

  const saveAll = () => {
    if (!dirty || problem || busy) return;
    void sendPatch(patch, `Updated configuration for ${view.label} (rev ${view.revision + 1}).`);
  };

  const renderHead = (key: WorkerConfigKey, title: string, hint?: string) => {
    const src = workerConfigKeySource(view, key);
    return (
      <div className="worker-cfg-item-head">
        <span className="worker-cfg-title">{title}</span>
        <span className={`run-chip run-${workerConfigSourceTone(src)} where-kind-chip`}>{workerConfigSourceLabel(src)}</span>
        {hint && <span className="worker-cfg-meta">{hint}</span>}
        {src === "control_plane" && (
          <button
            type="button"
            className="btn btn-small worker-cfg-reset"
            disabled={busy}
            onClick={() => resetKey(key, title.toLowerCase())}
          >
            Reset to worker local
          </button>
        )}
      </div>
    );
  };

  const isLocked = (key: WorkerConfigKey) => view.locked_keys.includes(key);

  return (
    <div className="worker-cfg" role="group" aria-label={`Configuration for ${view.label}`}>
      <div className="worker-cfg-head">
        <strong>Configuration for {view.label}</strong>
        <span className={`run-chip run-${sync.tone}`}>{sync.label}</span>
        {sync.detail && <span className="muted small">{sync.detail}</span>}
        <span className="spacer" />
        <span className="mono-s muted">rev {view.revision}</span>
      </div>
      <p className="muted small" style={{ margin: 0 }}>
        Control-plane changes apply live without restarting {view.label}. Locked keys stay pinned to the worker's local{" "}
        <span className="mono-s">worker.json</span>.
      </p>

      {ceiling != null && (
        <div className="callout callout-blocked" role="status" style={{ margin: 0 }}>
          This worker enforces a local <span className="mono-s">slots_ceiling = {ceiling}</span>. Effective slots will never exceed {ceiling}.
        </div>
      )}

      {said && (
        <div className={said.kind === "stale" ? "callout callout-blocked run-said" : "set-err run-said"} role={said.kind === "stale" ? "status" : "alert"}>
          {said.message}
        </div>
      )}

      <div className="worker-cfg-list">
        {/* Slots */}
        <div className="worker-cfg-item">
          {renderHead("slots", "Slots", "0 = unlimited")}
          <div className="worker-cfg-inline">
            <input
              className="set-input run-input worker-cfg-num"
              inputMode="numeric"
              disabled={busy || isLocked("slots")}
              value={draft.slots}
              onChange={(e) => setDraft({ ...draft, slots: e.target.value })}
            />
            {ceiling != null && view.desired.slots != null && (view.desired.slots === 0 || view.desired.slots > ceiling) && (
              <span className="worker-cfg-meta">
                desired {view.desired.slots === 0 ? "unlimited" : view.desired.slots}, clamped to {view.effective.slots}
              </span>
            )}
            {isLocked("slots") && <span className="worker-cfg-meta">Pinned locally in worker.json</span>}
          </div>
        </div>

        {/* Min free disk */}
        <div className="worker-cfg-item">
          {renderHead("min_disk_mb", "Min free disk (MB)", "default 2048 MB")}
          <div className="worker-cfg-inline">
            <input
              className="set-input run-input worker-cfg-num"
              inputMode="numeric"
              disabled={busy || isLocked("min_disk_mb")}
              value={draft.min_disk_mb}
              onChange={(e) => setDraft({ ...draft, min_disk_mb: e.target.value })}
            />
            {isLocked("min_disk_mb") && <span className="worker-cfg-meta">Pinned locally in worker.json</span>}
          </div>
        </div>

        {/* Register deadline */}
        <div className="worker-cfg-item">
          {renderHead("register_deadline_s", "Register deadline (s)", "10–600 s, default 60 s")}
          <div className="worker-cfg-inline">
            <input
              className="set-input run-input worker-cfg-num"
              inputMode="numeric"
              disabled={busy || isLocked("register_deadline_s")}
              value={draft.register_deadline_s}
              onChange={(e) => setDraft({ ...draft, register_deadline_s: e.target.value })}
            />
            {isLocked("register_deadline_s") && <span className="worker-cfg-meta">Pinned locally in worker.json</span>}
          </div>
        </div>

        {/* Rex backend */}
        <div className="worker-cfg-item">
          {renderHead(
            "rex",
            "Rex backend",
            view.report?.rex_backend ? `active: ${view.report.rex_backend}${view.report.rex_reason ? ` (${view.report.rex_reason})` : ""}` : undefined,
          )}
          <div className="worker-cfg-inline">
            <select
              className="set-input run-input worker-cfg-num"
              disabled={busy || isLocked("rex")}
              value={draft.rex}
              onChange={(e) => setDraft({ ...draft, rex: e.target.value })}
            >
              <option value="auto">auto</option>
              <option value="api">api</option>
              <option value="cli">cli</option>
            </select>
            {isLocked("rex") && <span className="worker-cfg-meta">Pinned locally in worker.json</span>}
          </div>
        </div>

        {/* Keep awake */}
        <div className="worker-cfg-item">
          {renderHead("power_keep_awake", "Keep Mac awake while running", "default on")}
          <label className="run-check" style={{ margin: 0 }}>
            <input
              type="checkbox"
              disabled={busy || isLocked("power_keep_awake")}
              checked={draft.power_keep_awake}
              onChange={(e) => setDraft({ ...draft, power_keep_awake: e.target.checked })}
            />
            <span className="small">{draft.power_keep_awake ? "Enabled" : "Disabled"}</span>
          </label>
        </div>

        {/* Keep awake on battery */}
        <div className="worker-cfg-item">
          {renderHead("power_on_battery", "Keep awake on battery", "default off")}
          <label className="run-check" style={{ margin: 0 }}>
            <input
              type="checkbox"
              disabled={busy || isLocked("power_on_battery")}
              checked={draft.power_on_battery}
              onChange={(e) => setDraft({ ...draft, power_on_battery: e.target.checked })}
            />
            <span className="small">{draft.power_on_battery ? "Enabled" : "Disabled"}</span>
          </label>
        </div>

        {/* Report unmanaged local Rex panes */}
        <div className="worker-cfg-item">
          {renderHead("report_unmanaged", "Report local Rex agent panes", "default on · auto-docket & remote prompts")}
          <label className="run-check" style={{ margin: 0 }}>
            <input
              type="checkbox"
              disabled={busy || isLocked("report_unmanaged")}
              checked={draft.report_unmanaged}
              onChange={(e) => setDraft({ ...draft, report_unmanaged: e.target.checked })}
            />
            <span className="small">{draft.report_unmanaged ? "Enabled" : "Disabled"}</span>
          </label>
        </div>

        {/* Local repo checkouts */}
        <div className="worker-cfg-item">
          {renderHead("checkouts", "Local repo checkouts", "owner/name -> local path on worker")}
          {localCheckouts.length > 0 && (
            <div className="worker-cfg-meta">
              Worker local checkouts:{" "}
              {localCheckouts.map(([repo, p], i) => (
                <span key={repo} className="mono-s">
                  {i > 0 ? ", " : ""}
                  {repo}={p}
                </span>
              ))}
            </div>
          )}
          {draft.checkouts.map((row, idx) => (
            <div key={idx} className="worker-cfg-kv-row">
              <input
                className="set-input run-input worker-cfg-kv-key mono-s"
                placeholder="owner/name"
                disabled={busy || isLocked("checkouts")}
                value={row.repo}
                onChange={(e) => {
                  const next = [...draft.checkouts];
                  next[idx] = { ...row, repo: e.target.value };
                  setDraft({ ...draft, checkouts: next });
                }}
              />
              <input
                className="set-input run-input worker-cfg-kv-val mono-s"
                placeholder="/Users/jordan/git/owner/name"
                disabled={busy || isLocked("checkouts")}
                value={row.path}
                onChange={(e) => {
                  const next = [...draft.checkouts];
                  next[idx] = { ...row, path: e.target.value };
                  setDraft({ ...draft, checkouts: next });
                }}
              />
              <button
                type="button"
                className="btn btn-small"
                disabled={busy || isLocked("checkouts")}
                onClick={() => setDraft({ ...draft, checkouts: draft.checkouts.filter((_, i) => i !== idx) })}
              >
                Remove
              </button>
            </div>
          ))}
          {!isLocked("checkouts") && (
            <div>
              <button
                type="button"
                className="btn btn-small"
                disabled={busy}
                onClick={() => setDraft({ ...draft, checkouts: [...draft.checkouts, { repo: "", path: "" }] })}
              >
                + Add checkout override
              </button>
            </div>
          )}
        </div>

        {/* Allowed folders */}
        <div className="worker-cfg-item">
          {renderHead("allowed_folders", "Allowed folders", "empty = any owner folder")}
          {draft.allowed_folders.map((folder, idx) => (
            <div key={idx} className="worker-cfg-kv-row">
              <input
                className="set-input run-input worker-cfg-kv-val mono-s"
                placeholder="/Users/jordan/git"
                disabled={busy || isLocked("allowed_folders")}
                value={folder}
                onChange={(e) => {
                  const next = [...draft.allowed_folders];
                  next[idx] = e.target.value;
                  setDraft({ ...draft, allowed_folders: next });
                }}
              />
              <button
                type="button"
                className="btn btn-small"
                disabled={busy || isLocked("allowed_folders")}
                onClick={() => setDraft({ ...draft, allowed_folders: draft.allowed_folders.filter((_, i) => i !== idx) })}
              >
                Remove
              </button>
            </div>
          ))}
          {!isLocked("allowed_folders") && (
            <div>
              <button
                type="button"
                className="btn btn-small"
                disabled={busy}
                onClick={() => setDraft({ ...draft, allowed_folders: [...draft.allowed_folders, ""] })}
              >
                + Add allowed folder
              </button>
            </div>
          )}
        </div>

        {/* Extra PATH dirs */}
        <div className="worker-cfg-item">
          {renderHead("path_dirs", "Extra PATH dirs", "prepended to worker agent PATH")}
          {draft.path_dirs.map((dir, idx) => (
            <div key={idx} className="worker-cfg-kv-row">
              <input
                className="set-input run-input worker-cfg-kv-val mono-s"
                placeholder="/opt/homebrew/bin"
                disabled={busy || isLocked("path_dirs")}
                value={dir}
                onChange={(e) => {
                  const next = [...draft.path_dirs];
                  next[idx] = e.target.value;
                  setDraft({ ...draft, path_dirs: next });
                }}
              />
              <button
                type="button"
                className="btn btn-small"
                disabled={busy || isLocked("path_dirs")}
                onClick={() => setDraft({ ...draft, path_dirs: draft.path_dirs.filter((_, i) => i !== idx) })}
              >
                Remove
              </button>
            </div>
          ))}
          {!isLocked("path_dirs") && (
            <div>
              <button
                type="button"
                className="btn btn-small"
                disabled={busy}
                onClick={() => setDraft({ ...draft, path_dirs: [...draft.path_dirs, ""] })}
              >
                + Add PATH dir
              </button>
            </div>
          )}
          {isLocked("path_dirs") && <span className="worker-cfg-meta">Locked locally in worker.json — remote updates are ignored.</span>}
        </div>
      </div>

      {problem && <p className="muted small run-why-not">{problem}</p>}

      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onBack}>
          Close
        </button>
        {dirty && (
          <button className="btn btn-small" disabled={busy} onClick={() => setDraft(draftFromConfigView(view))}>
            Discard
          </button>
        )}
        <button className="btn btn-small btn-primary" disabled={!dirty || !!problem || busy} onClick={saveAll}>
          {busy ? "Saving…" : "Save changes"}
        </button>
      </div>
    </div>
  );
}

/** Edit a worker's grant: pools, labels, projects, roles, max slots. */
function WorkerGrantForm({
  w: shown,
  hostPools,
  onBack,
  onDone,
}: {
  w: WorkerView;
  hostPools: string[];
  onBack: () => void;
  onDone: () => void;
}) {
  const toast = useToast();
  const [w, setW] = useState(shown);
  const [ask, setAsk] = useState<GrantAsk>(() => grantAskFrom(shown));
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<Exclude<WorkerSent, { kind: "done" }> | null>(null);
  const id = useRef<{ key: string; id: string } | null>(null);

  const allPools = Array.from(new Set([...hostPools, ...ask.pools])).sort();
  const problem = grantProblem(ask);
  const ready = !problem && !busy;

  const send = async () => {
    if (!ready) return;
    const key = JSON.stringify([w.worker, w.enrollment, ask]);
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendGrantCommand(fetchV1, w, ask, id.current.id);
    setBusy(false);
    if (out.kind === "done") {
      toast(`Updated grant for ${out.worker.label}.`);
      onDone();
      return;
    }
    if (out.kind === "stale" && out.worker) {
      setW(out.worker);
      setAsk(grantAskFrom(out.worker));
    }
    setSaid(out);
  };

  const set = (patch: Partial<GrantAsk>) => setAsk((prev) => ({ ...prev, ...patch }));
  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void send();
  };

  return (
    <div className="run-form" role="group" aria-label={`Edit grant for ${w.label}`}>
      {said && (
        <div className={said.kind === "stale" ? "callout callout-blocked run-said" : "set-err run-said"} role={said.kind === "stale" ? "status" : "alert"}>
          {said.message}
        </div>
      )}
      <p className="run-ask">
        <strong>Grant for {w.label}</strong> <span className="muted">Changes apply to new placements; running work continues.</span>
      </p>
      {allPools.length > 0 && (
        <div className="run-field">
          <span className="muted small">Host pools</span>
          <div className="run-seg">
            {allPools.map((pool) => (
              <label key={pool} className={`run-check${ask.pools.includes(pool) ? " on" : ""}`}>
                <input
                  type="checkbox"
                  disabled={busy}
                  checked={ask.pools.includes(pool)}
                  onChange={(e) => set({ pools: e.target.checked ? [...ask.pools, pool] : ask.pools.filter((x) => x !== pool) })}
                />
                <span>{pool}</span>
              </label>
            ))}
          </div>
        </div>
      )}
      <label className="run-field">
        <span className="muted small">Labels (matched by requires label:&lt;name&gt;)</span>
        <input className="set-input run-input" disabled={busy} value={ask.labels} placeholder="gpu, fast" onChange={(e) => set({ labels: e.target.value })} onKeyDown={onEnter} />
      </label>
      <label className="run-field">
        <span className="muted small">Projects (repo patterns: *, owner/*, owner/name)</span>
        <input className="set-input run-input" disabled={busy} value={ask.projects} placeholder="acme/*" onChange={(e) => set({ projects: e.target.value })} onKeyDown={onEnter} />
      </label>
      <div className="run-field">
        <span className="muted small">Roles</span>
        <div className="run-seg">
          {ROLES.map((r) => (
            <label key={r} className={`run-check${ask.roles.includes(r) ? " on" : ""}`}>
              <input
                type="checkbox"
                disabled={busy}
                checked={ask.roles.includes(r)}
                onChange={(e) => set({ roles: e.target.checked ? [...ask.roles, r] : ask.roles.filter((x) => x !== r) })}
              />
              <span>{r}</span>
            </label>
          ))}
        </div>
      </div>
      <label className="run-field">
        <span className="muted small">Slot limit (0 for no limit)</span>
        <input className="set-input run-input" disabled={busy} inputMode="numeric" value={ask.max_slots} placeholder="0" onChange={(e) => set({ max_slots: e.target.value })} onKeyDown={onEnter} />
      </label>
      <label className="run-field">
        <span className="muted small">Reason (optional)</span>
        <input className="set-input run-input" disabled={busy} value={ask.reason} placeholder="Added to mac pool" onChange={(e) => set({ reason: e.target.value })} onKeyDown={onEnter} />
      </label>
      {problem && <p className="muted small run-why-not">{problem}</p>}
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onBack}>
          Back
        </button>
        <button className="btn btn-small btn-primary" disabled={!ready} onClick={() => void send()}>
          {busy ? "Saving…" : "Save grant"}
        </button>
      </div>
    </div>
  );
}

/** Issue a rotation invite (`rotate: true`) for a live worker. Code shown once, never stored. */
function WorkerRotateFlow({ w, onBack, onDone }: { w: WorkerView; onBack: () => void; onDone: () => void }) {
  const toast = useToast();
  const [ttl, setTtl] = useState(TTLS[0].s);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [invited, setInvited] = useState<Invited | null>(null);
  const [copied, setCopied] = useState<"no" | "yes" | "failed">("no");
  const codeEl = useRef<HTMLElement>(null);

  const make = async () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    const res = await sendRotateInvite(fetchV1, w.label, ttl);
    setBusy(false);
    if (res.ok) setInvited(res.invited);
    else setError(res.message);
  };

  if (invited) {
    const words = inviteWords(w.label, invited);
    const copy = (text: string, what: string, el?: HTMLElement | null) =>
      (navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"))).then(
        () => {
          if (what === "code") setCopied("yes");
          toast(what === "code" ? "Copied the code" : "Copied the command");
        },
        () => {
          if (what === "code") setCopied("failed");
          if (el) window.getSelection()?.selectAllChildren(el);
        },
      );
    return (
      <div className="worker-invite worker-code" role="group" aria-label={`Rotation code for ${w.label}`}>
        <p className="run-ask">
          <strong>Rotation code for {w.label}</strong> <span className="muted">· good until {words.until}</span>
        </p>
        <div className="worker-code-row">
          <code ref={codeEl} className="worker-code-text" aria-label="The rotation code">
            {invited.code}
          </code>
          <button className="btn btn-small btn-primary" autoFocus onClick={() => void copy(invited.code, "code", codeEl.current)}>
            {copied === "yes" ? "Copied" : "Copy"}
          </button>
        </div>
        <p className="worker-code-once">
          {copied === "failed" ? "Copying didn't work here: it's selected, so copy it by hand. " : ""}
          {words.once}
        </p>
        <p className="muted small worker-code-on">On {w.label}:</p>
        <CommandLine text={rotateCommand()} onCopy={(t, el) => void copy(t, "command", el)} />
        <p className="muted small">{words.asks}</p>
        <div className="run-form-foot">
          <button
            className="btn btn-small"
            onClick={() => {
              setInvited(null);
              onDone();
            }}
          >
            Done: forget the code
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className="run-form" role="group" aria-label={`Rotate key for ${w.label}`}>
      {error && (
        <div className="set-err run-said" role="alert">
          {error}
        </div>
      )}
      <p className="run-ask">
        <strong>Rotate {w.label}'s key?</strong>{" "}
        <span className="muted">Its current grant and live runs continue. Run `wh worker rotate` on {w.label} and paste the code.</span>
      </p>
      <label className="run-field">
        <span className="muted small">The code works for</span>
        <select className="set-input run-input" disabled={busy} value={ttl} onChange={(e) => setTtl(Number(e.target.value))}>
          {TTLS.map((t) => (
            <option key={t.s} value={t.s}>
              {t.words}
            </option>
          ))}
        </select>
      </label>
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onBack}>
          Back
        </button>
        <button className="btn btn-small btn-primary" disabled={busy} onClick={() => void make()}>
          {busy ? "Making code…" : "Make rotation code"}
        </button>
      </div>
    </div>
  );
}

/**
 * A drain, undrain or revoke, asked once, against the enrollment shown.
 */
function WorkerCommandForm({ w: shown, action, onBack, onDone }: { w: WorkerView; action: WorkerAction; onBack: () => void; onDone: () => void }) {
  const toast = useToast();
  const hub = useHub();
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
      hub.reload();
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

// ---- the runs another control plane placed here (`elsewhere`) ----------------------

function ElsewhereRuns() {
  const { data } = useData<{ elsewhere?: Elsewhere[] }>("/api/v1/runs?status=live&limit=1", followRuns, { every: ELSEWHERE_EVERY });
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
