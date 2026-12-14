// Run milestones in the timeline (docs/fleet-v2.md §6.5, S7): each
// `observed` entry with `what: "run"` reads as one short line, as the hub's
// `diffs::run_label` writes it for `wh show`. Pure, so `npm test` runs it.

/** What a run milestone's `data` holds, as far as its line needs. */
export type RunData = {
  what?: string;
  event?: string;
  run?: string;
  alias?: string;
  attempt?: number;
  outcome?: string;
  reason?: string;
  by?: string;
};

const words = (s?: string) => (s ? s.replace(/_/g, " ") : undefined);

/**
 * A run milestone's line: "Run D-12/r2 requested", "Run D-12/r2 ended:
 * exited". `alias` is the run's (from its `requested` entry), else the
 * entry's own, else its ID's first 8; an attempt's own events name the
 * attempt (D-12/r2.1). Null for an entry that isn't one.
 */
export function runLine(data: RunData, alias?: string): string | null {
  if (data.what !== "run" || !data.event) return null;
  const run = alias ?? data.alias ?? data.run?.slice(0, 8);
  if (!run) return null;
  const attempt = data.attempt ? `${run}.${data.attempt}` : run;
  const by = data.by ? `, by ${data.by}` : "";
  const why = data.reason ? `: ${words(data.reason)}` : "";
  switch (data.event) {
    case "requested":
      return `Run ${run} requested`;
    case "retried":
      return data.attempt ? `Run ${run} retried: attempt ${data.attempt}${by}` : `Run ${run} retried${by}`;
    case "cancel-requested":
      return `Run ${run} cancel requested${by}`;
    case "ended":
      return `Run ${run} ended: ${words(data.outcome) ?? "?"}${by}`;
    case "uncertain":
      return `Run ${attempt} uncertain${why}`;
    case "reconciled":
      return `Run ${attempt} reconciled`;
    case "quarantined":
      return `Run ${attempt} quarantined${why}`;
    case "suspended":
      return `Run ${attempt} suspended`;
    case "resumed":
      return `Run ${attempt} resumed`;
    default:
      return `Run ${run} ${data.event.replace(/[_-]/g, " ")}`;
  }
}

const aliasCache = new WeakMap<object, Map<string, string>>();

/** Each run's alias on a docket, from its `requested` entry (kept per entries list). */
export function runAliases(entries: { data?: unknown }[]): Map<string, string> {
  const had = aliasCache.get(entries);
  if (had) return had;
  const out = new Map<string, string>();
  for (const e of entries) {
    const d = (e.data ?? {}) as RunData;
    if (d.what === "run" && d.event === "requested" && d.run && d.alias) out.set(d.run, d.alias);
  }
  aliasCache.set(entries, out);
  return out;
}

// ---- runs and workers, as the owner API answers them (docs/fleet-v2.md §3, §9) ----
//
// The words are the CLI's (`wh run show`, `wh run ls`, `wh workers`), so a
// run reads the same in a terminal, the web and the phone. Everything here
// is pure but `RunBook`'s reads, which go through the `Fetcher` it's given,
// so `npm test` runs all of it.

export type RunStatus = "queued" | "placing" | "starting" | "running" | "waiting" | "suspended" | "finishing" | "uncertain" | "stopping" | "ended";
export type AttemptPhase =
  | "offered"
  | "reserved"
  | "preparing"
  | "starting"
  | "running"
  | "waiting"
  | "suspended"
  | "finishing"
  | "stopping"
  | "unknown"
  | "quarantined"
  | "ended";

/** How fresh the live view of an attempt (or a worker) is (§3.4). */
export type Observation =
  | { quality: "current"; age_ms?: number }
  | { quality: "stale"; age_ms?: number; reason?: string }
  | { quality: "suspended"; since?: string; wake?: string }
  | { quality: "unreachable"; since?: string }
  | { quality: "unknown"; reason?: string };

export type AttemptRef = { run: string; n: number };

export type AttemptState = {
  attempt: AttemptRef;
  alias: string;
  worker?: string | null;
  provider?: string | null;
  worker_label: string;
  activation?: string;
  phase: AttemptPhase;
  prior_phase?: AttemptPhase | null;
  observation: Observation;
  revision: number;
  reason?: string | null;
  placement?: { codes: string[]; text: string } | null;
  binding?: { binding?: string; generation?: number; worker?: string; block?: string; label?: string; state?: string; session?: string } | null;
  end?: { outcome: string; reason: string; at: string; exit?: number | null; late?: string[] } | null;
  created_at: string;
};

/** One of §9.2's commands, as `permitted` names them. */
export type Action = "cancel" | "retry" | "resolve" | "mark_lost";

export type RunAllocation = { attempt: number; class: string; amount: number; state: string };

export type RunState = {
  run: string;
  alias: string;
  docket: string;
  role: { kind: string; instance?: string | null; label?: string | null; round?: number | null };
  spec_digest?: string;
  desired: "run" | "cancel";
  status: RunStatus;
  revision: number;
  queue?: { code: string; text: string; since: string } | null;
  current?: number | null;
  outcome?: string | null;
  project?: string | null;
  priority?: "interactive" | "normal" | "background" | null;
  created_at: string;
  updated_at: string;
  attempts?: AttemptState[];
  allocations?: RunAllocation[];
  /** What a command may do now: only `GET /api/v1/runs/{run}` and the feed say. */
  permitted?: Action[];
};

/** `{"error": ApiError}`'s inside (§3.5). */
export type ApiErrorBody = {
  code: string;
  message: string;
  retry?: string;
  retry_after_ms?: number;
  correlation?: string;
  revision?: number;
  run?: string;
  docket?: string;
};

/** One agent capability reported by a worker (§3.6, §23.2). */
export type AgentCap = {
  app: "claude-code" | "codex" | "agy" | "pi" | string;
  version?: string | null;
  hooks: boolean;
  models?: string[];
};

/** One runtime capability reported by a worker (§3.6, §23.2). */
export type RuntimeCap = {
  kind: string;
  version?: string;
  instance?: string;
  boot?: string;
  create_idempotency?: "none" | "server_lifetime" | string;
  coverage?: boolean;
  input?: { readiness: boolean; paste: boolean; keys: boolean; answers?: string[] };
};

/** Workspace capabilities reported by a worker (§3.6). */
export type WorkspaceCaps = {
  folder: boolean;
  modes: string[];
  local_clone: boolean;
  bundles: boolean;
  repos?: string[];
};

/** A worker's reported capabilities in full (§3.6, §23.2). */
export type Capabilities = {
  protocol?: { major: number; minor_min: number; minor_max: number };
  features?: string[];
  os?: string;
  arch?: string;
  runtimes?: RuntimeCap[];
  agents?: (AgentCap | string)[];
  tools?: string[];
  workspace?: WorkspaceCaps;
  limits?: { slots: number; disk_free_mb: number; max_bundle_mb: number };
  ephemeral?: boolean;
};

/** A worker's current grant (§3.6, §19.2). */
export type Grant = {
  revision?: number;
  projects?: string[];
  roles?: string[];
  pools?: string[];
  max_slots?: number;
  trust?: string;
  labels?: string[];
};

/** Live capacity report from a worker (§3.13, §23.2). */
export type CapacityNow = {
  slots_free: number;
  slots_total: number;
  unmanaged_agents?: number;
  disk_free_mb?: number;
  draining?: boolean;
};

/** One runtime as served on WorkerView (§23.2). */
export type RuntimeView = {
  instance: string;
  boot: string;
  backend: string;
  coverage: { coverage: string; reason?: string };
  quarantined: boolean;
};

/** A remote worker's link diagnostics (§23.2). */
export type LinkView = {
  connection: number;
  session_age_ms: number;
  minor: number;
  features?: string[];
  commands_pending: number;
  events_held: number;
  streams_stopped: number;
  inventory_rev: number;
  last_register_at?: string | null;
};

/** One live or held attempt brief on WorkerView (§23.2). */
export type AttemptBrief = {
  attempt: AttemptRef;
  alias: string;
  phase: AttemptPhase;
  observation: Observation;
  held: boolean;
};

/** A worker as served by the owner API and change feed (§23.2). */
export type WorkerView = {
  worker: string;
  label: string;
  kind: string;
  state: string;
  /** Its enrollment generation: a drain, undrain, grant or revoke names the one seen (`expected_enrollment`). */
  enrollment?: number;
  revision?: number;
  observation: Observation;
  capacity: CapacityNow | null;
  charged?: number;
  /** Effective slot limit; null means unlimited. */
  slots?: number | null;
  capabilities?: Capabilities | null;
  grant?: Grant | null;
  pools?: string[];
  runtimes?: RuntimeView[];
  link?: LinkView | null;
  attempts: (AttemptBrief | AttemptRef)[];
  quarantine_reason?: string | null;
  last_seen_at?: string | null;
  /** `GET /api/v1/workers/{worker}` only: its live attempts in full. */
  live?: AttemptState[];
};

/** The `run` event on `/api/events` (§9.2). */
export type RunEvent = { run: string; docket: string; revision: number };

const said = (s?: string | null) => (s ? s.replace(/_/g, " ") : "");

/** A run's status as `wh run ls` says it: `running`, `uncertain`, `ended: canceled`. */
export function statusWord(r: Pick<RunState, "status" | "outcome">): string {
  if (r.status === "ended") return r.outcome ? `ended: ${said(r.outcome)}` : "ended";
  return said(r.status);
}

/** The attempt that counts now: `current`, else the last. */
export function currentAttempt(r: RunState): AttemptState | undefined {
  const all = r.attempts ?? [];
  if (r.current != null) return all.find((a) => a.attempt.n === r.current) ?? all[all.length - 1];
  return all[all.length - 1];
}

/** An attempt's alias as short as its run's row needs: `r1.2`. */
export const attemptShort = (a: Pick<AttemptState, "alias">) => a.alias.slice(a.alias.indexOf("/") + 1);

/** Why an attempt is where it is, as `wh run show` says it: `create unknown (was starting)`. */
export function whyWords(a: AttemptState): string | null {
  if (!a.reason) return null;
  return `${said(a.reason)}${a.prior_phase ? ` (was ${said(a.prior_phase)})` : ""}`;
}

/** What's seen of a live attempt when it isn't current: `stale: coverage partial`, `unreachable`. */
export function seenWords(a: Pick<AttemptState, "phase" | "observation">): string | null {
  const o = a.observation;
  if (!o || o.quality === "current" || a.phase === "ended") return null;
  const why = "reason" in o && o.reason ? `: ${said(o.reason)}` : "";
  return `${said(o.quality)}${why}`;
}

/**
 * What's seen of a live attempt, where a list has room only for news: stale,
 * unreachable or suspended. `unknown` is left to the run's detail, as M1
 * reports it for every attempt of the embedded worker.
 */
export function seenNote(a: Pick<AttemptState, "phase" | "observation">): string | null {
  const q = a.observation?.quality;
  return q === "stale" || q === "unreachable" || q === "suspended" ? seenWords(a) : null;
}

/** How an attempt ended: `canceled: canceled by owner, exit 0`. */
export function endWords(a: AttemptState): string | null {
  const e = a.end;
  if (!e) return null;
  return `${said(e.outcome)}: ${said(e.reason)}${e.exit != null ? `, exit ${e.exit}` : ""}`;
}

/** The color a run's word takes, from the app's own tokens (runs.css). */
export type Tone = "working" | "progress" | "warn" | "error" | "done" | "idle";

export function runTone(r: RunState): Tone {
  const a = currentAttempt(r);
  if (r.status === "ended") {
    if (r.outcome === "exited" || r.outcome === "completed") return "done";
    if (r.outcome === "failed" || r.outcome === "lost") return "error";
    return "idle";
  }
  if (a?.phase === "quarantined") return "error";
  if (a?.observation?.quality === "unreachable") return "warn";
  switch (r.status) {
    case "running":
    case "waiting":
    case "finishing":
      return "working";
    case "uncertain":
      return "warn";
    case "suspended":
      return "idle";
    default:
      return "progress";
  }
}

/** A docket's runs as the page lists them: live ones first, then ended ones, each newest first (as the API pages them). */
export function orderRuns(runs: RunState[]): RunState[] {
  const newest = (a: RunState, b: RunState) => (a.created_at === b.created_at ? (a.run < b.run ? 1 : a.run > b.run ? -1 : 0) : a.created_at < b.created_at ? 1 : -1);
  const live = runs.filter((r) => r.status !== "ended").sort(newest);
  const ended = runs.filter((r) => r.status === "ended").sort(newest);
  return [...live, ...ended];
}

/** Whether the current attempt is one a retry supersedes first (A28): uncertain or quarantined. */
export function uncertainNow(r: RunState): boolean {
  const p = currentAttempt(r)?.phase;
  return r.status !== "ended" && (p === "unknown" || p === "quarantined");
}

/** A command as a person asks for it. */
export type Command =
  | { action: "cancel"; keep_pane: boolean; reason?: string }
  | { action: "retry"; supersede: boolean }
  /** `as` has no default, as `wh run resolve` requires `--as`. */
  | { action: "resolve"; as: "lost" | "canceled" | null; reason: string }
  | { action: "mark_lost"; reason: string };

/** One of the run's actions, as its button and its question say it. */
export type ActionView = { action: Action; label: string; ask: string; needsReason: boolean; detail: string };

/**
 * One action as its button and its question say it, whether or not the run
 * takes it now (a form stays open across a change). Labels are sentence case.
 */
export function actionView(r: RunState, action: Action): ActionView {
  const a = currentAttempt(r);
  const at = a ? a.alias : r.alias;
  switch (action) {
    case "cancel":
      return { action, label: "Cancel run", ask: "Cancel it now?", needsReason: false, detail: `${r.alias} stops. Its pane closes, unless you keep it.` };
    case "retry":
      return uncertainNow(r)
        ? { action, label: "Supersede and retry", ask: "Retry it now?", needsReason: false, detail: `${at} ends as superseded, and ${r.alias} is queued for a new attempt.` }
        : { action, label: "Retry", ask: "Retry it now?", needsReason: false, detail: `${r.alias} is queued for a new attempt.` };
    case "resolve":
      return { action, label: "Resolve", ask: "Resolve it now?", needsReason: true, detail: `${at} ends as lost or canceled, once its pane is shown closed.` };
    case "mark_lost":
      return { action, label: "Mark lost", ask: "Mark it lost now?", needsReason: true, detail: `${at} ends lost, with no new attempt. Its slot stays held until its pane is shown closed.` };
  }
}

/**
 * The actions a run offers now: its `permitted` list, in its order, and
 * nothing else. A retry of an uncertain or quarantined attempt supersedes
 * it first (`wh run retry --supersede`); of an ended run it doesn't.
 */
export function actionsFor(r: RunState): ActionView[] {
  const known: Action[] = ["cancel", "retry", "resolve", "mark_lost"];
  return (r.permitted ?? []).filter((p) => known.includes(p)).map((p) => actionView(r, p));
}

/** The command a button sends, before any choice is made on it. */
export function commandFor(r: RunState, action: Action): Command {
  switch (action) {
    case "cancel":
      return { action, keep_pane: false };
    case "retry":
      return { action, supersede: uncertainNow(r) };
    case "resolve":
      return { action, as: null, reason: "" };
    case "mark_lost":
      return { action, reason: "" };
  }
}

/** Whether a command can go: a reason where one is needed, and Resolve's `as` chosen. */
export const commandReady = (c: Command) =>
  c.action === "resolve" ? c.as !== null && c.reason.trim().length > 0 : c.action === "mark_lost" ? c.reason.trim().length > 0 : true;

/**
 * `POST /api/v1/runs/{run}/commands`'s body: its command ID, the revision
 * shown, and `attempt`, the attempt shown when its form opened
 * (`expected_attempt`): if another attempt has replaced it meanwhile, the
 * hub refuses the command rather than doing it to the new one.
 */
export function commandBody(r: Pick<RunState, "revision">, c: Command, commandId: string, attempt?: number | null): Record<string, unknown> {
  const body: Record<string, unknown> = { command_id: commandId, action: c.action, expected_revision: r.revision };
  if (attempt != null) body.expected_attempt = attempt;
  switch (c.action) {
    case "cancel":
      body.keep_pane = c.keep_pane;
      if (c.reason?.trim()) body.reason = c.reason.trim();
      break;
    case "retry":
      body.supersede = c.supersede;
      break;
    case "resolve":
      body.as = c.as;
      body.reason = c.reason.trim();
      break;
    case "mark_lost":
      body.reason = c.reason.trim();
      break;
  }
  return body;
}

/**
 * A form's command ID: the same one while what it would send is the same
 * (the action, its choices, the revision and attempt shown), so pressing
 * again after "it may have gone through" gets the hub's first answer back
 * (§9.1), and a new one once any of that changes.
 */
export class CommandIds {
  private key: string | null = null;
  private id = "";
  private make: () => string;
  constructor(make: () => string = newCommandId) {
    this.make = make;
  }
  for(r: Pick<RunState, "revision">, c: Command, attempt?: number | null): string {
    const key = JSON.stringify([r.revision, attempt ?? null, c]);
    if (key !== this.key) {
      this.key = key;
      this.id = this.make();
    }
    return this.id;
  }
}

/** A new 128-bit ID as 32 lowercase hex, as `command_id` takes it. */
export function newCommandId(): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  return Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
}

// ---- reading and commanding ----

/** One HTTP answer: its status, ETag and body (JSON, or the text when it isn't). */
export type Got = { status: number; etag: string | null; body: unknown };
/** What reaches the hub. It throws only when nothing came back. */
export type Fetcher = (path: string, init?: { method?: "GET" | "POST"; body?: unknown; etag?: string | null }) => Promise<Got>;

/** The API's error in an answer, or a plain one made from what came back. */
export function errorOf(g: Got): ApiErrorBody {
  const b = g.body as { error?: unknown } | null;
  if (b && typeof b === "object" && b.error && typeof b.error === "object") {
    const e = b.error as Partial<ApiErrorBody>;
    return { ...e, code: e.code ?? "unknown", message: e.message ?? `The hub answered ${g.status}.` } as ApiErrorBody;
  }
  if (b && typeof b === "object" && typeof b.error === "string") return { code: "unknown", message: b.error };
  return { code: "unknown", message: typeof g.body === "string" && g.body.trim() ? g.body.trim() : `The hub answered ${g.status}.` };
}

/** Where a command left things. */
export type Sent =
  /** It went through: the run as it is now. */
  | { kind: "done"; run: RunState }
  /**
   * The run changed since it was read (409 `stale_revision`): it as it is
   * now, and whether the command is still one it takes. Ask again. When
   * reading it again failed, `run` is null and `reread` says why.
   */
  | { kind: "stale"; message: string; run: RunState | null; again: boolean; reread?: string }
  /** Refused (`invalid_state`, `already_ended`, a missing reason): the API's own message. */
  | { kind: "refused"; code: string; message: string }
  /** Nothing came back after it was sent: it may have gone through. */
  | { kind: "unknown"; message: string };

export const runPath = (id: string) => `/api/v1/runs/${encodeURIComponent(id)}`;

/** How long a command waits for the hub before its outcome is unknown (`wh run`'s exit 3). */
export const COMMAND_TIMEOUT_MS = 30_000;

/**
 * Send a command on a run as it was read (§9.5, as `wh run` does): its
 * command ID, the revision read and the attempt shown. On `stale_revision`,
 * the run is read again so the person sees what changed and is asked again.
 */
export async function sendCommand(f: Fetcher, r: RunState, c: Command, commandId: string = newCommandId(), attempt?: number | null): Promise<Sent> {
  let g: Got;
  try {
    g = await f(`${runPath(r.run)}/commands`, { method: "POST", body: commandBody(r, c, commandId, attempt) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? `The hub didn't answer in ${COMMAND_TIMEOUT_MS / 1000} s` : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${r.alias} again.` };
  }
  if (g.status >= 200 && g.status < 300) {
    const run = (g.body as { run?: RunState } | null)?.run;
    if (run) return { kind: "done", run };
    return { kind: "unknown", message: `The hub's answer had no run: look at ${r.alias} again.` };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  let fresh: RunState | null = null;
  let reread: string | undefined;
  try {
    const again = await f(runPath(r.run));
    if (again.status === 200) fresh = again.body as RunState;
    else reread = errorOf(again).message;
  } catch (e) {
    reread = (e as Error).message || "the hub didn't answer";
  }
  if (!fresh) return { kind: "stale", message: err.message, run: null, again: false, reread: reread ?? "the hub's answer had no run" };
  return { kind: "stale", message: err.message, run: fresh, again: !!fresh.permitted?.includes(c.action) };
}

/** Past this many runs in one burst, their docket's list is read once instead of each run. */
export const BURST_READS = 5;

/** What a read holds of one run: it, and the ETag of the bytes it came as (only from its own GET). */
type Held = { run: RunState; etag: string | null };

/**
 * The runs the app has read, shared by every view of them: a docket's list,
 * a run's detail, the Inbox's actions. It re-reads only what a `run` event
 * names (§9.2), and only while a view shows it: a run it holds, with
 * `If-None-Match`, unless it holds that revision already; and a docket's
 * list when the run is new to it. What no view shows is forgotten instead,
 * so the next view to show it reads it fresh. Reads of one thing never
 * overlap, and come at most once per gap.
 */
export class RunBook {
  private runs = new Map<string, Held>();
  private lists = new Map<string, { ids: string[]; more: boolean }>();
  /** How many views show each docket's list, and each run on its own. */
  private shownLists = new Map<string, number>();
  private shownRuns = new Map<string, number>();
  private busy = new Map<string, { again: boolean; reading: boolean; done: Promise<void> }>();
  private subs = new Set<() => void>();
  private started = new Map<string, number>();
  private seen = new WeakSet<object>();
  /** Bumped on every change, so a view can tell it moved on. */
  version = 0;
  private gap: number;
  private now: () => number;
  private sleep: (ms: number) => Promise<void>;

  private f: Fetcher;

  /**
   * `gap`: the least time between two reads of one thing (a second, as the
   * app's other reads), so a stream of revisions can't read faster.
   */
  constructor(f: Fetcher, o: { gap?: number; now?: () => number; sleep?: (ms: number) => Promise<void> } = {}) {
    this.f = f;
    this.gap = o.gap ?? 1000;
    this.now = o.now ?? (() => Date.now());
    this.sleep = o.sleep ?? ((ms) => new Promise((r) => setTimeout(r, ms)));
  }

  private static count(m: Map<string, number>, k: string, by: number): number {
    const n = (m.get(k) ?? 0) + by;
    if (n > 0) m.set(k, n);
    else m.delete(k);
    return n;
  }

  /** A view shows a docket's runs until the function it gets back is called. */
  showList(docket: string): () => void {
    RunBook.count(this.shownLists, docket, 1);
    return () => {
      if (RunBook.count(this.shownLists, docket, -1) === 0) this.lists.delete(docket);
    };
  }

  /**
   * A view shows one run (its detail) until the function it gets back is
   * called. Then, if no view shows it, it's forgotten: nothing follows its
   * events, so the next view to show it reads it fresh.
   */
  showRun(id: string): () => void {
    RunBook.count(this.shownRuns, id, 1);
    return () => {
      if (RunBook.count(this.shownRuns, id, -1) === 0 && !this.shown(id) && this.runs.delete(id)) this.changed();
    };
  }

  /** Whether a view shows a run: on its own, or in a docket's list that's shown. */
  private shown(id: string): boolean {
    if (this.shownRuns.has(id)) return true;
    for (const [d, l] of this.lists) if (this.shownLists.has(d) && l.ids.includes(id)) return true;
    return false;
  }

  subscribe(fn: () => void): () => void {
    this.subs.add(fn);
    return () => this.subs.delete(fn);
  }

  private changed() {
    this.version++;
    this.subs.forEach((fn) => fn());
  }

  run(id: string): RunState | undefined {
    return this.runs.get(id)?.run;
  }

  /** A docket's runs in the page's order, or undefined until read. */
  list(docket: string): RunState[] | undefined {
    const l = this.lists.get(docket);
    if (!l) return undefined;
    return orderRuns(l.ids.map((id) => this.runs.get(id)?.run).filter((r): r is RunState => !!r));
  }

  /** Whether a docket's list is longer than its first page. */
  more(docket: string): boolean {
    return !!this.lists.get(docket)?.more;
  }

  /** Keep a run as some answer gave it, unless a newer revision is held. `etag`: only from its own GET. */
  put(run: RunState, etag: string | null = null) {
    const had = this.runs.get(run.run);
    if (had && had.run.revision > run.revision) return;
    // The same revision from a list keeps what its own read said (`permitted`).
    if (had && had.run.revision === run.revision && had.run.permitted && !run.permitted) return;
    this.runs.set(run.run, { run, etag });
    const l = this.lists.get(run.docket);
    if (l && !l.ids.includes(run.run)) l.ids.push(run.run);
    this.changed();
  }

  /**
   * One read at a time per key, at most one per gap. One asked for while a
   * read is under way runs once after it; one asked for while it waits out
   * its gap is that read.
   */
  private once(key: string, read: () => Promise<void>): Promise<void> {
    const b = this.busy.get(key);
    if (b) {
      if (b.reading) b.again = true;
      return b.done;
    }
    const slot = { again: false, reading: false, done: Promise.resolve() };
    slot.done = (async () => {
      try {
        do {
          slot.again = false;
          slot.reading = false;
          const wait = (this.started.get(key) ?? -Infinity) + this.gap - this.now();
          if (wait > 0) await this.sleep(wait);
          slot.reading = true;
          this.started.set(key, this.now());
          await read();
        } while (slot.again);
      } finally {
        this.busy.delete(key);
      }
    })();
    this.busy.set(key, slot);
    return slot.done;
  }

  /** A docket's runs, every status, newest first (its first page of 200). */
  readList(docket: string): Promise<void> {
    return this.once(`list:${docket}`, async () => {
      const g = await this.f(`/api/v1/runs?docket=${encodeURIComponent(docket)}&status=all&limit=200`);
      if (g.status !== 200) throw new Error(errorOf(g).message);
      const page = g.body as { runs: RunState[]; next?: string | null };
      for (const r of page.runs) {
        const had = this.runs.get(r.run);
        if (!had || had.run.revision < r.revision) this.runs.set(r.run, { run: r, etag: null });
      }
      this.lists.set(docket, { ids: page.runs.map((r) => r.run), more: !!page.next });
      this.changed();
    });
  }

  /** One run, with `If-None-Match` when its own bytes are held: a 304 keeps them. */
  readRun(id: string): Promise<void> {
    return this.once(`run:${id}`, async () => {
      const had = this.runs.get(id);
      const g = await this.f(runPath(id), { etag: had?.etag ?? null });
      if (g.status === 304) return;
      if (g.status !== 200) throw new Error(errorOf(g).message);
      const run = g.body as RunState;
      const now = this.runs.get(id);
      if (now && now.run.revision > run.revision) return;
      this.runs.set(run.run, { run, etag: g.etag });
      const l = this.lists.get(run.docket);
      if (l && !l.ids.includes(run.run)) l.ids.push(run.run);
      this.changed();
    });
  }

  /**
   * What `run` events ask for: each named run this holds is read again
   * (unless its revision is held already), and a docket's list when a run
   * it doesn't hold is on it. Nothing else is read.
   */
  onEvents(events: Iterable<RunEvent>): Promise<void>[] {
    const reads: Promise<void>[] = [];
    const lists = new Set<string>();
    const singles: RunEvent[] = [];
    for (const ev of events) {
      const had = this.runs.get(ev.run);
      if (had) {
        if (had.run.revision >= ev.revision) continue;
        if (this.shown(ev.run)) singles.push(ev);
        else this.runs.delete(ev.run);
      } else if (this.shownLists.has(ev.docket)) {
        // Its list is shown, and maybe still being read for the first
        // time: read it (again), so a run that came meanwhile isn't missed.
        lists.add(ev.docket);
      }
    }
    // Many runs in one burst: their dockets' lists, once each, rather than
    // a read per run. A run shown only on its own is still read alone.
    const many = singles.length > BURST_READS;
    for (const ev of singles) {
      if (many && this.shownLists.has(ev.docket) && this.lists.get(ev.docket)?.ids.includes(ev.run)) lists.add(ev.docket);
      else reads.push(this.readRun(ev.run).catch(() => {}));
    }
    for (const d of lists) reads.push(this.readList(d).catch(() => {}));
    return reads;
  }

  /**
   * What's shown, read again: the stream reopened, or a pull to refresh. A
   * list's runs come with it; a run shown on its own is read on its own.
   * What isn't shown is forgotten.
   */
  rereadAll(): Promise<void>[] {
    const reads: Promise<void>[] = [];
    for (const id of this.runs.keys()) if (!this.shown(id)) this.runs.delete(id);
    for (const d of this.lists.keys()) if (this.shownLists.has(d)) reads.push(this.readList(d).catch(() => {}));
    for (const id of this.shownRuns.keys()) reads.push(this.readRun(id).catch(() => {}));
    return reads;
  }

  /**
   * One burst of the hub's events (follow.ts's `Change`), as every view of
   * runs gets it: acted on once however many views follow it.
   */
  follow(c: { all: boolean; refresh: boolean; runs: Map<string, { docket: string; revision: number }> }): Promise<void>[] {
    if (this.seen.has(c)) return [];
    this.seen.add(c);
    if (c.all || c.refresh) return this.rereadAll();
    return this.onEvents([...c.runs].map(([run, r]) => ({ run, docket: r.docket, revision: r.revision })));
  }
}

// ---- workers (`wh workers`) ----

/** A worker's slots: `2 of 4 slots free`, or `no slot limit` (the embedded worker, §8.2, §18.7). */
export function slotsWords(w: Pick<WorkerView, "capacity" | "slots" | "charged">): string {
  const UNLIMITED = 4294967295;
  if (w.capacity != null) {
    const total = w.capacity.slots_total;
    if (total >= UNLIMITED || total === 0) return "no slot limit";
    return `${w.capacity.slots_free} of ${total} slot${total === 1 ? "" : "s"} free`;
  }
  if (w.slots === null) return "no slot limit";
  if (typeof w.slots === "number") {
    if (w.slots === 0 || w.slots >= UNLIMITED) return "no slot limit";
    const free = Math.max(0, w.slots - (w.charged ?? 0));
    return `${free} of ${w.slots} slot${w.slots === 1 ? "" : "s"} free`;
  }
  return "slots unknown";
}

/** One agent capability in words: `claude-code 2.1.341`, `codex`. Accepts legacy strings too. */
export function agentCapWords(a: AgentCap | string): string {
  if (typeof a === "string") return a;
  const base = [a.app, a.version].filter(Boolean).join(" ");
  if (a.models && a.models.length > 0) return `${base} (${a.models.join(", ")})`;
  return base || "agent";
}

/** Summary line of what a worker runs on: OS/arch, runtimes, agents. */
export function workerRunsOn(caps: Capabilities | null | undefined): string {
  if (!caps) return "";
  const platform = [caps.os, caps.arch].filter(Boolean).join("/");
  const runtimes = (caps.runtimes ?? []).map((r) => [r.kind, r.version].filter(Boolean).join(" ")).join(", ");
  const agents = (caps.agents ?? []).map(agentCapWords).join(", ");
  return [platform, runtimes, agents].filter(Boolean).join(" · ");
}

/** What a worker is, in words: `this Mac's own`, `a Mac`, `a sandbox`. */
export function kindWords(kind: string): string {
  return kind === "embedded" ? "this Mac's own" : kind === "host" ? "a Mac" : kind === "sandbox" ? "a sandbox" : said(kind);
}

/** What's seen of a worker: `current`, `unreachable`, `unknown: unreconciled`. */
export function workerSeen(w: Pick<WorkerView, "observation">): string {
  const o = w.observation;
  if (!o) return "unknown";
  const why = "reason" in o && o.reason ? `: ${said(o.reason)}` : "";
  return `${said(o.quality)}${why}`;
}

export function workerTone(w: Pick<WorkerView, "state" | "observation">): Tone {
  if (w.state === "revoked" || w.state === "quarantined") return "error";
  if (w.state === "draining") return "progress";
  const q = w.observation?.quality;
  if (q === "unreachable") return "warn";
  if (q === "current") return "working";
  if (q === "suspended") return "idle";
  return "idle";
}

/** A run's address in the app: its docket's page with its detail open (`#/d/D-57/run/r1`). */
export function runHref(alias: string): string {
  const i = alias.indexOf("/");
  if (i < 0) return `#/d/${alias}`;
  const docket = alias.slice(0, i);
  const n = alias.slice(i + 1).split(".")[0];
  return `#/d/${docket}/run/${n}`;
}

// ---- the Inbox's quarantined item (§4.6) ----

/**
 * Where a quarantined attention item's run is acted on. This hub's own (no
 * `base`): Inspect, Retry and Mark lost here. Another Mac's (fleet phase 8:
 * `base` is that hub's address, `mac` its name): this hub has no such run,
 * so no actions here, and words that say where it is and what works there.
 */
export function quarantinedPlace(a: { text: string; actions?: string[] | null }, base: string, mac: string): { here: true } | { here: false; words: string } {
  if (!base) return { here: true };
  const show = (a.actions ?? []).find((x) => x.startsWith("wh run show "));
  const alias = show ? show.slice("wh run show ".length).trim() : (a.text.split(/[\s:]/)[0] ?? "").replace(/\.\d+$/, "");
  return { here: false, words: alias ? `It's on ${mac}: wh run show ${alias} there, and retry or mark it lost there.` : `It's on ${mac}: settle it there.` };
}
