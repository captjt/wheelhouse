import { useEffect, useRef, useState } from "react";
import { fetchV1, runBook, usePools, useProviders } from "./book";
import { ROLES, type Role } from "./enroll";
import { useData } from "./live";
import {
  emptyPoolAsk,
  mergePools,
  poolAskFrom,
  poolProblem,
  providerOfferWords,
  sendDeletePool,
  sendPutPool,
  type PoolAsk,
} from "./pools";
import { newCommandId, workerTone, type PoolView } from "./runs";
import { useToast } from "./ui";

// Host pools and provider pools:
// host pools with their members (add, edit, remove) and provider pools with
// their offers. Sits in Settings › Pools right after Workers.

const EVERY = 30_000;

export function PoolsSection() {
  const { pools: feedPools, resyncing, error: feedError, reload: reloadFeed } = usePools();
  const { providers } = useProviders();
  // `/api/v1/pools` is read beside the feed, which carries both kinds of pool:
  // refresh on the 30 s timer or when a pool feed subject changes, never on unrelated events.
  const { data: apiData, error: apiError, reload: reloadApi } = useData<{ pools: PoolView[] }>("/api/v1/pools", "none", { every: EVERY });
  const poolsSeq = runBook.poolsSeq();
  const seenPoolsSeq = useRef(poolsSeq);
  useEffect(() => {
    if (poolsSeq !== seenPoolsSeq.current) {
      seenPoolsSeq.current = poolsSeq;
      reloadApi();
    }
  }, [poolsSeq, reloadApi]);
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [removing, setRemoving] = useState<string | null>(null);

  const pools = mergePools(feedPools, apiData?.pools);
  const hostPools = (pools ?? []).filter((p) => p.kind === "host");
  const providerPools = (pools ?? []).filter((p) => p.kind === "provider");
  const error = feedError ?? apiError;

  const reloadAll = () => {
    reloadFeed();
    reloadApi();
  };

  return (
    <section className="set-section" id="set-pools">
      <div className="set-head">
        <h2>Pools</h2>
        <span className="spacer" />
        {!adding && (
          <button
            className="btn btn-small"
            onClick={() => {
              setEditing(null);
              setRemoving(null);
              setAdding(true);
            }}
          >
            Add host pool
          </button>
        )}
      </div>
      <p className="set-lead">
        Named groups of workers a run can target. Host pools group your Macs by their grants; provider pools come from elastic sandbox providers.
      </p>

      {adding && (
        <PoolForm
          initial={emptyPoolAsk()}
          editing={false}
          onCancel={() => setAdding(false)}
          onDone={() => {
            setAdding(false);
            reloadAll();
          }}
        />
      )}

      {resyncing ? (
        <p className="muted small">Syncing pools from the hub…</p>
      ) : error && !pools ? (
        <div className="set-err">{error}</div>
      ) : !pools ? (
        <p className="muted small">Reading the pools…</p>
      ) : hostPools.length === 0 && providerPools.length === 0 ? (
        <p className="muted small">No pools yet. Add a host pool to group workers by name.</p>
      ) : (
        <>
          {hostPools.length > 0 && (
            <ul className="pool-list" aria-label="Host pools">
              {hostPools.map((p) => (
                <li key={p.name} className="pool-row">
                  <div className="pool-head">
                    <span className="pool-name">{p.name}</span>
                    <span className="run-chip run-progress">host</span>
                    <span className="muted small">
                      {p.members.length === 1 ? "1 member" : `${p.members.length} members`} · rev {p.revision}
                    </span>
                    <span className="spacer" />
                    {editing !== p.name && removing !== p.name && (
                      <span className="pool-row-actions">
                        <button
                          className="btn btn-small"
                          onClick={() => {
                            setAdding(false);
                            setRemoving(null);
                            setEditing(p.name);
                          }}
                        >
                          Edit
                        </button>
                        <button
                          className="btn btn-small worker-revoke"
                          onClick={() => {
                            setAdding(false);
                            setEditing(null);
                            setRemoving(p.name);
                          }}
                        >
                          Remove
                        </button>
                      </span>
                    )}
                  </div>
                  {p.description && <p className="pool-desc muted small">{p.description}</p>}
                  <dl className="run-facts">
                    <dt>projects</dt>
                    <dd>{p.projects.length > 0 ? p.projects.join(", ") : <span className="muted">any project</span>}</dd>
                    <dt>roles</dt>
                    <dd>{p.roles.length > 0 ? p.roles.join(", ") : <span className="muted">any role</span>}</dd>
                    <dt>members</dt>
                    <dd>
                      {p.members.length > 0 ? (
                        <span className="worker-chips">
                          {p.members.map((m) => (
                            <a
                              key={m.worker}
                              className={`run-chip run-${workerTone({ state: m.state, observation: { quality: "current" } })} pool-member-link`}
                              href={`#/settings/workers/${encodeURIComponent(m.worker)}`}
                              title={`${m.label} (${m.state})`}
                            >
                              {m.label}
                              {m.state !== "active" ? ` · ${m.state}` : ""}
                            </a>
                          ))}
                        </span>
                      ) : (
                        <span className="muted">none yet: add this pool in a worker's grant</span>
                      )}
                    </dd>
                  </dl>
                  {editing === p.name && (
                    <PoolForm
                      initial={poolAskFrom(p)}
                      editing
                      expectedRevision={p.revision}
                      latestPool={p}
                      onCancel={() => setEditing(null)}
                      onDone={() => {
                        setEditing(null);
                        reloadAll();
                      }}
                    />
                  )}
                  {removing === p.name && (
                    <PoolRemoveForm
                      pool={p}
                      onCancel={() => setRemoving(null)}
                      onDone={() => {
                        setRemoving(null);
                        reloadAll();
                      }}
                    />
                  )}
                </li>
              ))}
            </ul>
          )}

          {providerPools.length > 0 && (
            <div className="pool-provider-group">
              <div className="artifacts-head">
                <span className="artifacts-label">Provider pools</span>
                <span className="muted small">{providerPools.length}</span>
              </div>
              <ul className="pool-list" aria-label="Provider pools">
                {providerPools.map((p) => {
                  const offerLine = providerOfferWords(p.offer);
                  const owner = p.provider ? providers?.find((pr) => pr.provider === p.provider) : undefined;
                  const providerLabel = owner?.label ?? (p.name.includes(":") ? p.name.split(":")[0] : null);
                  return (
                    <li key={p.name} className="pool-row">
                      <div className="pool-head">
                        <span className="pool-name">{p.name}</span>
                        {p.provider ? (
                          <a
                            className="run-chip run-done pool-member-link"
                            href={`#/settings/providers/${encodeURIComponent(p.provider)}`}
                            title={`Open provider ${providerLabel ?? p.provider.slice(0, 8)}`}
                          >
                            {providerLabel ? `provider: ${providerLabel}` : "provider"}
                          </a>
                        ) : (
                          <span className="run-chip run-done">provider</span>
                        )}
                        <span className="spacer" />
                        <span className="muted small">rev {p.revision}</span>
                      </div>
                      {p.description && <p className="pool-desc muted small">{p.description}</p>}
                      <dl className="run-facts">
                        {p.provider && (
                          <>
                            <dt>provider</dt>
                            <dd>
                              <a href={`#/settings/providers/${encodeURIComponent(p.provider)}`}>
                                {providerLabel ?? p.provider.slice(0, 8)}
                              </a>
                            </dd>
                          </>
                        )}
                        <dt>projects</dt>
                        <dd>{p.projects.length > 0 ? p.projects.join(", ") : <span className="muted">any project</span>}</dd>
                        <dt>roles</dt>
                        <dd>{p.roles.length > 0 ? p.roles.join(", ") : <span className="muted">any role</span>}</dd>
                        {offerLine && (
                          <>
                            <dt>offer</dt>
                            <dd>{offerLine}</dd>
                          </>
                        )}
                      </dl>
                    </li>
                  );
                })}
              </ul>
            </div>
          )}
        </>
      )}
    </section>
  );
}

/** Add or edit a host pool (`PUT /api/v1/pools/{name}`). Pins expected_revision on open so live updates never silently overwrite another edit. */
function PoolForm({
  initial,
  editing,
  expectedRevision,
  latestPool,
  onCancel,
  onDone,
}: {
  initial: PoolAsk;
  editing: boolean;
  expectedRevision?: number;
  latestPool?: PoolView;
  onCancel: () => void;
  onDone: () => void;
}) {
  const toast = useToast();
  const [ask, setAsk] = useState<PoolAsk>(initial);
  const [pinnedRevision, setPinnedRevision] = useState<number | undefined>(expectedRevision);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stale, setStale] = useState(false);
  const id = useRef<{ key: string; id: string } | null>(null);

  const problem = poolProblem(ask, editing);
  const ready = !problem && !busy;

  const set = (patch: Partial<PoolAsk>) => {
    setError(null);
    setStale(false);
    setAsk((prev) => ({ ...prev, ...patch }));
  };

  const toggleRole = (r: Role, on: boolean) => {
    set({ roles: on ? [...ask.roles, r] : ask.roles.filter((x) => x !== r) });
  };

  const reloadLatest = () => {
    if (!latestPool) return;
    setAsk(poolAskFrom(latestPool));
    setPinnedRevision(latestPool.revision);
    setStale(false);
    setError(null);
  };

  const save = async () => {
    if (!ready) return;
    const key = JSON.stringify([ask, pinnedRevision ?? null]);
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    const res = await sendPutPool(fetchV1, ask.name, ask, id.current.id, pinnedRevision);
    setBusy(false);
    if (res.kind === "done") {
      void runBook.pullChanges().catch(() => {});
      toast(editing ? `Updated pool ${res.pool.name}.` : `Added pool ${res.pool.name}.`);
      onDone();
      return;
    }
    setStale(res.kind === "stale");
    setError(res.message);
  };

  const onEnter = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.nativeEvent.isComposing) void save();
  };

  return (
    <div className={editing ? "run-form" : "worker-invite"} role="group" aria-label={editing ? `Edit pool ${ask.name}` : "Add host pool"}>
      {error && (
        <div className={stale ? "callout callout-blocked run-said" : "set-err run-said"} role={stale ? "status" : "alert"}>
          <span>{error}</span>
          {stale && latestPool && (
            <>
              {" "}
              <button type="button" className="btn btn-small" onClick={reloadLatest}>
                Load rev {latestPool.revision}
              </button>
            </>
          )}
        </div>
      )}
      {!editing && (
        <label className="run-field">
          <span className="muted small">Pool name (lowercase letters, digits and dashes)</span>
          <input
            className="set-input run-input"
            autoFocus
            disabled={busy}
            value={ask.name}
            placeholder="mac"
            onChange={(e) => set({ name: e.target.value })}
            onKeyDown={onEnter}
          />
        </label>
      )}
      <label className="run-field">
        <span className="muted small">Description (optional)</span>
        <input
          className="set-input run-input"
          autoFocus={editing}
          disabled={busy}
          value={ask.description}
          placeholder="Apple Silicon Macs"
          onChange={(e) => set({ description: e.target.value })}
          onKeyDown={onEnter}
        />
      </label>
      <label className="run-field">
        <span className="muted small">Projects (optional: *, owner/*, owner/name; empty allows any)</span>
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
        <span className="muted small">Roles (optional: leave all unchecked for any role)</span>
        <div className="run-seg">
          {ROLES.map((r) => (
            <label key={r} className={`run-check${ask.roles.includes(r) ? " on" : ""}`}>
              <input type="checkbox" disabled={busy} checked={ask.roles.includes(r)} onChange={(e) => toggleRole(r, e.target.checked)} />
              <span>{r}</span>
            </label>
          ))}
        </div>
      </div>
      {problem && <p className="muted small run-why-not">{problem}</p>}
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button className="btn btn-small btn-primary" disabled={!ready} onClick={() => void save()}>
          {busy ? "Saving…" : editing ? "Save pool" : "Add pool"}
        </button>
      </div>
    </div>
  );
}

/** Confirm and remove a host pool (`DELETE /api/v1/pools/{name}`). Pins expected_revision on open. */
function PoolRemoveForm({ pool, onCancel, onDone }: { pool: PoolView; onCancel: () => void; onDone: () => void }) {
  const toast = useToast();
  const [pinnedRevision, setPinnedRevision] = useState(pool.revision);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stale, setStale] = useState(false);
  const id = useRef<{ key: string; id: string } | null>(null);

  const remove = async () => {
    if (busy) return;
    const key = `${pool.name}:${pinnedRevision}`;
    if (id.current?.key !== key) id.current = { key, id: newCommandId() };
    setBusy(true);
    setError(null);
    setStale(false);
    const res = await sendDeletePool(fetchV1, pool.name, pinnedRevision, id.current.id);
    setBusy(false);
    if (res.kind === "done") {
      void runBook.pullChanges().catch(() => {});
      toast(`Removed pool ${res.removed}.`);
      onDone();
      return;
    }
    setStale(res.kind === "stale");
    setError(res.message);
  };

  return (
    <div className="run-form" role="group" aria-label={`Remove pool ${pool.name}`}>
      {error && (
        <div className={stale ? "callout callout-blocked run-said" : "set-err run-said"} role={stale ? "status" : "alert"}>
          <span>{error}</span>
          {stale && pool.revision !== pinnedRevision && (
            <>
              {" "}
              <button
                type="button"
                className="btn btn-small"
                onClick={() => {
                  setPinnedRevision(pool.revision);
                  setStale(false);
                  setError(null);
                }}
              >
                Use rev {pool.revision}
              </button>
            </>
          )}
        </div>
      )}
      <p className="run-ask">
        <strong>Remove pool {pool.name}?</strong>{" "}
        <span className="muted">A pool with members or live runs cannot be removed until they leave it.</span>
      </p>
      <div className="run-form-foot">
        <button className="btn btn-small" disabled={busy} onClick={onCancel}>
          Back
        </button>
        <button className="btn btn-small btn-primary worker-revoke-go" disabled={busy} onClick={() => void remove()}>
          {busy ? "Removing…" : `Remove ${pool.name}`}
        </button>
      </div>
    </div>
  );
}
