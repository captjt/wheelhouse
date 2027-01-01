import { useEffect, useRef, useState } from "react";
import { fetchV1, runBook, since, useProviders, useWorkers } from "./book";
import {
  canEditProviderGrant,
  emptyProviderInvite,
  linkSummary,
  providerActions,
  providerActionView,
  providerDoneWords,
  providerGrantAskFrom,
  providerGrantProblem,
  providerInviteProblem,
  providerPath,
  providerSandboxes,
  ROLES,
  sendProviderCommand,
  sendProviderGrantCommand,
  sendProviderInvite,
  TTLS,
  workerCommandReady,
  type Invited,
  type ProviderGrantAsk,
  type ProviderInviteAsk,
  type ProviderSent,
  type WorkerAction,
} from "./enroll";
import type { Change } from "./follow";
import { useClock, useData, useHub } from "./live";
import { providerOfferWords } from "./pools";
import {
  attemptShort,
  newCommandId,
  providerHealthSummary,
  runHref,
  seenNote,
  slotsWords,
  workerSeen,
  workerTone,
  type ProviderView,
  type WorkerView,
} from "./runs";
import { useToast } from "./ui";

// Sandbox providers (Settings › Providers):
// consumes RunBook's `provider` feed (with GET /api/v1/providers fallback),
// displays provider link status, offered pools, grant, and active sandboxes,
// supports Grant, Drain, Undrain, Revoke (`POST /api/v1/providers/{id}/commands`),
// and invites new providers (`POST /api/v1/workers/invites` with `kind: "provider"`).

const followProviders = (c: Change) => c.runs.size > 0 || c.changesSeq !== null;
const DETAIL_EVERY = 10_000;

export function ProvidersSection({ initialProvider }: { initialProvider?: string }) {
  useClock();
  const { providers: feedProviders, resyncing, error: feedError, reload: reloadFeed } = useProviders();
  const { workers: feedWorkers } = useWorkers();
  const { data: legacyData, error: legacyError, reload: reloadLegacy } = useData<{ providers: ProviderView[] }>(
    feedProviders === undefined && !resyncing ? "/api/v1/providers" : null,
    followProviders,
    { every: DETAIL_EVERY },
  );
  const providers = feedProviders ?? legacyData?.providers;
  const error = feedError ?? legacyError;

  const [open, setOpen] = useState<string | null>(initialProvider ?? null);
  const [inviting, setInviting] = useState(false);

  // Resolve deep links by either provider ID or label (`#/settings/providers/<id-or-label>`).
  useEffect(() => {
    if (!initialProvider) return;
    const hit = providers?.find((p) => p.provider === initialProvider || p.label === initialProvider);
    setOpen(hit ? hit.provider : initialProvider);
  }, [initialProvider, providers]);

  const reloadAll = () => {
    reloadFeed();
    reloadLegacy();
  };

  return (
    <section className="set-section" id="set-providers">
      <div className="set-head">
        <h2>Providers</h2>
        <span className="spacer" />
        {!inviting && (
          <button className="btn btn-small" onClick={() => setInviting(true)}>
            Invite a provider
          </button>
        )}
      </div>
      <p className="set-lead">
        Elastic sandbox providers that offer named pools (<code>&lt;provider&gt;:&lt;template&gt;</code>) and spin up isolated sandboxes on demand.
      </p>

      {inviting && (
        <ProviderInviteFlow
          onDone={() => {
            setInviting(false);
            reloadAll();
          }}
        />
      )}

      {resyncing ? (
        <p className="muted small">Syncing providers from the hub…</p>
      ) : error && !providers ? (
        <div className="set-err">{error}</div>
      ) : !providers ? (
        <p className="muted small">Reading providers…</p>
      ) : providers.length === 0 ? (
        <p className="muted small">No sandbox providers enrolled yet. Invite a provider to offer elastic pools.</p>
      ) : (
        <ul className="worker-list" aria-label="Providers">
          {providers.map((p) => (
            <ProviderRow
              key={p.provider}
              p={p}
              workers={feedWorkers}
              open={open === p.provider}
              onToggle={() => setOpen(open === p.provider ? null : p.provider)}
              onChanged={reloadAll}
            />
          ))}
        </ul>
      )}
    </section>
  );
}

// ---- Invite a provider (`POST /api/v1/workers/invites` with `kind: "provider"`) ----

function ProviderInviteFlow({ onDone }: { onDone: () => void }) {
  const toast = useToast();
  const [ask, setAsk] = useState<ProviderInviteAsk>(() => emptyProviderInvite());
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [invited, setInvited] = useState<{ label: string; data: Invited } | null>(null);
  const [copied, setCopied] = useState<"no" | "yes" | "failed">("no");
  const codeEl = useRef<HTMLElement>(null);

  const set = (patch: Partial<ProviderInviteAsk>) => {
    setError(null);
    setAsk((prev) => ({ ...prev, ...patch }));
  };

  const submit = async () => {
    if (busy) return;
    const problem = providerInviteProblem(ask);
    if (problem) {
      setError(problem);
      return;
    }
    setBusy(true);
    setError(null);
    const res = await sendProviderInvite(fetchV1, ask);
    setBusy(false);
    if (res.ok) setInvited({ label: ask.label.trim(), data: res.invited });
    else setError(res.message);
  };

  if (invited) {
    const until = invited.data.expires_at
      ? invited.data.expires_at.replace("T", " ").replace(/\.\d+Z$/, "Z")
      : "";
    const copy = (text: string, what: string, el?: HTMLElement | null) =>
      (navigator.clipboard?.writeText(text) ?? Promise.reject(new Error("no clipboard"))).then(
        () => {
          if (what === "code") setCopied("yes");
          toast(what === "code" ? "Copied the code" : "Copied");
        },
        () => {
          if (what === "code") setCopied("failed");
          if (el) window.getSelection()?.selectAllChildren(el);
        },
      );
    return (
      <div className="worker-invite worker-code" role="group" aria-label={`Provider invite for ${invited.label}`}>
        <p className="run-ask">
          <strong>Provider invite for {invited.label}</strong> <span className="muted">· good until {until}</span>
        </p>
        <div className="worker-code-row">
          <code ref={codeEl} className="worker-code-text" aria-label="The provider invite code">
            {invited.data.code}
          </code>
          <button
            type="button"
            className="btn btn-small btn-primary"
            autoFocus
            onClick={() => void copy(invited.data.code, "code", codeEl.current)}
          >
            {copied === "yes" ? "Copied" : "Copy"}
          </button>
        </div>
        <p className="worker-code-once">
          {copied === "failed" ? "Copying didn't work here: it's selected, so copy it by hand. " : ""}
          It won't be shown again: Wheelhouse keeps only its hash. Give this one-time code to provider {invited.label} when enrolling against this hub.
        </p>
        <dl className="run-facts">
          <dt>key</dt>
          <dd>
            <span className="mono-s">{invited.data.control?.fingerprint ?? ""}</span>
            <span className="muted"> · this hub's control key fingerprint.</span>
          </dd>
          <dt>server</dt>
          <dd className="mono-s">{invited.data.control?.endpoint || "this hub's tailnet address"}</dd>
        </dl>
        <div className="run-form-foot">
          <button type="button" className="btn btn-small" onClick={onDone}>
            Done: forget the code
          </button>
        </div>
      </div>
    );
  }

  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void submit();
  };

  return (
    <div className="worker-invite" role="group" aria-label="Invite a provider">
      <label className="run-field">
        <span className="muted small">Provider name (for example, yard)</span>
        <input
          className="set-input run-input"
          autoFocus
          disabled={busy}
          value={ask.label}
          placeholder="yard"
          onChange={(e) => set({ label: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Allowed pools (optional: &lt;name&gt;:&lt;template&gt; or template names)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.pools}
          placeholder={ask.label.trim() ? `${ask.label.trim()}:rex-claude` : "yard:rex-claude"}
          onChange={(e) => set({ pools: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Projects it may run (optional: *, owner/*, owner/name)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.projects}
          placeholder="acme/*"
          onChange={(e) => set({ projects: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <div className="run-field">
        <span className="muted small">Roles it may run</span>
        <div className="run-seg">
          {ROLES.map((r) => (
            <label key={r} className={`run-check${ask.roles.includes(r) ? " on" : ""}`}>
              <input
                type="checkbox"
                disabled={busy}
                checked={ask.roles.includes(r)}
                onChange={(e) =>
                  set({ roles: e.target.checked ? [...ask.roles, r] : ask.roles.filter((x) => x !== r) })
                }
              />
              <span>{r}</span>
            </label>
          ))}
        </div>
      </div>
      <label className="run-field">
        <span className="muted small">Labels (optional, matched by requires label:&lt;name&gt;)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.labels}
          placeholder="linux, cloud"
          onChange={(e) => set({ labels: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Slot limit per sandbox (optional; 0 for no limit)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          inputMode="numeric"
          value={ask.max_slots}
          placeholder="4"
          onChange={(e) => set({ max_slots: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">The code works for</span>
        <select
          className="set-input run-input"
          disabled={busy}
          value={ask.ttl_s}
          onChange={(e) => set({ ttl_s: Number(e.target.value) })}
        >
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
        <button type="button" className="btn btn-small" disabled={busy} onClick={onDone}>
          Cancel
        </button>
        <button type="button" className="btn btn-small btn-primary" disabled={busy} onClick={() => void submit()}>
          {busy ? "Making invite…" : "Make provider invite"}
        </button>
      </div>
    </div>
  );
}

// ---- Provider row & detail ----

function ProviderRow({
  p,
  workers,
  open,
  onToggle,
  onChanged,
}: {
  p: ProviderView;
  workers: WorkerView[] | undefined;
  open: boolean;
  onToggle: () => void;
  onChanged: () => void;
}) {
  const sandboxes = providerSandboxes(p, workers);
  const pools = p.pools ?? [];
  const live = p.attempts?.length ?? 0;
  const health = providerHealthSummary(p.health);
  return (
    <li className={`worker-row${open ? " open" : ""}`}>
      <button type="button" className="worker-line" onClick={onToggle} aria-expanded={open}>
        <span className="worker-top">
          <span className="worker-label">{p.label}</span>
          <span className={`run-chip run-${workerTone(p)}`}>{p.state}</span>
          <span className="run-chip run-idle where-kind-chip">{p.kind}</span>
          {health?.chips.map((ch) => (
            <span key={ch.key} className={`run-chip run-${ch.tone} where-kind-chip`} title={ch.title}>
              {ch.label}
            </span>
          ))}
          {pools.map((pool) => (
            <span key={pool.name} className="run-chip run-done where-kind-chip">
              {pool.name}
            </span>
          ))}
          <span className="spacer" />
          <span className="run-when">
            {sandboxes.length} sandbox{sandboxes.length === 1 ? "" : "es"} · {live} live
          </span>
        </span>
        <span className="run-why">
          seen: {workerSeen(p)}
          {p.observation.quality === "unreachable" && p.last_seen_at ? `, last heard ${since(p.last_seen_at)}` : ""}
          {p.link ? ` · ${linkSummary(p.link)}` : " · offline"}
        </span>
      </button>
      {open && <ProviderDetail id={p.provider} fallback={p} workers={workers} onChanged={onChanged} />}
    </li>
  );
}

type ProviderPanel = null | { kind: "action"; action: WorkerAction } | { kind: "grant" };

function ProviderDetail({
  id,
  fallback,
  workers,
  onChanged,
}: {
  id: string;
  fallback: ProviderView;
  workers: WorkerView[] | undefined;
  onChanged: () => void;
}) {
  const { data: liveP, error, reload } = useData<ProviderView>(providerPath(id), "none", { every: DETAIL_EVERY });
  const pSeq = runBook.providerSeq(id);
  const seenSeq = useRef(pSeq);
  useEffect(() => {
    if (pSeq !== seenSeq.current) {
      seenSeq.current = pSeq;
      reload();
    }
  }, [pSeq, reload]);

  const [panel, setPanel] = useState<ProviderPanel>(null);
  const p = liveP ?? fallback;
  if (!p) return <div className="worker-detail muted small">{error ?? "Reading…"}</div>;

  const grantPools = p.grant?.pools ?? [];
  const grantLabels = p.grant?.labels ?? [];
  const grantProjects = p.grant?.projects ?? [];
  const grantRoles = p.grant?.roles ?? [];
  const offeredPools = p.pools ?? [];
  const sandboxes = providerSandboxes(p, workers);
  const attempts = p.attempts ?? [];
  const acts = providerActions(p);
  const canGrant = canEditProviderGrant(p);
  const health = providerHealthSummary(p.health);

  const done = (updated?: ProviderView) => {
    if (updated) runBook.putProvider(updated);
    setPanel(null);
    reload();
    void runBook.pullChanges().catch(() => {});
    onChanged();
  };

  return (
    <div className="worker-detail">
      {p.quarantine_reason && (
        <div className="callout callout-blocked run-said" role="alert">
          Quarantined: {p.quarantine_reason}
        </div>
      )}
      {health && health.banners.length > 0 && (
        <div className="provider-health-banners">
          {health.banners.map((b) => (
            <div
              key={b.key}
              className={`callout ${b.tone === "error" ? "callout-error" : "callout-blocked"} run-said`}
              role="alert"
            >
              <div>
                <strong>{b.headline}</strong>
                <div className="small">{b.detail}</div>
              </div>
            </div>
          ))}
        </div>
      )}
      <dl className="run-facts">
        {p.health && (
          <>
            <dt>health</dt>
            <dd>
              <span className="worker-chips">
                {health?.chips.map((ch) => (
                  <span key={ch.key} className={`run-chip run-${ch.tone}`} title={ch.title}>
                    {ch.label}
                  </span>
                ))}
                {p.health.codex_auth === "ok" && <span className="run-chip run-working">Codex auth OK</span>}
                {p.health.tailscale_socks5_ok === true && <span className="run-chip run-working">Tailscale SOCKS5 OK</span>}
                {p.health.checked_at && <span className="muted small">checked {since(p.health.checked_at)}</span>}
              </span>
            </dd>
          </>
        )}
        <dt>kind</dt>
        <dd>
          {p.kind}
          {p.grant?.trust ? ` · trust ${p.grant.trust}` : ""}
          {p.enrollment ? ` · enrollment ${p.enrollment}` : ""} · rev {p.revision}
        </dd>
        <dt>link</dt>
        <dd>
          {p.link ? (
            <>
              {linkSummary(p.link)}
              {p.link.last_register_at ? ` · registered ${since(p.link.last_register_at)}` : ""}
            </>
          ) : (
            <span className="muted">not connected</span>
          )}
        </dd>
        <dt>grant</dt>
        <dd>
          {grantRoles.length > 0 ? grantRoles.join(", ") : "agent"} ·{" "}
          {grantProjects.length > 0 ? grantProjects.join(", ") : "no projects"}
          {p.grant?.max_slots ? ` · max ${p.grant.max_slots} slots` : ""}
        </dd>
        <dt>allowed pools</dt>
        <dd>
          {grantPools.length > 0 ? (
            <span className="worker-chips">
              {grantPools.map((pool) => (
                <span key={pool} className="run-chip run-progress">
                  {pool}
                </span>
              ))}
            </span>
          ) : (
            <span className="muted">any pool offered by {p.label}</span>
          )}
        </dd>
        {grantLabels.length > 0 && (
          <>
            <dt>labels</dt>
            <dd>
              <span className="worker-chips">
                {grantLabels.map((l) => (
                  <span key={l} className="run-chip run-idle">
                    {l}
                  </span>
                ))}
              </span>
            </dd>
          </>
        )}
        <dt>heard</dt>
        <dd>{p.last_seen_at ? since(p.last_seen_at) : p.observation.quality === "current" ? "just now" : "never"}</dd>
        <dt>provider</dt>
        <dd className="mono-s">{p.provider}</dd>
      </dl>

      <div className="provider-subblock">
        <div className="artifacts-head">
          <span className="artifacts-label">Offered pools</span>
          <span className="muted small">{offeredPools.length}</span>
        </div>
        {offeredPools.length === 0 ? (
          <p className="muted small">This provider isn't offering any pools right now.</p>
        ) : (
          <ul className="run-result-list">
            {offeredPools.map((pool) => {
              const offerText = providerOfferWords(pool.offer);
              return (
                <li key={pool.name} className="run-result-card">
                  <div className="run-attempt-top">
                    <span className="run-alias">{pool.name}</span>
                    <span className="run-chip run-done">offered</span>
                    {pool.offer?.template && <span className="mono-s muted small">{pool.offer.template}</span>}
                    <span className="spacer" />
                    <span className="muted small">rev {pool.revision}</span>
                  </div>
                  {offerText && <div className="muted small">{offerText}</div>}
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <div className="provider-subblock">
        <div className="artifacts-head">
          <span className="artifacts-label">Active sandboxes</span>
          <span className="muted small">{sandboxes.length}</span>
        </div>
        {sandboxes.length === 0 ? (
          <p className="muted small">No active sandboxes right now.</p>
        ) : (
          <ul className="worker-attempts">
            {sandboxes.map((s) => (
              <li key={s.worker}>
                <a className="worker-attempt" href={`#/settings/workers/${encodeURIComponent(s.worker)}`}>
                  <span className="run-alias">{s.label}</span>
                  <span className={`run-chip run-${workerTone(s)}`}>{s.state}</span>
                  <span className="muted small">{slotsWords(s)}</span>
                  <span className="muted small">{s.attempts.length} live</span>
                </a>
              </li>
            ))}
          </ul>
        )}
      </div>

      {attempts.length > 0 && (
        <div className="provider-subblock">
          <div className="artifacts-head">
            <span className="artifacts-label">Active offers & attempts</span>
            <span className="muted small">{attempts.length}</span>
          </div>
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
                    {seen && <span className="muted small">seen: {seen}</span>}
                  </a>
                </li>
              );
            })}
          </ul>
        </div>
      )}

      {panel?.kind === "action" ? (
        <ProviderCommandForm
          key={panel.action}
          p={p}
          action={panel.action}
          onBack={() => setPanel(null)}
          onDone={done}
        />
      ) : panel?.kind === "grant" ? (
        <ProviderGrantForm p={p} onBack={() => setPanel(null)} onDone={done} />
      ) : (
        (canGrant || acts.length > 0) && (
          <div className="run-actions">
            {canGrant && (
              <button type="button" className="btn btn-small" onClick={() => setPanel({ kind: "grant" })}>
                Edit grant
              </button>
            )}
            {acts.map((a) => (
              <button
                type="button"
                key={a}
                className={`btn btn-small${a === "revoke" ? " worker-revoke" : ""}`}
                onClick={() => setPanel({ kind: "action", action: a })}
              >
                {providerActionView(p, a).label}
              </button>
            ))}
          </div>
        )
      )}
    </div>
  );
}

function ProviderGrantForm({
  p: shown,
  onBack,
  onDone,
}: {
  p: ProviderView;
  onBack: () => void;
  onDone: (updated?: ProviderView) => void;
}) {
  const toast = useToast();
  const [p, setP] = useState(shown);
  const [ask, setAsk] = useState<ProviderGrantAsk>(() => providerGrantAskFrom(shown));
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<Exclude<ProviderSent, { kind: "done" }> | null>(null);
  const id = useRef<{ key: string; id: string } | null>(null);

  const problem = providerGrantProblem(p.label, ask);
  const ready = !problem && !busy;

  const set = (patch: Partial<ProviderGrantAsk>) => {
    setSaid(null);
    setAsk((prev) => ({ ...prev, ...patch }));
  };

  const send = async () => {
    if (!ready) return;
    const key = JSON.stringify([p.provider, p.revision, ask]);
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendProviderGrantCommand(fetchV1, p, ask, id.current.id);
    setBusy(false);
    if (out.kind === "done") {
      toast(`Updated grant for provider ${out.provider.label}.`);
      onDone(out.provider);
      return;
    }
    if (out.kind === "stale" && out.provider) {
      setP(out.provider);
      setAsk(providerGrantAskFrom(out.provider));
    }
    setSaid(out);
  };

  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void send();
  };

  return (
    <div className="run-form" role="group" aria-label={`Edit grant for provider ${p.label}`}>
      {said && (
        <div className={said.kind === "stale" ? "callout callout-blocked run-said" : "set-err run-said"} role={said.kind === "stale" ? "status" : "alert"}>
          {said.message}
        </div>
      )}
      <p className="run-ask">
        <strong>Grant for {p.label}</strong>{" "}
        <span className="muted">Applies to new placements; live sandboxes keep running.</span>
      </p>
      <label className="run-field">
        <span className="muted small">Allowed pools ({p.label}:&lt;template&gt;; empty allows any offered pool)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.pools}
          placeholder={`${p.label}:rex-claude`}
          onChange={(e) => set({ pools: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Labels (matched by requires label:&lt;name&gt;)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.labels}
          placeholder="linux, cloud"
          onChange={(e) => set({ labels: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Projects (repo patterns: *, owner/*, owner/name)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.projects}
          placeholder="acme/*"
          onChange={(e) => set({ projects: e.target.value })}
          onKeyDown={onEnter}
        />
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
                onChange={(e) =>
                  set({ roles: e.target.checked ? [...ask.roles, r] : ask.roles.filter((x) => x !== r) })
                }
              />
              <span>{r}</span>
            </label>
          ))}
        </div>
      </div>
      <label className="run-field">
        <span className="muted small">Slot limit per sandbox (0 for no limit)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          inputMode="numeric"
          value={ask.max_slots}
          placeholder="0"
          onChange={(e) => set({ max_slots: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Reason (optional)</span>
        <input
          className="set-input run-input"
          disabled={busy}
          value={ask.reason}
          placeholder="Updated pool allowlist"
          onChange={(e) => set({ reason: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      {problem && <p className="muted small run-why-not">{problem}</p>}
      <div className="run-form-foot">
        <button type="button" className="btn btn-small" disabled={busy} onClick={onBack}>
          Back
        </button>
        <button type="button" className="btn btn-small btn-primary" disabled={!ready} onClick={() => void send()}>
          {busy ? "Saving…" : "Save grant"}
        </button>
      </div>
    </div>
  );
}

function ProviderCommandForm({
  p: shown,
  action,
  onBack,
  onDone,
}: {
  p: ProviderView;
  action: WorkerAction;
  onBack: () => void;
  onDone: (updated?: ProviderView) => void;
}) {
  const toast = useToast();
  const hub = useHub();
  const [p, setP] = useState(shown);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<Exclude<ProviderSent, { kind: "done" }> | null>(null);
  const id = useRef<{ key: string; id: string } | null>(null);

  const view = providerActionView(p, action);
  const ready = workerCommandReady(action, reason) && !busy;

  const send = async () => {
    if (!ready) return;
    const key = JSON.stringify([p.provider, p.revision, action, reason.trim()]);
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendProviderCommand(fetchV1, p, action, reason, id.current.id);
    setBusy(false);
    if (out.kind === "done") {
      toast(providerDoneWords(out.provider.label, action));
      hub.reload();
      onDone(out.provider);
      return;
    }
    if (out.kind === "stale" && out.provider) setP(out.provider);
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
        </div>
      )}
      <p className="run-ask">
        <strong>{view.ask}</strong> <span className="muted">{view.detail}</span>
      </p>
      <label className="run-field">
        <span className="muted small">Reason ({view.needsReason ? "required" : "optional"})</span>
        <input
          className="set-input run-input"
          autoFocus={view.needsReason}
          disabled={busy}
          value={reason}
          placeholder={view.needsReason ? "Decommissioning cluster" : "Maintenance window"}
          onChange={(e) => setReason(e.target.value)}
          onKeyDown={onEnter}
        />
      </label>
      <div className="run-form-foot">
        <button type="button" className="btn btn-small" disabled={busy} onClick={onBack}>
          Back
        </button>
        <button
          type="button"
          className={`btn btn-small btn-primary${action === "revoke" ? " worker-revoke-go" : ""}`}
          disabled={!ready}
          onClick={() => void send()}
        >
          {busy ? "Sending…" : view.label}
        </button>
      </div>
    </div>
  );
}
