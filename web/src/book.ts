import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { ago, useChanges } from "./live";
import { patientText, QUIET } from "./patience";
import {
  COMMAND_TIMEOUT_MS,
  RunBook,
  type EffectDetailResponse,
  type EffectView,
  type Fetcher,
  type LineageView,
  type PoolView,
  type ProviderView,
  type RunState,
  type WorkerView,
} from "./runs";

// The owner API from the browser, and the one book every view of runs,
// workers and pools reads through: a snapshot
// page by page, then changes from its cursor, driven by `changes` hints
// (or M1 `run` events until the server sends hints).

/** The owner API from the browser: JSON both ways, `If-None-Match` when an ETag is held. */
export const fetchV1: Fetcher = async (path, init = {}) => {
  const method = init.method ?? "GET";
  const isWrite = method !== "GET";
  const headers: Record<string, string> = { Accept: "application/json" };
  if (init.etag) headers["If-None-Match"] = init.etag;
  if (isWrite) {
    headers["Content-Type"] = "application/json";
    headers["X-Wheelhouse"] = "web";
  }
  let res: Response;
  let text: string;
  if (isWrite) {
    res = await fetch(path, {
      method,
      headers,
      body: init.body === undefined ? undefined : JSON.stringify(init.body),
      // A command that doesn't come back in time has an unknown outcome (sendCommand says so).
      signal: AbortSignal.timeout(COMMAND_TIMEOUT_MS),
    });
    text = await res.text();
  } else {
    // A read whose hub says nothing is given up on, so the next change can ask again.
    ({ res, text } = await patientText(path, { headers }, QUIET));
  }
  if (res.status === 304) text = "";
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

/** Every view of runs, workers and pools reads through this one book. */
export const runBook = new RunBook(fetchV1);

const subscribe = (fn: () => void) => runBook.subscribe(fn);
const version = () => runBook.version;

/** Renders again when the book changes, initializes the feed, and forwards event bursts. */
export function useBook(): number {
  useChanges((c) => void runBook.follow(c));
  useEffect(() => {
    if (!runBook.feedActive) void runBook.sync().catch(() => {});
  }, []);
  return useSyncExternalStore(subscribe, version);
}

/** A docket's runs, live ones first, backed by the change feed plus older ended history. Null: none to read here. */
export function useDocketRuns(docket: string | null): { runs: RunState[] | undefined; more: boolean; resyncing: boolean; error: string | null } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const resyncing = runBook.resyncing;
  useEffect(() => {
    if (!docket || resyncing) return;
    const hide = runBook.showList(docket);
    // Sync the feed first, then load the docket's page of up to 200 runs so
    // ended runs older than the 7-day snapshot window and the `more` flag show.
    runBook
      .sync()
      .then(() => {
        if (runBook.resyncing) return;
        return runBook.feedActive ? runBook.readList(docket).catch(() => {}) : runBook.readList(docket);
      })
      .then(
        () => setError(null),
        (e: Error) => setError(e.message),
      );
    return hide;
  }, [docket, resyncing]);
  if (!docket) return { runs: undefined, more: false, resyncing: false, error: null };
  return { runs: runBook.list(docket), more: runBook.more(docket), resyncing, error };
}

/**
 * One run with what it permits and its latest feed sequence. On the change
 * feed, runs already carry `permitted`, so no extra GET runs unless the run
 * is absent or lacks `permitted`.
 */
export function useRun(id: string | null): { run: RunState | undefined; seq: number; resyncing: boolean; error: string | null } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const run = id ? runBook.run(id) : undefined;
  const seq = id ? runBook.runSeq(id) : 0;
  const needs = !!id && (!run || !run.permitted);
  const rev = run?.revision;
  const readFor = useRef<string | null>(null);
  useEffect(() => (id ? runBook.showRun(id) : undefined), [id]);
  useEffect(() => {
    if (!id || runBook.resyncing) return;
    if (runBook.feedActive && !needs) return;
    if (!runBook.feedActive && readFor.current === id && !needs) return;
    readFor.current = id;
    runBook.readRun(id).then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
  }, [id, needs, rev, runBook.resyncing, runBook.feedActive]);
  return { run, seq, resyncing: runBook.resyncing, error };
}

/** Workers from the change feed, refreshed every 10 s while open. */
export function useWorkers(): { workers: WorkerView[] | undefined; resyncing: boolean; error: string | null; reload: () => void } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const reload = () => {
    void runBook.pullChanges().then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
  };
  useEffect(() => {
    reload();
    const timer = window.setInterval(reload, 10_000);
    return () => window.clearInterval(timer);
  }, []);
  return { workers: runBook.workers(), resyncing: runBook.resyncing, error, reload };
}

/** Providers from the change feed, refreshed every 10 s while open. */
export function useProviders(): { providers: ProviderView[] | undefined; resyncing: boolean; error: string | null; reload: () => void } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const reload = () => {
    void runBook.pullChanges().then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
  };
  useEffect(() => {
    reload();
    const timer = window.setInterval(reload, 10_000);
    return () => window.clearInterval(timer);
  }, []);
  return { providers: runBook.providers(), resyncing: runBook.resyncing, error, reload };
}

/** Pools from the change feed, refreshed every 10 s while open. */
export function usePools(): { pools: PoolView[] | undefined; resyncing: boolean; error: string | null; reload: () => void } {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const reload = () => {
    void runBook.pullChanges().then(
      () => setError(null),
      (e: Error) => setError(e.message),
    );
  };
  useEffect(() => {
    reload();
    const timer = window.setInterval(reload, 10_000);
    return () => window.clearInterval(timer);
  }, []);
  return { pools: runBook.pools(), resyncing: runBook.resyncing, error, reload };
}

/** Effects from the change feed, plus an initial `/api/v1/effects` read for older settled history. */
export function useEffects(docket?: string | null): {
  effects: EffectView[] | undefined;
  resyncing: boolean;
  error: string | null;
  reload: () => void;
} {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const resyncing = runBook.resyncing;
  const reload = () => {
    void runBook
      .sync()
      .then(() => {
        if (runBook.resyncing) return;
        return runBook.readEffects({ docket: docket ?? undefined });
      })
      .then(
        () => setError(null),
        (e: Error) => setError(e.message),
      );
  };
  useEffect(() => {
    if (resyncing) return;
    reload();
  }, [docket, resyncing]);
  const effects = docket ? runBook.effectsForDocket(docket) : runBook.effects();
  return { effects, resyncing, error, reload };
}

/** One effect in full, including its last 10 lookups (`GET /api/v1/effects/{id}`), re-read when the feed updates it. */
export function useEffectDetail(id: string | null): {
  effect: EffectView | undefined;
  lookups: EffectDetailResponse["lookups"];
  resyncing: boolean;
  error: string | null;
  reload: () => void;
} {
  useBook();
  const [lookups, setLookups] = useState<EffectDetailResponse["lookups"]>(undefined);
  const [error, setError] = useState<string | null>(null);
  const resyncing = runBook.resyncing;
  const effect = id ? runBook.effect(id) : undefined;
  const seq = id ? runBook.effectSeq(id) : 0;
  const rev = effect?.revision;
  const [tick, setTick] = useState(0);
  const reload = () => setTick((t) => t + 1);
  useEffect(() => {
    if (!id || resyncing) return;
    let live = true;
    void runBook.readEffect(id).then(
      (detail) => {
        if (!live) return;
        setLookups(detail.lookups ?? []);
        setError(null);
      },
      (e: Error) => {
        if (!live) return;
        setError(e.message);
      },
    );
    return () => {
      live = false;
    };
  }, [id, seq, rev, resyncing, tick]);
  return { effect, lookups, resyncing, error, reload };
}

/** Lineages for a docket from the change feed, plus a fallback read for `build:<docket>` if none is in the feed yet. */
export function useDocketLineages(docket: string | null, probeBuildLineage = false): {
  lineages: LineageView[] | undefined;
  resyncing: boolean;
  error: string | null;
  reload: () => void;
} {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const resyncing = runBook.resyncing;
  const reload = () => {
    if (!docket) return;
    void runBook
      .sync()
      .then(() => {
        if (runBook.resyncing || !probeBuildLineage) return;
        return runBook.readLineage(`build:${docket}`);
      })
      .then(
        () => setError(null),
        (e: Error) => setError(e.message),
      );
  };
  useEffect(() => {
    if (!docket || resyncing) return;
    reload();
  }, [docket, probeBuildLineage, resyncing]);
  if (!docket) return { lineages: undefined, resyncing: false, error: null, reload };
  return { lineages: runBook.lineagesForDocket(docket), resyncing, error, reload };
}

/** One lineage from the change feed or `GET /api/v1/lineages/{name}`. */
export function useLineage(name: string | null): {
  lineage: LineageView | undefined;
  resyncing: boolean;
  error: string | null;
  reload: () => void;
} {
  useBook();
  const [error, setError] = useState<string | null>(null);
  const resyncing = runBook.resyncing;
  const lineage = name ? runBook.lineage(name) : undefined;
  const [tick, setTick] = useState(0);
  const reload = () => setTick((t) => t + 1);
  useEffect(() => {
    if (!name || resyncing) return;
    let live = true;
    void runBook.readLineage(name).then(
      () => {
        if (live) setError(null);
      },
      (e: Error) => {
        if (live) setError(e.message);
      },
    );
    return () => {
      live = false;
    };
  }, [name, resyncing, tick]);
  return { lineage, resyncing, error, reload };
}
