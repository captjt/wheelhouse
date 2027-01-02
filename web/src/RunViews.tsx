import { useEffect, useRef, useState } from "react";
import { fetchV1, runBook, since, useDocketRuns, useEffects, useRun } from "./book";
import { agentsOn, type Docket } from "./api";
import { EffectChip, EffectDetail } from "./EffectViews";
import { effectKindLabel } from "./effects";
import { IconEye } from "./icons";
import { ago, go, useClock, useHub, useRoute } from "./live";
import { usePane } from "./Pane";
import {
  actionsFor,
  actionView,
  attemptShort,
  canWakeRun,
  CommandIds,
  commandFor,
  commandReady,
  currentAttempt,
  endWords,
  formatBytes,
  groupRunsForDocket,
  resultFileName,
  runResultFilePath,
  runRoleLabel,
  runTone,
  seenNote,
  seenWords,
  sendCommand,
  statusWord,
  wakeRun,
  whyWords,
  type Action,
  type AttemptState,
  type Command,
  type EffectView,
  type ResultView,
  type RunState,
  type Sent,
} from "./runs";
import { Modal, useToast } from "./ui";
import { runDetailPrompts } from "./bindings";
import {
  fetchRunPlacement,
  queueLine,
  queueWords,
  reasonWord,
  slotsRatio,
  stageTone,
  stageWord,
  type CandidateView,
  type Explanation,
  type PermitView,
} from "./placement";
import { PromptCard } from "./Remote";

// A docket's runs: what `wh run ls --docket` and
// `wh run show` say, with the commands a run permits. The runs come from the
// owner API and follow its `run` event: only the run it names is read again.

/** A run's status as a chip, in the CLI's words and the app's colors. */
export function RunChip({ r }: { r: RunState }) {
  if (r.status === "waking") {
    return (
      <span className="run-chip run-progress run-waking">
        <span className="run-waking-dot" aria-hidden />
        {statusWord(r)}
      </span>
    );
  }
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

/** The docket page's Runs: roles as runs, grouped by round when rounds exist, with admitted results and produced effects. */
export function RunsPanel({ d }: { d: Docket }) {
  useClock();
  const route = useRoute();
  const hub = useHub();
  const toast = useToast();
  const { runs, more, resyncing } = useDocketRuns(d.id);
  const { effects } = useEffects(d.id);
  const [open, setOpen] = useState<{ id: string; action?: Action } | null>(null);
  const [openEffect, setOpenEffect] = useState<string | null>(null);
  const [wakingIds, setWakingIds] = useState<Record<string, boolean>>({});
  const [all, setAll] = useState(false);

  const onWake = async (r: RunState) => {
    if (wakingIds[r.run] || r.status === "waking") return;
    setWakingIds((prev) => ({ ...prev, [r.run]: true }));
    const out = await wakeRun(fetchV1, r);
    setWakingIds((prev) => {
      const next = { ...prev };
      delete next[r.run];
      return next;
    });
    if (out.kind === "done") {
      runBook.put(out.run);
      hub.reload();
      toast(`Waking ${out.run.alias}…`);
      return;
    }
    if (out.kind === "stale" && out.run) {
      runBook.put(out.run, null);
    }
    toast(out.message, "error");
  };
  // `#/d/D-57/run/r1` opens r1's detail (the workers view and the Inbox link here).
  const routed = route[0] === "d" && route[1] === d.id && route[2] === "run" && route[3] ? runs?.find((r) => r.alias === `${d.id}/${route[3]}`) : undefined;
  // Quiet by default: a docket with no runs (or a hub that has none to say) shows nothing.
  if (resyncing) return null;
  if (!runs || runs.length === 0) return null;
  const live = runs.filter((r) => r.status !== "ended");
  const ended = runs.filter((r) => r.status === "ended");
  const shown = all ? runs : [...live, ...ended.slice(0, ENDED_SHOWN)];
  const hidden = runs.length - shown.length;
  const detail = open ?? (routed ? { id: routed.run } : null);
  const effectsByRun = new Map<string, EffectView[]>();
  for (const e of effects ?? []) {
    if (!e.run) continue;
    const list = effectsByRun.get(e.run) ?? [];
    list.push(e);
    effectsByRun.set(e.run, list);
  }
  const groups = groupRunsForDocket(shown);
  return (
    <section className="runs" aria-label="Runs">
      <div className="artifacts-head">
        <span className="artifacts-label">Runs</span>
        <span className="muted small">
          {live.length > 0 ? `${live.length} live · ` : ""}
          {runs.length} in all
        </span>
      </div>
      {groups.map((g) => (
        <div key={g.key} className="run-group">
          {g.label && <div className="run-round-head muted small">{g.label}</div>}
          <ul className="run-list">
            {g.runs.map((r) => {
              const a = currentAttempt(r);
              const why = attemptLine(a);
              const qLine = queueLine(r);
              const roleText = runRoleLabel(r);
              const runResults = r.results ?? [];
              const runEffects = effectsByRun.get(r.run) ?? [];
              const showWake = canWakeRun(r) || r.status === "waking";
              const wakingBusy = Boolean(wakingIds[r.run]) || r.status === "waking";
              return (
                <li key={r.run} className={`run-row run-row-${runTone(r)}`}>
                  <div className="run-row-shell">
                    <div className="run-row-head-wrap">
                      <button
                        type="button"
                        className="run-line"
                        onClick={() => setOpen({ id: r.run })}
                        title={`${r.alias}: ${roleText}, run ${r.run.slice(0, 8)}, revision ${r.revision}`}
                      >
                        <span className="run-top">
                          <span className="run-alias">{r.alias}</span>
                          {roleText !== "agent" && <span className="run-role-tag">{roleText}</span>}
                          <RunChip r={r} />
                          {runResults.map((res) => (
                            <span key={`${res.name}-${res.version}`} className="run-chip run-done run-res-chip" title={res.marker}>
                              {res.name} v{res.version}
                            </span>
                          ))}
                          <span className="spacer" />
                          {a?.worker_label && <span className="run-worker">{a.worker_label}</span>}
                          <span className="run-when" title={`requested ${r.created_at}`}>
                            {ago(r.created_at)}
                          </span>
                        </span>
                        {(why || qLine || (r.desired === "cancel" && r.status !== "ended")) && (
                          <span className="run-why">
                            {r.desired === "cancel" && r.status !== "ended" ? "canceling · " : ""}
                            {qLine ?? why}
                          </span>
                        )}
                      </button>
                      {showWake && (
                        <button
                          type="button"
                          className="btn btn-small btn-primary run-wake-btn"
                          disabled={wakingBusy}
                          onClick={() => void onWake(r)}
                          title={wakingBusy ? `Waking ${r.alias}…` : `Wake suspended sandbox ${r.alias}`}
                        >
                          {wakingBusy ? "Waking…" : "Wake"}
                        </button>
                      )}
                    </div>
                    {runEffects.length > 0 && (
                      <div className="run-row-effects">
                        {runEffects.map((ef) => (
                          <button
                            key={ef.effect}
                            type="button"
                            className="run-effect-pill"
                            onClick={() => setOpenEffect(ef.effect)}
                            title={`${effectKindLabel(ef.kind)} · ${ef.target}`}
                          >
                            <span>{effectKindLabel(ef.kind)}</span>
                            <EffectChip state={ef.state} />
                          </button>
                        ))}
                      </div>
                    )}
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      ))}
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
      {openEffect && <EffectDetail key={openEffect} id={openEffect} onClose={() => setOpenEffect(null)} />}
    </section>
  );
}

/** One attempt, as `wh run show` lists it. */
function AttemptRow({
  a,
  current,
  liveState,
  paneTarget,
  onViewPane,
}: {
  a: AttemptState;
  current: boolean;
  liveState?: string | null;
  paneTarget?: string | null;
  onViewPane?: (target: string) => void;
}) {
  const why = whyWords(a);
  const seen = seenWords(a);
  const end = endWords(a);
  const canViewPane =
    Boolean(paneTarget && onViewPane) &&
    a.phase !== "ended" &&
    a.binding?.state !== "released";
  return (
    <li className={`run-attempt${current ? " current" : ""}`}>
      <div className="run-attempt-top">
        <span className="run-alias">{a.alias}</span>
        <span className={`run-phase run-phase-${a.phase}`}>{a.phase.replace(/_/g, " ")}</span>
        {a.worker_label && <span className="run-worker">on {a.worker_label}</span>}
        <span className="spacer" />
        {canViewPane && (
          <button
            type="button"
            className="btn btn-small btn-ghost"
            onClick={() => onViewPane!(paneTarget!)}
            title={`View ${a.alias}'s live pane`}
          >
            <IconEye size={13} /> View pane
          </button>
        )}
      </div>
      <dl className="run-facts">
        {a.binding?.block && (
          <>
            <dt>pane</dt>
            <dd className="mono-s">{a.binding.block}</dd>
          </>
        )}
        {current && liveState && (
          <>
            <dt>live</dt>
            <dd>{liveState}</dd>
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
 * A run in full, as `wh run show` and `wh run why` say it, with what it
 * permits now. Re-reads `GET /api/v1/runs/{run}/placement` whenever a feed
 * change for the run arrives. With `action`, that command's
 * form is open from the start (the Inbox's Retry and Mark lost).
 */
export function RunDetail({ id, action, onClose }: { id: string; action?: Action; onClose: () => void }) {
  useClock();
  const { run: r, seq, resyncing, error } = useRun(id);
  const { effects: docketEffects } = useEffects(r?.docket ?? null);
  const [asking, setAsking] = useState<Action | null>(action ?? null);
  const [openEffect, setOpenEffect] = useState<string | null>(null);
  const [explanation, setExplanation] = useState<Explanation | null>(null);
  const [whyOpen, setWhyOpen] = useState(false);
  const hub = useHub();
  const pane = usePane();
  // Its agent on another Mac, waiting on a permission prompt or blocked without actions.
  const { asks: prompts, notices: promptNotices } = runDetailPrompts(r, hub.state?.attention ?? []);
  const producedEffects = (docketEffects ?? []).filter((e) => e.run === id);
  const docketObj = r ? hub.byId.get(r.docket) : undefined;
  const localBlocks = new Set(agentsOn(docketObj).map((x) => x.block));

  if (openEffect) {
    return <EffectDetail key={openEffect} id={openEffect} onClose={() => setOpenEffect(null)} />;
  }

  // Reset explanation when switching runs so a previous run's explanation never lingers.
  useEffect(() => {
    setExplanation(null);
    setWhyOpen(false);
  }, [id]);

  // Re-read GET /api/v1/runs/{run}/placement on open and whenever a change for the run arrives.
  useEffect(() => {
    if (resyncing) return;
    let live = true;
    void fetchRunPlacement(fetchV1, id).then((res) => {
      if (!live) return;
      setExplanation(res.ok ? res.explanation : null);
    });
    return () => {
      live = false;
    };
  }, [id, seq, r?.revision, resyncing]);

  const fallbackQueue = r ? queueLine(r) : null;

  return (
    <Modal onClose={onClose} className="ask-modal run-modal">
      <div className="nd-head run-head">
        <span className="run-alias">{r?.alias ?? "Run"}</span>
        {r && !resyncing && <RunChip r={r} />}
        <span className="spacer" />
        <button className="btn btn-small btn-ghost run-close" onClick={onClose} aria-label="Close">
          Close
        </button>
      </div>
      <div className="ask-pad run-body">
        {resyncing ? (
          <p className="muted">Syncing changes from the hub…</p>
        ) : !r ? (
          <p className="muted">{error ?? "Reading the run…"}</p>
        ) : (
          <>
            <p className="run-sub muted small">
              {r.role.instance ? `${runRoleLabel(r)} (${r.role.instance})` : runRoleLabel(r)}
              {typeof r.role.round === "number" ? ` · round ${r.role.round}` : ""} on {r.docket}
              {r.project ? ` · ${r.project}` : ""}
              {r.priority ? ` · ${r.priority}` : ""} · requested {since(r.created_at)} · run <span className="mono-s">{r.run.slice(0, 8)}</span>, revision {r.revision}
            </p>
            {r.finish_requested_at && (
              <p className="run-note">Finish requested by controller {since(r.finish_requested_at)}.</p>
            )}
            {r.desired === "cancel" && r.status !== "ended" && <p className="run-note">Canceling: it stops once its pane is shown closed.</p>}
            {explanation ? (
              <ExplanationBlock x={explanation} open={whyOpen} onToggle={() => setWhyOpen((v) => !v)} />
            ) : (
              fallbackQueue && <p className="run-note">{fallbackQueue}</p>
            )}
            {prompts.map((p) => (
              <PromptCard key={`${p.binding}:${p.generation}`} p={p} />
            ))}
            {promptNotices.map((n, i) => (
              <p key={`pn-${i}`} className="run-note">
                {n}
              </p>
            ))}
            <ul className="run-attempts">
              {(r.attempts ?? []).map((a) => {
                const isCur = a.attempt.n === r.current && r.status !== "ended";
                const workerObj = a.worker ? runBook.worker(a.worker) : undefined;
                const isEmbedded = workerObj?.kind === "embedded" || (!!a.binding?.block && localBlocks.has(a.binding.block));
                const paneTarget = a.binding
                  ? isEmbedded
                    ? (a.binding.block ?? a.binding.binding ?? null)
                    : (a.binding.binding ?? a.binding.block ?? null)
                  : null;
                return (
                  <AttemptRow
                    key={a.alias}
                    a={a}
                    current={isCur}
                    liveState={isCur ? r.live?.state : null}
                    paneTarget={paneTarget}
                    onViewPane={(target) => {
                      onClose();
                      pane.view(r.docket, target);
                    }}
                  />
                );
              })}
              {(r.attempts ?? []).length === 0 && <li className="muted small">No attempt yet.</li>}
            </ul>
            {(r.results ?? []).length > 0 && <RunResultsBlock runId={r.run} results={r.results!} />}
            {producedEffects.length > 0 && (
              <div className="run-results">
                <div className="artifacts-head">
                  <span className="artifacts-label">Effects produced</span>
                  <span className="muted small">{producedEffects.length}</span>
                </div>
                <div className="run-row-effects">
                  {producedEffects.map((ef) => (
                    <button
                      key={ef.effect}
                      type="button"
                      className="run-effect-pill"
                      onClick={() => setOpenEffect(ef.effect)}
                      title={ef.op_key}
                    >
                      <span>{effectKindLabel(ef.kind)}</span>
                      <EffectChip state={ef.state} />
                      <span className="muted small">{ef.target}</span>
                    </button>
                  ))}
                </div>
              </div>
            )}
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

/** Admitted role results (`RunState.results`) with inline preview and download links. */
function RunResultsBlock({ runId, results }: { runId: string; results: ResultView[] }) {
  return (
    <div className="run-results" aria-label="Admitted results">
      <div className="artifacts-head">
        <span className="artifacts-label">Results</span>
        <span className="muted small">{results.length} admitted</span>
      </div>
      <ul className="run-result-list">
        {results.map((res) => (
          <li key={`${res.attempt.n}:${res.name}:${res.version}`} className="run-result-card">
            <div className="run-attempt-top">
              <span className="run-alias">{res.name}</span>
              <span className="run-chip run-done">v{res.version}</span>
              <span className="mono-s muted small">{res.marker}</span>
              <span className="spacer" />
              <span className="muted small" title={res.at}>
                {since(res.at)}
              </span>
            </div>
            {res.files.length > 0 && (
              <ul className="run-result-files">
                {res.files.map((f) => (
                  <li key={`${f.path}:${f.digest}`} className="run-result-file">
                    <a
                      className="run-result-link mono-s"
                      href={runResultFilePath(runId, f.digest)}
                      target="_blank"
                      rel="noreferrer"
                      title={`Open ${f.path} (${f.digest})`}
                    >
                      {f.path}
                    </a>
                    <span className="spacer" />
                    <span className="muted small">{formatBytes(f.bytes)}</span>
                    <a
                      className="btn btn-small btn-ghost run-result-dl"
                      href={runResultFilePath(runId, f.digest, true)}
                      download={resultFileName(f.path)}
                      title={`Download ${resultFileName(f.path)}`}
                    >
                      Download
                    </a>
                  </li>
                ))}
              </ul>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

/** Placement explanation: stage, one line, queue position, and "Why" folding candidates & permits. */
function ExplanationBlock({ x, open, onToggle }: { x: Explanation; open: boolean; onToggle: () => void }) {
  const candidates = x.candidates ?? [];
  const permits = x.permits ?? [];
  const hasWhy = candidates.length > 0 || permits.length > 0;
  return (
    <div className="run-explain" aria-label="Placement explanation">
      <div className="run-explain-head">
        <span className={`run-chip run-${stageTone(x.stage)}`}>{stageWord(x.stage)}</span>
        <span className="run-explain-text">{x.text}</span>
        {hasWhy && (
          <button type="button" className="btn btn-small btn-ghost run-why-btn" aria-expanded={open} onClick={onToggle}>
            {open ? "Hide why" : "Why"}
          </button>
        )}
      </div>
      {x.queue && <div className="run-explain-queue muted small">{queueWords(x.queue)}</div>}
      {open && hasWhy && (
        <div className="run-explain-body">
          {candidates.length > 0 && (
            <div className="run-cand-section">
              <div className="muted small run-explain-sub">Candidates</div>
              <ul className="run-cand-list">
                {candidates.map((c) => (
                  <CandidateRow key={`${c.kind}:${c.worker ?? c.label}`} c={c} />
                ))}
              </ul>
            </div>
          )}
          {permits.length > 0 && (
            <div className="run-permit-section">
              <div className="muted small run-explain-sub">Account permits</div>
              <ul className="run-permit-list">
                {permits.map((pm) => (
                  <PermitRow key={pm.account} pm={pm} />
                ))}
              </ul>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

function CandidateRow({ c }: { c: CandidateView }) {
  const ratio = slotsRatio(c.slots);
  const reasons = (c.reasons ?? []).map(reasonWord).join(", ");
  return (
    <li className={`run-cand-row${c.chosen ? " chosen" : ""}${c.eligible ? " eligible" : ""}`}>
      <div className="run-cand-top">
        <span className="run-cand-label">{c.label}</span>
        {c.kind === "pool" && <span className="run-chip run-idle where-kind-chip">pool</span>}
        {c.chosen && <span className="run-chip run-working">chosen</span>}
        {c.eligible ? <span className="run-chip run-done">eligible</span> : <span className="run-chip run-warn">ineligible</span>}
        <span className="spacer" />
        <span className="run-cand-slots mono-s">{ratio ?? "no limit"}</span>
        {c.eligible && <span className="run-cand-score muted small">score {c.score}</span>}
      </div>
      {!c.eligible && reasons && <div className="run-cand-reasons muted small">{reasons}</div>}
    </li>
  );
}

function PermitRow({ pm }: { pm: PermitView }) {
  const full = pm.charged >= pm.max;
  return (
    <li className="run-permit-row">
      <span className="run-permit-name">{pm.account}</span>
      <span className={`run-chip run-${full ? "warn" : "working"}`}>
        {pm.charged} of {pm.max}
      </span>
    </li>
  );
}

/** The run's `permitted` list as buttons; Wake fires one-click directly. */
function RunActions({ r, onPick }: { r: RunState; onPick: (a: Action) => void }) {
  const toast = useToast();
  const hub = useHub();
  const [waking, setWaking] = useState(false);

  const onWake = async () => {
    if (waking || r.status === "waking") return;
    setWaking(true);
    const out = await wakeRun(fetchV1, r);
    setWaking(false);
    if (out.kind === "done") {
      runBook.put(out.run);
      hub.reload();
      toast(`Waking ${out.run.alias}…`);
      return;
    }
    if (out.kind === "stale" && out.run) {
      runBook.put(out.run, null);
    }
    toast(out.message, "error");
  };

  if (!r.permitted) return <p className="muted small">Reading what it permits…</p>;
  const acts = actionsFor(r);
  const showWakingPill = r.status === "waking" && !acts.some((a) => a.action === "wake");
  if (acts.length === 0 && !showWakingPill) return <p className="muted small run-none">Nothing to do on it now.</p>;
  return (
    <div className="run-actions">
      {showWakingPill && (
        <button type="button" className="btn btn-small" disabled>
          Waking…
        </button>
      )}
      {acts.map((a, i) =>
        a.action === "wake" ? (
          <button
            key={a.action}
            type="button"
            autoFocus={i === 0}
            className="btn btn-small btn-primary"
            disabled={waking || r.status === "waking"}
            onClick={() => void onWake()}
          >
            {waking || r.status === "waking" ? "Waking…" : a.label}
          </button>
        ) : (
          <button
            key={a.action}
            type="button"
            autoFocus={i === 0}
            className={`btn btn-small${a.action === "retry" ? " btn-primary" : ""}`}
            onClick={() => onPick(a.action)}
          >
            {a.label}
          </button>
        ),
      )}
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
      // Its attention item may go with it.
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
