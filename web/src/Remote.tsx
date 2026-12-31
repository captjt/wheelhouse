import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { hasMultiOptions, type Docket, type PromptOption } from "./api";
import { PermissionOptionList } from "./Pane";
import {
  mergeRemoteState,
  promptWords,
  readDelivery,
  remoteAgents,
  resolveDelivery,
  sendAnswer,
  shouldReloadRemote,
  Taps,
  type Answered,
  type Choice,
  type PromptAsk,
  type RemoteAgent,
} from "./bindings";
import type { Change } from "./follow";
import { useChanges, useData, useHub } from "./live";
import { fetchV1, runBook, since, useDocketRuns } from "./book";
import { currentAttempt, type RunState, type WorkerView } from "./runs";
import { useToast } from "./ui";

// A run's agent on another Mac:
// its permission prompt answered from here, by its binding, once per tap;
// and the block on typing to it while a message may have gone in (T11).

const followRuns = (c: Change) => c.runs.size > 0 || c.changesSeq !== null;

/**
 * A docket's agents that another Mac's worker drives: its live runs bound
 * on a worker that isn't this hub's own. Consumes `RunBook` (workers + runs
 * with `live` and `binding.blocked_by`) merged with `/api/state`'s live
 * `docket.remote_agents` overlay — eliminating redundant 30s `/api/v1/workers`
 * and per-SSE `/api/v1/runs` polling whenever the change feed is active.
 */
export function useRemoteAgentsWithReload(d: Pick<Docket, "id">): { remote: RemoteAgent[]; reload: () => void } {
  const hub = useHub();
  const { runs } = useDocketRuns(d.id);
  const feedActive = runBook.feedActive;
  const feedWorkers = runBook.workers();
  const bound = !!runs?.some((r) => r.status !== "ended" && !!currentAttempt(r)?.binding?.binding);
  // Only fall back to polling `/api/v1/workers` on older hubs without the change feed.
  const { data: legacyWorkers } = useData<{ workers: WorkerView[] }>(!feedActive && bound ? "/api/v1/workers" : null, followRuns, { every: 30_000 });
  const workers = feedActive ? feedWorkers : legacyWorkers?.workers;
  const base = useMemo(() => remoteAgents(runs, workers), [runs, workers]);
  const runIds = useMemo(() => new Set(base.map((r) => r.run)), [base]);
  const idsKey = base
    .map((r) => r.run)
    .sort()
    .join(",");
  const [details, setDetails] = useState<Record<string, RunState>>({});
  const [bump, setBump] = useState(0);
  const reload = useCallback(() => {
    if (runBook.feedActive) void runBook.pullChanges().catch(() => {});
    hub.reload();
    setBump((n) => n + 1);
  }, [hub]);
  useChanges((c) => {
    if (!idsKey || runBook.feedActive) return;
    if (shouldReloadRemote(c, d.id, runIds)) {
      setBump((n) => n + 1);
    }
  });
  useEffect(() => {
    // When the change feed is active, `RunBook` + `/api/state`'s `remote_agents` already
    // carry `live` and `blocked_by`; only do a direct read on older hubs or explicit reload.
    if (!idsKey || (feedActive && bump === 0)) {
      setDetails((prev) => (Object.keys(prev).length ? {} : prev));
      return;
    }
    let alive = true;
    void fetchV1(`/api/v1/runs?docket=${encodeURIComponent(d.id)}&status=live`)
      .then((g) => {
        if (!alive || g.status !== 200 || !g.body || typeof g.body !== "object") return;
        const list = (g.body as { runs?: RunState[] }).runs;
        if (!Array.isArray(list)) return;
        const next: Record<string, RunState> = {};
        for (const r of list) next[r.run] = r;
        setDetails(next);
      })
      .catch(() => {
        /* transient read failure */
      });
    return () => {
      alive = false;
    };
  }, [d.id, idsKey, bump, feedActive]);
  const mergedRuns = useMemo(() => {
    if (!runs) return runs;
    return runs.map((r) => {
      const det = details[r.run];
      if (!det) return r;
      return { ...r, live: det.live ?? r.live, attempts: det.attempts ?? r.attempts };
    });
  }, [runs, details]);
  const stateRemotes = hub.byId.get(d.id)?.remote_agents;
  const remote = useMemo(() => mergeRemoteState(remoteAgents(mergedRuns, workers), stateRemotes), [mergedRuns, workers, stateRemotes]);
  return { remote, reload };
}

/**
 * A docket's agents that another Mac's worker drives: its live runs bound
 * on a worker that isn't this hub's own. The workers are read only when a
 * live run has a binding.
 */
export function useRemoteAgents(d: Pick<Docket, "id">): RemoteAgent[] {
  return useRemoteAgentsWithReload(d).remote;
}

// ---- a remote prompt, answered ------------------------------------------------

/**
 * A remote agent's permission prompt, with Approve and Deny. Each tap is
 * one nonce: a double tap sends once, and Check again (after an answer
 * that didn't settle) sends that tap again, so the hub answers with its
 * first word and the key is never pressed twice. Each result is said as
 * the hub said it. `row`: the Inbox's compact form, inside its link.
 */
export function PromptCard({ p, row, itemKey }: { p: PromptAsk; row?: boolean; itemKey?: string }) {
  const hub = useHub();
  const toast = useToast();
  const taps = useRef(new Taps());
  const [busy, setBusy] = useState<{ choice: Choice; optN: number | null } | null>(null);
  // What the last tap came to, and on which prompt: the card lives across a prompt that changes.
  const [said, setSaid] = useState<{ choice: Choice; option: PromptOption | null; a: Answered; digest: string } | null>(null);
  const press = async (choice: Choice, option: PromptOption | null = null, again = false) => {
    const nonce = again ? taps.current.again(p, choice, option) : taps.current.tap(p, choice, option);
    if (!nonce) return;
    setBusy({ choice, optN: option?.n ?? null });
    try {
      const a = await sendAnswer(fetchV1, p, choice, nonce, option);
      setSaid({ choice, option, a, digest: p.prompt.digest });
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
  const pressRef = useRef<(n: number) => void>(() => {});
  pressRef.current = (n: number) => {
    const opts = p.prompt.options;
    if (!hasMultiOptions(opts)) return;
    const opt = opts.find((o) => o.n === n);
    if (!opt) return;
    const choice: Choice = opt.kind === "approve" || opt.kind === "always_allow" ? "approve" : "deny";
    void press(choice, opt);
  };
  useEffect(() => {
    if (!itemKey) return;
    const onOpt = (e: Event) => {
      const detail = (e as CustomEvent<{ key?: string; n?: number }>).detail;
      if (detail?.key === itemKey && typeof detail.n === "number") pressRef.current(detail.n);
    };
    window.addEventListener("wh:inbox-perm-option", onOpt);
    return () => window.removeEventListener("wh:inbox-perm-option", onOpt);
  }, [itemKey]);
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
                void press(now.choice, now.option, true);
              }}
            >
              {busy ? "Checking…" : "Check again"}
            </button>
          ) : hasMultiOptions(p.prompt.options) ? (
            <PermissionOptionList
              options={p.prompt.options}
              busyKey={busy?.optN ?? null}
              disabled={!!busy}
              compact={row}
              onSelect={(opt) => {
                const c: Choice = opt.kind === "approve" || opt.kind === "always_allow" ? "approve" : "deny";
                void press(c, opt);
              }}
            />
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
                {busy?.choice === c ? (c === "approve" ? "Approving…" : "Denying…") : c === "approve" ? "Approve" : "Deny"}
              </button>
            ))
          )}
        </El>
      )}
    </El>
  );
}

// ---- typing to it, and T11's block ---------------------------------------------

/** A message that may have gone in: it blocks more typing into that pane until it's resolved (T11). */
export type Block = { binding: string; delivery: string | null; alias: string; worker: string; words: string };

/**
 * The block, above the Chat's box: what the hub said, the message's state
 * now (Check), and Resolve once the pane was looked at. When the hub didn't
 * name the message that blocks, only Check is offered: sending again says.
 */
export function DeliveryBlock({ b, onClear }: { b: Block; onClear: (words: string) => void }) {
  const [busy, setBusy] = useState<"check" | "resolve" | null>(null);
  const [now, setNow] = useState<string | null>(null);
  const check = async () => {
    if (!b.delivery) return;
    setBusy("check");
    const r = await readDelivery(fetchV1, b.binding, b.delivery);
    setBusy(null);
    if ("error" in r) return setNow(`Reading it failed: ${r.error}`);
    if (!r.blocks) return onClear(r.words);
    setNow(r.words);
  };
  const resolve = async () => {
    if (!b.delivery) return;
    setBusy("resolve");
    const r = await resolveDelivery(fetchV1, b.binding, b.delivery);
    setBusy(null);
    if (r.ok) onClear(r.note ? `Resolved. ${r.note}` : `Resolved: you can type to ${b.alias} again.`);
    else setNow(r.words);
  };
  return (
    <div className="callout callout-blocked chat-t11" role="alert">
      <div className="chat-t11-text">
        <strong>
          A message to {b.alias} on {b.worker} may have gone in.
        </strong>{" "}
        Look at its pane, then resolve it to type more. <span className="muted">{now ?? b.words}</span>
      </div>
      {b.delivery && (
        <div className="chat-t11-actions">
          <button className="btn btn-small" disabled={!!busy} onClick={() => void check()}>
            {busy === "check" ? "Checking…" : "Check"}
          </button>
          <button className="btn btn-small btn-primary" disabled={!!busy} onClick={() => void resolve()}>
            {busy === "resolve" ? "Resolving…" : "Resolve"}
          </button>
        </div>
      )}
    </div>
  );
}
