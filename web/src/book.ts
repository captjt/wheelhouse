import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { ago, useChanges } from "./live";
import { COMMAND_TIMEOUT_MS, RunBook, type Fetcher, type RunState } from "./runs";

// The owner API from the browser, and the one book every view of runs reads
// through (docs/fleet-v2.md §9): read once, then only the run a `run` event
// names, with `If-None-Match`.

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
