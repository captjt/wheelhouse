import { useEffect, useMemo, useRef, useState } from "react";
import { fetchV1, runBook, since, useEffectDetail, useEffects } from "./book";
import type { Docket } from "./api";
import {
  effectActionView,
  effectCommandDraft,
  effectCommandReady,
  effectFilterMatches,
  effectGuidance,
  effectHasChildren,
  effectKindLabel,
  effectNeedsAttention,
  effectPermittedActions,
  effectStateLabel,
  effectTone,
  MAX_EFFECT_SENDS,
  orderEffects,
  receiptSummary,
  sendEffectCommand,
  type EffectCommandDraft,
  type EffectCommandSent,
  type EffectFilter,
} from "./effects";
import { docketFrom } from "./hubs";
import { ago, go, useClock, useHub } from "./live";
import { LargeTitle } from "./mobile";
import { newCommandId, runHref, type EffectAction, type EffectView } from "./runs";
import { Modal, useToast } from "./ui";

// Outward effects ledger views (docs/fleet-v2.md §25, §28.4, M4-H):
// standalone Effects list, per-docket Effects panel, and EffectDetail modal
// with lookups, Unknown/Failed plain guidance, and owner commands.

const FILTERS: { id: EffectFilter; label: string }[] = [
  { id: "all", label: "All" },
  { id: "attention", label: "Needs attention" },
  { id: "pending", label: "Pending" },
  { id: "settled", label: "Settled" },
];

export function EffectChip({ state }: { state: EffectView["state"] }) {
  return <span className={`run-chip run-${effectTone(state)}`}>{effectStateLabel(state)}</span>;
}

/** Standalone Effects view (`#/effects` and `#/effects/:id`). */
export function EffectsView({ initialId }: { initialId?: string }) {
  useClock();
  const { effects, resyncing, error, reload } = useEffects();
  const [filter, setFilter] = useState<EffectFilter>("all");
  const [open, setOpen] = useState<{ id: string; action?: EffectAction } | null>(() => (initialId ? { id: initialId } : null));

  useEffect(() => {
    if (initialId) setOpen({ id: initialId });
  }, [initialId]);

  const ordered = useMemo(() => orderEffects(effects ?? []), [effects]);
  const attentionCount = useMemo(() => ordered.filter((e) => effectNeedsAttention(e, ordered)).length, [ordered]);
  const shown = useMemo(() => ordered.filter((e) => effectFilterMatches(e, filter, ordered)), [ordered, filter]);

  return (
    <div className="view effects-view">
      <header className="view-head">
        <span className="view-title">
          Effects <span className="view-count">{ordered.length}</span>
        </span>
        {attentionCount > 0 && <span className="run-chip run-warn m-hide">{attentionCount} need attention</span>}
        <span className="spacer" />
        <button type="button" className="btn btn-small m-hide" onClick={reload}>
          Refresh
        </button>
      </header>
      <LargeTitle title="Effects" count={ordered.length} />

      <div className="effects-scroll">
        <div className="effects-body">
          <p className="muted small effects-lead">
            Outward GitHub writes owned by the single publisher: pushes, pull requests, reviews, comments, and reviewer requests.
          </p>
          <div className="seg seg-text effects-filter" role="tablist" aria-label="Filter effects">
            {FILTERS.map((f) => (
              <button
                key={f.id}
                type="button"
                role="tab"
                aria-selected={filter === f.id}
                className={filter === f.id ? "on" : ""}
                onClick={() => setFilter(f.id)}
              >
                {f.label}
                {f.id === "attention" && attentionCount > 0 ? ` (${attentionCount})` : ""}
              </button>
            ))}
          </div>

          {resyncing ? (
            <p className="muted">Syncing effects from the hub…</p>
          ) : error && !effects ? (
            <div className="set-err">{error}</div>
          ) : !effects ? (
            <p className="muted">Reading effects…</p>
          ) : shown.length === 0 ? (
            <p className="muted">
              {ordered.length === 0 ? "No outward effects recorded yet." : "No effects match this filter."}
            </p>
          ) : (
            <ul className="run-list effect-list" aria-label="Effects">
              {shown.map((e) => (
                <EffectRow key={e.effect} e={e} showDocket onOpen={() => setOpen({ id: e.effect })} />
              ))}
            </ul>
          )}
        </div>
      </div>

      {open && (
        <EffectDetail
          key={open.id}
          id={open.id}
          initialAction={open.action}
          onClose={() => {
            setOpen(null);
            if (initialId) go("/effects");
          }}
        />
      )}
    </div>
  );
}

/** By-docket Effects panel on the Docket page (quiet when empty). */
export function DocketEffectsPanel({ d }: { d: Docket }) {
  useClock();
  const isRemoteDocket = !!docketFrom(d.id);
  const { effects, resyncing } = useEffects(isRemoteDocket ? null : d.id);
  const [open, setOpen] = useState<{ id: string; action?: EffectAction } | null>(null);

  if (isRemoteDocket || resyncing || !effects || effects.length === 0) return null;
  const ordered = orderEffects(effects);
  const needCount = ordered.filter((e) => effectNeedsAttention(e, ordered)).length;

  return (
    <section className="runs effects-section" aria-label="Effects">
      <div className="artifacts-head">
        <span className="artifacts-label">Effects</span>
        <span className="muted small">
          {needCount > 0 ? `${needCount} need attention · ` : ""}
          {ordered.length} in all
        </span>
      </div>
      <ul className="run-list effect-list">
        {ordered.map((e) => (
          <EffectRow key={e.effect} e={e} showDocket={false} onOpen={() => setOpen({ id: e.effect })} />
        ))}
      </ul>
      {open && <EffectDetail key={open.id} id={open.id} initialAction={open.action} onClose={() => setOpen(null)} />}
    </section>
  );
}

function EffectRow({ e, showDocket, onOpen }: { e: EffectView; showDocket: boolean; onOpen: () => void }) {
  const receipt = receiptSummary(e.receipt);
  const guidance = effectGuidance(e);
  const sub =
    e.state === "confirmed" && receipt
      ? `${receipt.text}${receipt.badge ? ` (${receipt.badge})` : ""}`
      : guidance
        ? guidance.body
        : e.detail || e.basis?.detail || null;

  return (
    <li className={`run-row run-row-${effectTone(e.state)} effect-row`}>
      <button type="button" className="run-line effect-line" onClick={onOpen} title={`${e.op_key} · rev ${e.revision}`}>
        <span className="run-top">
          <span className="run-alias">{effectKindLabel(e.kind)}</span>
          <EffectChip state={e.state} />
          {showDocket && <span className="effect-docket-tag mono-s">{e.docket}</span>}
          <span className="effect-target">{e.target}</span>
          <span className="spacer" />
          {e.sends > 0 && <span className="effect-sends">{e.sends} send{e.sends === 1 ? "" : "s"}</span>}
          <span className="run-when" title={`created ${e.created_at}`}>
            {ago(e.updated_at || e.created_at)}
          </span>
        </span>
        {sub && <span className="run-why">{sub}</span>}
      </button>
    </li>
  );
}

/** Full Effect detail modal: Unknown/Failed guidance, facts, lookups, and owner commands (§25.4, §25.9, §28.4). */
export function EffectDetail({
  id,
  initialAction,
  onClose,
}: {
  id: string;
  initialAction?: EffectAction;
  onClose: () => void;
}) {
  useClock();
  const { effect: e, lookups, resyncing, error, reload } = useEffectDetail(id);
  const [asking, setAsking] = useState<EffectAction | null>(initialAction ?? null);
  const [nestedId, setNestedId] = useState<string | null>(null);

  useEffect(() => {
    setAsking(initialAction ?? null);
  }, [id, initialAction]);

  if (nestedId) {
    return <EffectDetail key={nestedId} id={nestedId} onClose={() => setNestedId(null)} />;
  }

  const guidance = e ? effectGuidance(e) : null;
  const receipt = e ? receiptSummary(e.receipt) : null;
  const linkedRun = e?.run ? runBook.run(e.run) : undefined;
  const allEffects = runBook.effects() ?? [];
  const permittedActions = e ? effectPermittedActions(e, allEffects) : [];
  const hasChildren = e ? effectHasChildren(e, allEffects) : false;
  const newestLookups = lookups ? [...lookups].reverse() : [];

  return (
    <Modal onClose={onClose} className="ask-modal run-modal effect-modal">
      <div className="nd-head run-head">
        <span className="run-alias">{e ? effectKindLabel(e.kind) : "Effect"}</span>
        {e && !resyncing && <EffectChip state={e.state} />}
        <span className="spacer" />
        <button type="button" className="btn btn-small btn-ghost run-close" onClick={onClose} aria-label="Close">
          Close
        </button>
      </div>
      <div className="ask-pad run-body">
        {resyncing ? (
          <p className="muted">Syncing changes from the hub…</p>
        ) : !e ? (
          <p className="muted">{error ?? "Reading the effect…"}</p>
        ) : (
          <>
            <p className="run-sub muted small">
              <a href={`#/d/${encodeURIComponent(e.docket)}`} onClick={onClose}>
                {e.docket}
              </a>{" "}
              · {e.controller} · {e.repo} · effect <span className="mono-s">{e.effect.slice(0, 8)}</span>, rev {e.revision} · {since(e.created_at)}
            </p>

            {guidance && (
              <div className={`callout effect-guidance effect-guidance-${guidance.tone}`} role="status">
                <strong>{guidance.headline}</strong>
                <div>{guidance.body}</div>
                <div className="effect-guidance-next">{guidance.next}</div>
              </div>
            )}

            <dl className="run-facts effect-facts">
              <dt>target</dt>
              <dd>{e.target}</dd>
              <dt>op key</dt>
              <dd className="mono-s">{e.op_key}</dd>
              <dt>sends</dt>
              <dd>
                {e.sends} of {MAX_EFFECT_SENDS}
              </dd>
              <dt>payload</dt>
              <dd className="mono-s" title={e.payload}>
                {e.payload.slice(0, 23)}…
              </dd>
              {e.run && (
                <>
                  <dt>run</dt>
                  <dd>
                    {linkedRun ? (
                      <a href={runHref(linkedRun.alias)} onClick={onClose}>
                        {linkedRun.alias}
                      </a>
                    ) : (
                      <span className="mono-s">{e.run.slice(0, 8)}</span>
                    )}
                  </dd>
                </>
              )}
              {e.parent && (
                <>
                  <dt>parent</dt>
                  <dd>
                    <button type="button" className="btn btn-small btn-ghost effect-parent-btn" onClick={() => setNestedId(e.parent!)}>
                      Effect {e.parent.slice(0, 8)}
                    </button>
                  </dd>
                </>
              )}
              {e.basis && (
                <>
                  <dt>basis</dt>
                  <dd>
                    <span className="run-chip run-idle">{e.basis.kind}</span> {e.basis.detail}
                  </dd>
                </>
              )}
              {receipt && (
                <>
                  <dt>receipt</dt>
                  <dd>
                    {receipt.url ? (
                      <a href={receipt.url} target="_blank" rel="noreferrer">
                        {receipt.text}
                      </a>
                    ) : (
                      receipt.text
                    )}
                    {receipt.badge && <> <span className="run-chip run-idle">{receipt.badge}</span></>}
                  </dd>
                </>
              )}
              {e.reason && (
                <>
                  <dt>reason</dt>
                  <dd>{e.reason.replace(/_/g, " ")}</dd>
                </>
              )}
              {e.detail && (
                <>
                  <dt>detail</dt>
                  <dd>{e.detail}</dd>
                </>
              )}
              {e.resolved_by && (
                <>
                  <dt>resolved by</dt>
                  <dd>{e.resolved_by}</dd>
                </>
              )}
              {e.handled_at && (
                <>
                  <dt>handled</dt>
                  <dd>{since(e.handled_at)}</dd>
                </>
              )}
            </dl>

            {newestLookups.length > 0 && (
              <div className="effect-lookups">
                <div className="artifacts-head">
                  <span className="artifacts-label">Recent lookups</span>
                  <span className="muted small">{newestLookups.length}</span>
                </div>
                <ul className="effect-lookup-list">
                  {newestLookups.map((l, idx) => (
                    <li key={`${l.at}-${idx}`} className="effect-lookup-row">
                      <span className={`run-chip run-${l.found === "found" ? "working" : l.found === "failed" ? "error" : "idle"}`}>
                        {l.found}
                      </span>
                      <span className="effect-lookup-detail">{l.detail || (l.found === "absent" ? "Not found on GitHub" : l.found)}</span>
                      <span className="spacer" />
                      <span className="muted small" title={l.at}>
                        {since(l.at)}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            )}

            {asking ? (
              <EffectCommandForm
                key={asking}
                e={e}
                action={asking}
                permitted={permittedActions.includes(asking)}
                hasChildren={hasChildren}
                onDone={() => {
                  setAsking(null);
                  reload();
                }}
              />
            ) : permittedActions.length > 0 ? (
              <div className="run-actions">
                {permittedActions.map((act, i) => {
                  const v = effectActionView(e, act);
                  return (
                    <button
                      key={act}
                      type="button"
                      autoFocus={i === 0}
                      className={`btn btn-small${v.primary ? " btn-primary" : ""}${v.destructive ? " worker-revoke" : ""}`}
                      onClick={() => setAsking(act)}
                    >
                      {v.label}
                    </button>
                  );
                })}
              </div>
            ) : (
              <p className="muted small run-none">No actions available in state {effectStateLabel(e.state)}.</p>
            )}
          </>
        )}
      </div>
    </Modal>
  );
}

function EffectCommandForm({
  e,
  action,
  permitted,
  hasChildren,
  onDone,
}: {
  e: EffectView;
  action: EffectAction;
  permitted: boolean;
  hasChildren: boolean;
  onDone: () => void;
}) {
  const toast = useToast();
  const hub = useHub();
  const [draft, setDraft] = useState<EffectCommandDraft>(() => effectCommandDraft(action));
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<EffectCommandSent | null>(null);
  const idRef = useRef<{ key: string; id: string } | null>(null);

  const view = effectActionView(e, action);
  const requirePrReceipt = e.kind === "pr_create" && hasChildren;
  const ready = effectCommandReady(draft, { requirePrReceipt }) && permitted && !busy;

  const commandIdFor = () => {
    const key = JSON.stringify([e.effect, e.revision, draft]);
    if (idRef.current?.key !== key) idRef.current = { key, id: newCommandId() };
    return idRef.current.id;
  };

  const send = async () => {
    if (!ready) return;
    setBusy(true);
    const out = await sendEffectCommand(fetchV1, e, draft, commandIdFor());
    setBusy(false);
    if (out.kind === "done") {
      runBook.putEffect(out.effect);
      hub.reload();
      toast(`${effectKindLabel(out.effect.kind)}: ${effectStateLabel(out.effect.state)}`);
      onDone();
      return;
    }
    if (out.kind === "stale" && out.effect) {
      const { lookups: _lookups, ...fresh } = out.effect;
      runBook.putEffect(fresh);
    }
    setSaid(out);
  };

  const onEnter = (ev: React.KeyboardEvent) => {
    if (ev.key === "Enter" && !ev.nativeEvent.isComposing && ready) void send();
  };

  return (
    <div className="run-form">
      {said?.kind === "stale" && (
        <div className="callout callout-blocked run-said" role="status">
          {said.message}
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

      {draft.action === "authorize" && (
        <label className="run-field">
          <span className="muted small">Approval note (optional)</span>
          <input
            className="set-input run-input"
            value={draft.reason}
            onChange={(ev) => setDraft({ ...draft, reason: ev.target.value })}
            onKeyDown={onEnter}
            placeholder="Approved after review"
          />
        </label>
      )}

      {draft.action === "resolve" && (
        <>
          <div className="run-seg" role="radiogroup" aria-label="Resolve as">
            {(["confirmed", "failed"] as const).map((as) => (
              <label key={as} className={`run-check${draft.as === as ? " on" : ""}`}>
                <input
                  type="radio"
                  name="effect-resolve-as"
                  checked={draft.as === as}
                  onChange={() => setDraft({ ...draft, as })}
                />
                <span>As {as}</span>
              </label>
            ))}
          </div>
          <label className="run-field">
            <span className="muted small">Reason (required, kept on the record)</span>
            <input
              className="set-input run-input"
              autoFocus
              value={draft.reason}
              onChange={(ev) => setDraft({ ...draft, reason: ev.target.value })}
              onKeyDown={onEnter}
              placeholder="Checked GitHub directly"
            />
          </label>
          {draft.as === "confirmed" && e.kind === "pr_create" && (
            <div className="effect-pr-fields">
              <label className="run-field">
                <span className="muted small">PR number on GitHub ({requirePrReceipt ? "required" : "optional"})</span>
                <input
                  className="set-input run-input"
                  inputMode="numeric"
                  value={draft.prNumber}
                  onChange={(ev) => setDraft({ ...draft, prNumber: ev.target.value })}
                  onKeyDown={onEnter}
                  placeholder="88"
                />
              </label>
              <label className="run-field">
                <span className="muted small">PR URL (optional)</span>
                <input
                  className="set-input run-input"
                  value={draft.prUrl}
                  onChange={(ev) => setDraft({ ...draft, prUrl: ev.target.value })}
                  onKeyDown={onEnter}
                  placeholder={`https://github.com/${e.repo}/pull/88`}
                />
              </label>
              {requirePrReceipt && (
                <p className="muted small">Dependent effects need this PR number before they can proceed.</p>
              )}
            </div>
          )}
        </>
      )}

      {!permitted && !busy && <p className="muted small run-why-not">This effect changed and no longer permits {action}.</p>}
      {draft.action === "resolve" && !draft.as && permitted && (
        <p className="muted small run-why-not">Choose whether the effect confirmed on GitHub or failed.</p>
      )}

      <div className="run-form-foot">
        <button type="button" className="btn btn-small" disabled={busy} onClick={onDone}>
          Back
        </button>
        <button
          type="button"
          className={`btn btn-small${view.primary ? " btn-primary" : ""}${view.destructive ? " worker-revoke" : ""}`}
          disabled={!ready}
          onClick={() => void send()}
        >
          {busy ? "Sending…" : view.label}
        </button>
      </div>
    </div>
  );
}
