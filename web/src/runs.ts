// Run milestones in the timeline: each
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
    case "waking":
      return `Run ${attempt} waking`;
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

// ---- runs and workers, as the owner API answers them ----
//
// The words are the CLI's (`wh run show`, `wh run ls`, `wh workers`), so a
// run reads the same in a terminal, the web and the phone. Everything here
// is pure but `RunBook`'s reads, which go through the `Fetcher` it's given,
// so `npm test` runs all of it.

export type RunStatus =
  | "queued"
  | "placing"
  | "starting"
  | "running"
  | "waiting"
  | "suspended"
  | "waking"
  | "finishing"
  | "uncertain"
  | "stopping"
  | "ended";
export type AttemptPhase =
  | "offered"
  | "reserved"
  | "preparing"
  | "starting"
  | "running"
  | "waiting"
  | "suspended"
  | "waking"
  | "finishing"
  | "stopping"
  | "unknown"
  | "quarantined"
  | "ended";

/** How fresh the live view of an attempt (or a worker) is. */
export type Observation =
  | { quality: "current"; age_ms?: number }
  | { quality: "stale"; age_ms?: number; reason?: string }
  | { quality: "suspended"; since?: string; wake?: string }
  | { quality: "waking"; since?: string }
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
  binding?: {
    binding?: string;
    generation?: number;
    worker?: string;
    block?: string;
    label?: string;
    state?: string;
    session?: string;
    blocked_by?: { delivery: string; state: string } | null;
  } | null;
  end?: { outcome: string; reason: string; at: string; exit?: number | null; late?: string[] } | null;
  created_at: string;
};

/** One of a run's commands, as `permitted` names them. */
export type Action = "cancel" | "retry" | "resolve" | "mark_lost" | "wake";

export type RunAllocation = { attempt: number; class: string; amount: number; state: string };

/** One file handed back in a role's result. */
export type FileRef = {
  path: string;
  digest: string;
  bytes: number;
};

/** One admitted role result on `RunState.results`. */
export type ResultView = {
  attempt: AttemptRef;
  name: string;
  version: number;
  marker: string;
  files: FileRef[];
  at: string;
};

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
  /** Admitted role results. */
  results?: ResultView[];
  /** Timestamp when a controller requested `finish`. */
  finish_requested_at?: string | null;
  /** What a command may do now: only `GET /api/v1/runs/{run}` and the feed say. */
  permitted?: Action[];
  /** A live remote binding's status, waiting permission prompt, and observation (`control::live`). */
  live?: {
    state?: string | null;
    state_since?: string | null;
    prompt?: { record: string; updated_at: string; kind?: string | null; words?: string | null; digest: string; options?: import("./api").PromptOption[] } | null;
    seen?: Observation | null;
  } | null;
};

/** `{"error": ApiError}`'s inside. */
export type ApiErrorBody = {
  code: string;
  message: string;
  retry?: string;
  retry_after_ms?: number;
  correlation?: string;
  revision?: number;
  run?: string;
  docket?: string;
  delivery?: string;
  binding?: string;
};

/** One agent capability reported by a worker. */
export type AgentCap = {
  app: "claude-code" | "codex" | "agy" | "pi" | string;
  version?: string | null;
  hooks: boolean;
  models?: string[];
};

/** One runtime capability reported by a worker. */
export type RuntimeCap = {
  kind: string;
  version?: string;
  instance?: string;
  boot?: string;
  create_idempotency?: "none" | "server_lifetime" | string;
  coverage?: boolean;
  input?: { readiness: boolean; paste: boolean; keys: boolean; answers?: string[] };
};

/** Workspace capabilities reported by a worker. */
export type WorkspaceCaps = {
  folder: boolean;
  modes: string[];
  local_clone: boolean;
  bundles: boolean;
  repos?: string[];
};

/** A worker's reported capabilities in full. */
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

/** A worker's current grant. */
export type Grant = {
  revision?: number;
  projects?: string[];
  roles?: string[];
  pools?: string[];
  max_slots?: number;
  trust?: string;
  labels?: string[];
};

/** Live capacity report from a worker. */
export type CapacityNow = {
  slots_free: number;
  slots_total: number;
  unmanaged_agents?: number;
  disk_free_mb?: number;
  draining?: boolean;
};

/** Runtime inventory coverage as served on RuntimeView (`src/execution/wire.rs`). */
export type Coverage =
  | { coverage: "complete" }
  | { coverage: "partial"; missing: string[] }
  | { coverage: "failed"; why: string };

/** One runtime as served on WorkerView. */
export type RuntimeView = {
  instance: string;
  boot: string;
  backend: string;
  coverage: Coverage;
  quarantined: boolean;
};

/** A remote worker's link diagnostics. */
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

/** One live or held attempt brief on WorkerView. */
export type AttemptBrief = {
  attempt: AttemptRef;
  alias: string;
  phase: AttemptPhase;
  observation: Observation;
  held: boolean;
};

/** Configurable per-worker keys accepted by `PATCH /api/v1/workers/{worker}/config`. */
export const WORKER_CONFIG_KEYS = [
  "slots",
  "min_disk_mb",
  "register_deadline_s",
  "rex",
  "power_keep_awake",
  "power_on_battery",
  "report_unmanaged",
  "checkouts",
  "allowed_folders",
  "path_dirs",
] as const;

export type WorkerConfigKey = (typeof WORKER_CONFIG_KEYS)[number];

/** Versioned per-worker managed or local configuration (`src/execution/worker.rs`). */
export type WorkerConfig = {
  revision: number;
  slots?: number | null;
  min_disk_mb?: number | null;
  register_deadline_s?: number | null;
  rex?: "auto" | "api" | "cli" | string | null;
  power_keep_awake?: boolean | null;
  power_on_battery?: boolean | null;
  report_unmanaged?: boolean | null;
  checkouts?: Record<string, string> | null;
  allowed_folders?: string[] | null;
  path_dirs?: string[] | null;
};

/** Live config provenance & health report sent by a worker over `config.v1`. */
export type WorkerConfigReport = {
  applied_revision: number;
  local: WorkerConfig;
  effective: WorkerConfig;
  locked_keys?: string[];
  slots_ceiling?: number | null;
  version?: string | null;
  commit?: string | null;
  branch?: string | null;
  rex_backend?: string | null;
  rex_reason?: string | null;
};

/** Response payload for `GET` and `PATCH /api/v1/workers/{worker}/config`. */
export type WorkerConfigView = {
  worker: string;
  label: string;
  revision: number;
  desired: WorkerConfig;
  report?: WorkerConfigReport | null;
  effective: WorkerConfig;
  locked_keys: string[];
  capabilities?: Capabilities | null;
};

/** A worker as served by the owner API and change feed. */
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
  /** Control-plane managed config overrides (Sprint 3 `config.v1`). */
  config?: WorkerConfig | null;
  /** Worker-reported applied revision, local overrides, locks, and runtime info. */
  config_report?: WorkerConfigReport | null;
  /** Signing key algorithm (`mldsa65` or legacy `ed25519`). */
  key_algorithm?: string | null;
};

/** Optional health telemetry reported by a sandbox provider (`ProviderView.health`). */
export type ProviderHealth = {
  yard_ok?: boolean;
  yard_error?: string | null;
  codex_auth?: "ok" | "expiring" | "permanently_invalid" | "unconfigured" | string | null;
  codex_auth_detail?: string | null;
  tailscale_socks5_ok?: boolean | null;
  tailscale_error?: string | null;
  checked_at?: string | null;
};

export type ProviderHealthChip = {
  key: string;
  label: string;
  tone: "working" | "warn" | "error";
  title?: string;
};

export type ProviderHealthBanner = {
  key: string;
  tone: "warn" | "error";
  headline: string;
  detail: string;
};

export type ProviderHealthSummary = {
  ok: boolean;
  chips: ProviderHealthChip[];
  banners: ProviderHealthBanner[];
};

/** Summarize optional `ProviderView.health` into concise row chips and detail warnings. */
export function providerHealthSummary(health?: ProviderHealth | null): ProviderHealthSummary | null {
  if (!health) return null;
  const chips: ProviderHealthChip[] = [];
  const banners: ProviderHealthBanner[] = [];

  if (health.yard_ok === false) {
    const err = health.yard_error?.trim() || "Yard API is unreachable.";
    chips.push({ key: "yard", label: "Yard unreachable", tone: "error", title: err });
    banners.push({ key: "yard", tone: "error", headline: "Yard API unreachable", detail: err });
  }

  if (health.codex_auth === "permanently_invalid") {
    const detail = health.codex_auth_detail?.trim();
    const msg = detail
      ? `${detail} Re-seed Codex credentials in the Yard cluster secret.`
      : "Re-seed Codex OAuth credentials in the Yard cluster secret and restart the provider.";
    chips.push({ key: "codex", label: "Codex auth invalid", tone: "error", title: msg });
    banners.push({ key: "codex", tone: "error", headline: "Codex auth invalid", detail: msg });
  } else if (health.codex_auth === "expiring") {
    const detail = health.codex_auth_detail?.trim() || "Refresh or re-seed Codex OAuth credentials before expiry.";
    chips.push({ key: "codex", label: "Codex auth expiring", tone: "warn", title: detail });
    banners.push({ key: "codex", tone: "warn", headline: "Codex auth expiring", detail });
  }

  if (health.tailscale_socks5_ok === false) {
    const err = health.tailscale_error?.trim() || "Tailscale SOCKS5 proxy is unreachable.";
    chips.push({ key: "tailscale", label: "Tailscale SOCKS5 down", tone: "error", title: err });
    banners.push({ key: "tailscale", tone: "error", headline: "Tailscale SOCKS5 down", detail: err });
  }

  if (chips.length === 0) {
    chips.push({
      key: "ok",
      label: "Yard OK",
      tone: "working",
      title: health.checked_at ? `Yard provider healthy · checked ${health.checked_at}` : "Yard provider healthy",
    });
    return { ok: true, chips, banners };
  }
  return { ok: false, chips, banners };
}

/** A sandbox provider as served by `/api/v1/providers*` and the `provider:` feed subject. */
export type ProviderView = {
  provider: string;
  label: string;
  kind: string;
  state: string;
  enrollment?: number;
  revision: number;
  observation: Observation;
  grant?: Grant | null;
  pools: PoolView[];
  link?: LinkView | null;
  attempts: AttemptBrief[];
  quarantine_reason?: string | null;
  last_seen_at?: string | null;
  /** Signing key algorithm (`mldsa65` or legacy `ed25519`). */
  key_algorithm?: string | null;
  /** Optional provider health diagnostics (Yard API, Codex auth, Tailscale SOCKS5). */
  health?: ProviderHealth | null;
};

/** One pool member on PoolView. */
export type PoolMember = {
  worker: string;
  label: string;
  state: string;
};

/** A provider pool's offer as served (`src/execution/wire.rs`). */
export type PoolOffer = {
  pool: string;
  template: string;
  capabilities: Capabilities;
  affinity: "docket" | "lineage" | "none";
  max?: number | null;
};

/** A host pool or provider pool. */
export type PoolView = {
  name: string;
  kind: "host" | "provider";
  generation: number;
  provider?: string | null;
  description?: string | null;
  projects: string[];
  roles: string[];
  members: PoolMember[];
  offer?: PoolOffer | null;
  revision: number;
};

/** M4 effect ledger kinds. */
export type EffectKind = "push" | "pr_create" | "review_post" | "comment_reply" | "issue_comment" | "reviewers_request" | string;

/** M4 effect ledger states. */
export type EffectState = "proposed" | "authorized" | "sending" | "confirmed" | "unknown" | "denied" | "invalidated" | "failed" | string;

/** Owner actions permitted on an effect. */
export type EffectAction = "authorize" | "deny" | "resolve" | "lookup" | "retry";

export type BasisKind = "approval" | "policy" | "rule" | string;

export type Basis = {
  kind: BasisKind;
  entry?: string | null;
  detail: string;
};

/** Provider receipt returned when an effect is confirmed. */
export type ProviderReceipt =
  | { kind: "pushed"; branch: string; sha: string }
  | { kind: "pr"; number: number; url: string; reused: boolean }
  | { kind: "review"; id: number; url: string; state: string }
  | { kind: "comment"; id: number; url: string }
  | { kind: "requested"; reviewers: string[] }
  | { kind: string; [key: string]: unknown };

/** One lookup attempt record on `GET /api/v1/effects/{effect}`. */
export type LookupRecord = {
  at: string;
  found: "found" | "absent" | "failed" | string;
  detail?: string | null;
};

/** Effect view served by `/api/v1/effects*` and the `effect:` feed subject. */
export type EffectView = {
  effect: string;
  op_key: string;
  kind: EffectKind;
  controller: string;
  docket: string;
  run?: string | null;
  repo: string;
  target: string;
  payload: string;
  state: EffectState;
  basis?: Basis | null;
  sends: number;
  receipt?: ProviderReceipt | null;
  reason?: string | null;
  detail?: string | null;
  resolved_by?: string | null;
  parent?: string | null;
  handled_at?: string | null;
  revision: number;
  permitted: string[];
  created_at: string;
  updated_at: string;
};

/** `GET /api/v1/effects/{effect}` response: `EffectView` plus the last 10 lookups. */
export type EffectDetailResponse = EffectView & {
  lookups?: LookupRecord[];
};

export type EffectsListResponse = {
  effects: EffectView[];
  next?: string | null;
};

/** Writable workspace lineage state. */
export type LineageState = "live" | "moving" | "parked" | "ended" | string;

export type ExcludeWhy = "ignored" | "oversized" | "symlink_outside" | "lfs" | "submodule" | "hard_link" | "special_file" | "unsafe_path" | string;

export type Excluded = {
  path: string;
  why: ExcludeWhy;
};

export type LineageCheckpoint = {
  digest: string;
  tip: string;
  tree: string;
  excluded: Excluded[];
  creator: AttemptRef;
  at: string;
};

/** Lineage view served by `/api/v1/lineages/{lineage}` and the `lineage:` feed subject. */
export type LineageView = {
  lineage: string;
  repo: string;
  docket: string;
  worker?: string | null;
  label?: string | null;
  generation: number;
  state: LineageState;
  reason?: string | null;
  last_writer?: AttemptRef | null;
  checkpoint?: LineageCheckpoint | null;
  revision: number;
};

/** Reply body of `preview_move`. */
export type PreviewMove = {
  checkpoint: string;
  tip: string;
  excluded: Excluded[];
  lost_attempt?: AttemptRef | null;
  expected_checkpoint: string;
};

/** Explicit loss acknowledgement for `move` or `restore_from_branch`. */
export type AcceptLoss = {
  checkpoint?: string | null;
  lost_attempt: AttemptRef;
};

/** One subject in the change feed. Unknown kinds are skipped safely. */
export type FeedSubject =
  | { kind: "run"; run: string }
  | { kind: "worker"; worker: string }
  | { kind: "pool"; pool: string }
  | { kind: "provider"; provider: string }
  | { kind: "docket"; docket: string }
  | { kind: "effect"; effect: string }
  | { kind: "lineage"; lineage: string }
  | { kind: string; [key: string]: unknown };

/** One item in a snapshot page or changes page. */
export type FeedChange = {
  seq: number;
  subject: FeedSubject;
  op: "upsert" | "remove";
  revision: number;
  object?: unknown;
};

export type SnapshotPage = {
  cursor: string;
  items: FeedChange[];
  page?: string | null;
};

export type ChangesPage = {
  changes: FeedChange[];
  next: string;
  more: boolean;
};

/** Parse the numeric sequence from an opaque cursor `c1.<epoch>.<seq>`. */
export function parseCursorSeq(cursor: string | null | undefined): number {
  if (!cursor) return 0;
  const parts = cursor.split(".");
  if (parts.length !== 3) return 0;
  const n = Number(parts[2]);
  return Number.isFinite(n) && n >= 0 ? n : 0;
}

/** The `run` event on `/api/events`. */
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
  if (a.reason === "other") return a.prior_phase ? `(was ${said(a.prior_phase)})` : null;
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
  return q === "stale" || q === "unreachable" || q === "suspended" || q === "waking" ? seenWords(a) : null;
}

/** How an attempt ended: `canceled: canceled by owner, exit 0`, or `completed`. */
export function endWords(a: AttemptState): string | null {
  const e = a.end;
  if (!e) return null;
  const why = e.reason && e.reason !== "other" ? said(e.reason).trim() : "";
  return `${said(e.outcome)}${why ? `: ${why}` : ""}${e.exit != null ? `, exit ${e.exit}` : ""}`;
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
    case "waking":
      return "progress";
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

/** Whether a run can be woken right now with one click (`status === "suspended"` and `"wake"` permitted or unstated). */
export function canWakeRun(r: Pick<RunState, "status" | "permitted">): boolean {
  return r.status === "suspended" && (r.permitted === undefined || r.permitted.includes("wake"));
}

/** A command as a person asks for it. */
export type Command =
  | { action: "cancel"; keep_pane: boolean; reason?: string }
  | { action: "retry"; supersede: boolean }
  /** `as` has no default, as `wh run resolve` requires `--as`. */
  | { action: "resolve"; as: "lost" | "canceled" | null; reason: string }
  | { action: "mark_lost"; reason: string }
  | { action: "wake" };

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
    case "wake":
      return { action, label: "Wake", ask: "Wake this sandbox now?", needsReason: false, detail: `${r.alias} resumes its suspended sandbox.` };
  }
}

/**
 * The actions a run offers now: its `permitted` list, in its order, and
 * nothing else. A retry of an uncertain or quarantined attempt supersedes
 * it first (`wh run retry --supersede`); of an ended run it doesn't.
 */
export function actionsFor(r: RunState): ActionView[] {
  const known: Action[] = ["wake", "cancel", "retry", "resolve", "mark_lost"];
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
    case "wake":
      return { action: "wake" };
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
 * again after "it may have gone through" gets the hub's first answer back,
 * and a new one once any of that changes.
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
export type Fetcher = (path: string, init?: { method?: "GET" | "POST" | "PUT" | "PATCH" | "DELETE"; body?: unknown; etag?: string | null }) => Promise<Got>;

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
 * Send a command on a run as it was read (as `wh run` does): its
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

/**
 * One-click Wake command for a suspended sandbox run (`POST /api/v1/runs/{run}/commands`
 * with `{ command_id, action: "wake", expected_revision }`).
 */
export function wakeRun(
  f: Fetcher,
  r: Pick<RunState, "run" | "alias" | "revision">,
  commandId: string = newCommandId(),
): Promise<Sent> {
  return sendCommand(f, r as RunState, { action: "wake" }, commandId);
}

/** Past this many runs in one burst, their docket's list is read once instead of each run. */
export const BURST_READS = 5;

/** What a read holds of one run: it, and the ETag of the bytes it came as (only from its own GET). */
type Held = { run: RunState; etag: string | null };

/** Error from a change-feed HTTP read, carrying server backoff (`retry_after_ms`) if sent. */
class FeedError extends Error {
  retryAfterMs?: number;
  status?: number;
  constructor(message: string, opts: { retryAfterMs?: number; status?: number } = {}) {
    super(message);
    this.retryAfterMs = opts.retryAfterMs;
    this.status = opts.status;
  }
}

/**
 * The runs, workers and pools the app holds, shared by every view of them.
 *
 * In M3 it follows the change feed: a snapshot page by page, then `changes`
 * from its cursor. Every subject is ordered by its change row's `seq`
 * (higher wins; repeated or older changes are no-ops; `remove` drops it).
 * A 410 `cursor_expired` drops every cached object (`resyncing = true`, so
 * nothing stale shows as actionable) and takes a fresh snapshot. Failed
 * feed reads retry with exponential backoff, honoring `retry_after_ms`.
 *
 * Works both with `{"type": "changes", "seq": N}` hints on `/api/events`
 * and before the server sends them (falling back to pulling on M1 `run`
 * events). Also retains M2 readList/readRun compatibility when the feed
 * hasn't been started or isn't served by an older hub.
 */
/** Default kinds subscribed on `/api/v1/snapshot` and `/api/v1/changes` (S-141). */
export const FEED_KINDS = "run,worker,provider,pool,effect,lineage";

export class RunBook {
  private runs = new Map<string, Held>();
  private lists = new Map<string, { ids: string[]; more: boolean }>();
  private workersMap = new Map<string, WorkerView>();
  private providersMap = new Map<string, ProviderView>();
  private poolsMap = new Map<string, PoolView>();
  private effectsMap = new Map<string, EffectView>();
  private lineagesMap = new Map<string, LineageView>();
  /** Highest change-feed seq seen per subject (including removals), for ordering. */
  private runSeqs = new Map<string, number>();
  private workerSeqs = new Map<string, number>();
  private providerSeqs = new Map<string, number>();
  private poolSeqs = new Map<string, number>();
  private effectSeqs = new Map<string, number>();
  private lineageSeqs = new Map<string, number>();
  private maxProviderSeq = 0;
  private maxPoolSeq = 0;
  private maxEffectSeq = 0;
  private maxLineageSeq = 0;
  /** How many views show each docket's list, and each run on its own. */
  private shownLists = new Map<string, number>();
  private shownRuns = new Map<string, number>();
  private busy = new Map<string, { again: boolean; reading: boolean; done: Promise<void> }>();
  private subs = new Set<() => void>();
  private started = new Map<string, number>();
  private seen = new WeakSet<object>();
  /** Change-feed state. */
  cursor: string | null = null;
  cursorSeq = 0;
  feedActive = false;
  resyncing = false;
  hasChangesHint = false;
  private feedUnsupported = false;
  private wantedSeq = 0;
  private retryFailures = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private retryToken = 0;
  private stopped = false;
  private removedProviders = new Set<string>();
  private removedEffects = new Set<string>();
  private removedLineages = new Set<string>();
  /** Bumped on every change, so a view can tell it moved on. */
  version = 0;
  private gap: number;
  private retryBaseMs: number;
  private retryMaxMs: number;
  private now: () => number;
  private sleep: (ms: number) => Promise<void>;
  private customSleep: boolean;

  private f: Fetcher;

  /**
   * `gap`: the least time between two reads of one thing (a second, as the
   * app's other reads), so a stream of revisions can't read faster.
   */
  constructor(
    f: Fetcher,
    o: {
      gap?: number;
      now?: () => number;
      sleep?: (ms: number) => Promise<void>;
      retryBaseMs?: number;
      retryMaxMs?: number;
    } = {},
  ) {
    this.f = f;
    this.gap = o.gap ?? 1000;
    this.retryBaseMs = o.retryBaseMs ?? 500;
    this.retryMaxMs = o.retryMaxMs ?? 15_000;
    this.now = o.now ?? (() => Date.now());
    this.customSleep = !!o.sleep;
    this.sleep = o.sleep ?? ((ms) => new Promise((r) => setTimeout(r, ms)));
  }

  /** Stop any scheduled background feed retries. */
  stop() {
    this.stopped = true;
    this.clearRetry();
  }

  private clearRetry() {
    this.retryToken++;
    if (this.retryTimer !== null) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }

  private scheduleRetry(err: unknown) {
    if (this.stopped || this.feedUnsupported) return;
    this.retryFailures++;
    const exp = Math.min(this.retryMaxMs, this.retryBaseMs * Math.pow(2, this.retryFailures - 1));
    const serverWait = err instanceof FeedError && typeof err.retryAfterMs === "number" && err.retryAfterMs > 0 ? err.retryAfterMs : 0;
    const delay = Math.max(exp, serverWait);
    this.clearRetry();
    const token = this.retryToken;
    const trigger = () => {
      if (this.stopped || token !== this.retryToken) return;
      this.retryTimer = null;
      void this.pullChanges().catch(() => {});
    };
    if (this.customSleep) {
      void this.sleep(delay).then(trigger);
    } else {
      const t = setTimeout(trigger, delay);
      (t as { unref?: () => void }).unref?.();
      this.retryTimer = t;
    }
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
   * called. In M2 mode (without the feed), unshown runs are forgotten so the
   * next view reads them fresh; on the feed, all runs stay current.
   */
  showRun(id: string): () => void {
    RunBook.count(this.shownRuns, id, 1);
    return () => {
      if (RunBook.count(this.shownRuns, id, -1) === 0 && !this.feedActive && !this.shown(id) && this.runs.delete(id)) this.changed();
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
    if (this.resyncing) return undefined;
    return this.runs.get(id)?.run;
  }

  /** Highest change-feed sequence applied for a run (used to trigger placement re-reads). */
  runSeq(id: string): number {
    return this.runSeqs.get(id) ?? 0;
  }

  /** Highest change-feed sequence applied for a worker. */
  workerSeq(id: string): number {
    return this.workerSeqs.get(id) ?? 0;
  }

  /** Highest change-feed sequence applied for a provider. */
  providerSeq(id: string): number {
    return this.providerSeqs.get(id) ?? 0;
  }

  /** Highest change-feed sequence applied for any provider. */
  providersSeq(): number {
    return this.maxProviderSeq;
  }

  /** Highest change-feed sequence applied for any pool. */
  poolsSeq(): number {
    return this.maxPoolSeq;
  }

  /** Highest change-feed sequence applied for an effect. */
  effectSeq(id: string): number {
    return this.effectSeqs.get(id) ?? 0;
  }

  /** Highest change-feed sequence applied for any effect. */
  effectsSeq(): number {
    return this.maxEffectSeq;
  }

  /** Highest change-feed sequence applied for a lineage. */
  lineageSeq(name: string): number {
    return this.lineageSeqs.get(name) ?? 0;
  }

  /** Highest change-feed sequence applied for any lineage. */
  lineagesSeq(): number {
    return this.maxLineageSeq;
  }

  /** All workers currently held from the feed, sorted by label (undefined while unsynced or resyncing). */
  workers(): WorkerView[] | undefined {
    if (!this.feedActive || this.resyncing) return undefined;
    return [...this.workersMap.values()].sort((a, b) => a.label.localeCompare(b.label) || a.worker.localeCompare(b.worker));
  }

  /** One worker from the feed. */
  worker(id: string): WorkerView | undefined {
    if (this.resyncing) return undefined;
    return this.workersMap.get(id);
  }

  /** All providers currently held from the feed or direct reads, sorted by label (undefined while unsynced or resyncing). */
  providers(): ProviderView[] | undefined {
    if (this.resyncing) return undefined;
    if (!this.feedActive && this.providersMap.size === 0) return undefined;
    return [...this.providersMap.values()].sort((a, b) => a.label.localeCompare(b.label) || a.provider.localeCompare(b.provider));
  }

  /** One provider from the book. */
  provider(id: string): ProviderView | undefined {
    if (this.resyncing) return undefined;
    return this.providersMap.get(id);
  }

  /** Store a provider from a direct read or command response without clobbering a newer revision or resurrecting a removal. */
  putProvider(provider: ProviderView) {
    if (this.removedProviders.has(provider.provider)) return;
    const had = this.providersMap.get(provider.provider);
    if (had && had.revision > provider.revision) return;
    if (this.feedActive && this.providerSeqs.has(provider.provider) && had && had.revision === provider.revision) return;
    this.providersMap.set(provider.provider, provider);
    this.changed();
  }

  /** All pools currently held from the feed, sorted by name (undefined while unsynced or resyncing). */
  pools(): PoolView[] | undefined {
    if (!this.feedActive || this.resyncing) return undefined;
    return [...this.poolsMap.values()].sort((a, b) => a.name.localeCompare(b.name));
  }

  /** One pool from the feed. */
  pool(name: string): PoolView | undefined {
    if (this.resyncing) return undefined;
    return this.poolsMap.get(name);
  }

  /** All effects currently held (newest first; undefined while resyncing or before any read/feed). */
  effects(): EffectView[] | undefined {
    if (this.resyncing) return undefined;
    if (!this.feedActive && this.effectsMap.size === 0) return undefined;
    return [...this.effectsMap.values()].sort((a, b) => b.created_at.localeCompare(a.created_at) || b.effect.localeCompare(a.effect));
  }

  /** Effects belonging to a docket (newest first). */
  effectsForDocket(docket: string): EffectView[] | undefined {
    if (this.resyncing) return undefined;
    if (!this.feedActive && this.effectsMap.size === 0) return undefined;
    return [...this.effectsMap.values()]
      .filter((e) => e.docket === docket)
      .sort((a, b) => b.created_at.localeCompare(a.created_at) || b.effect.localeCompare(a.effect));
  }

  /** One effect from the book. */
  effect(id: string): EffectView | undefined {
    if (this.resyncing) return undefined;
    return this.effectsMap.get(id);
  }

  /** Store an effect from a direct read or command response without clobbering a newer revision or resurrecting a feed removal. */
  putEffect(effect: EffectView) {
    if (this.removedEffects.has(effect.effect)) return;
    const had = this.effectsMap.get(effect.effect);
    if (had && had.revision > effect.revision) return;
    if (this.feedActive && this.effectSeqs.has(effect.effect) && had && had.revision === effect.revision) return;
    this.effectsMap.set(effect.effect, effect);
    this.changed();
  }

  /** All lineages currently held (sorted by name; undefined while resyncing or before any read/feed). */
  lineages(): LineageView[] | undefined {
    if (this.resyncing) return undefined;
    if (!this.feedActive && this.lineagesMap.size === 0) return undefined;
    return [...this.lineagesMap.values()].sort((a, b) => a.lineage.localeCompare(b.lineage));
  }

  /** Lineages belonging to a docket. */
  lineagesForDocket(docket: string): LineageView[] | undefined {
    if (this.resyncing) return undefined;
    if (!this.feedActive && this.lineagesMap.size === 0) return undefined;
    return [...this.lineagesMap.values()].filter((l) => l.docket === docket).sort((a, b) => a.lineage.localeCompare(b.lineage));
  }

  /** One lineage from the book. */
  lineage(name: string): LineageView | undefined {
    if (this.resyncing) return undefined;
    return this.lineagesMap.get(name);
  }

  /** Store a lineage from a direct read or command response without clobbering a newer revision or resurrecting a feed removal. */
  putLineage(lineage: LineageView) {
    if (this.removedLineages.has(lineage.lineage)) return;
    const had = this.lineagesMap.get(lineage.lineage);
    if (had && had.revision > lineage.revision) return;
    if (this.feedActive && this.lineageSeqs.has(lineage.lineage) && had && had.revision === lineage.revision) return;
    this.lineagesMap.set(lineage.lineage, lineage);
    this.changed();
  }

  /** A docket's runs in the page's order, or undefined until read. */
  list(docket: string): RunState[] | undefined {
    if (this.resyncing) return undefined;
    const l = this.lists.get(docket);
    if (this.feedActive) {
      const byId = new Map<string, RunState>();
      for (const h of this.runs.values()) if (h.run.docket === docket) byId.set(h.run.run, h.run);
      if (l) {
        for (const id of l.ids) {
          const r = this.runs.get(id)?.run;
          if (r && r.docket === docket) byId.set(r.run, r);
        }
      }
      return orderRuns([...byId.values()]);
    }
    if (!l) return undefined;
    return orderRuns(l.ids.map((id) => this.runs.get(id)?.run).filter((r): r is RunState => !!r));
  }

  /** Whether a docket's list is longer than its first page. */
  more(docket: string): boolean {
    return !!this.lists.get(docket)?.more;
  }

  /** Keep a run as some answer gave it, unless a newer revision or feed seq is held. `etag`: only from its own GET. */
  put(run: RunState, etag: string | null = null) {
    const had = this.runs.get(run.run);
    if (had && had.run.revision > run.revision) return;
    // Do not overwrite feed-authoritative state at the same revision.
    if (this.feedActive && this.runSeqs.has(run.run) && had && had.run.revision === run.revision && had.run.permitted) return;
    // The same revision from a list keeps what its own read said (`permitted`).
    if (had && had.run.revision === run.revision && had.run.permitted && !run.permitted) return;
    this.runs.set(run.run, { run, etag });
    const l = this.lists.get(run.docket);
    if (l && !l.ids.includes(run.run)) l.ids.push(run.run);
    this.changed();
  }

  /**
   * Apply one change from a snapshot or changes page.
   * Higher `seq` wins; a repeated or older `seq` is a no-op; `remove` drops
   * the subject. Unknown subject kinds are ignored safely.
   */
  applyChange(ch: FeedChange): boolean {
    if (!ch || !ch.subject || typeof ch.subject.kind !== "string") return false;
    switch (ch.subject.kind) {
      case "run": {
        const id = typeof ch.subject.run === "string" ? ch.subject.run : "";
        if (!id) return false;
        const prev = this.runSeqs.get(id) ?? -1;
        if (ch.seq <= prev) return false;
        this.runSeqs.set(id, ch.seq);
        if (ch.op === "remove") {
          const had = this.runs.delete(id);
          for (const l of this.lists.values()) {
            const idx = l.ids.indexOf(id);
            if (idx >= 0) l.ids.splice(idx, 1);
          }
          return had;
        }
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          const r = ch.object as RunState;
          this.runs.set(id, { run: r, etag: null });
          const l = this.lists.get(r.docket);
          if (l && !l.ids.includes(id)) l.ids.push(id);
          return true;
        }
        return false;
      }
      case "worker": {
        const id = typeof ch.subject.worker === "string" ? ch.subject.worker : "";
        if (!id) return false;
        const prev = this.workerSeqs.get(id) ?? -1;
        if (ch.seq <= prev) return false;
        this.workerSeqs.set(id, ch.seq);
        if (ch.op === "remove") return this.workersMap.delete(id);
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          this.workersMap.set(id, ch.object as WorkerView);
          return true;
        }
        return false;
      }
      case "provider": {
        const id = typeof ch.subject.provider === "string" ? ch.subject.provider : "";
        if (!id) return false;
        const prev = this.providerSeqs.get(id) ?? -1;
        if (ch.seq <= prev) return false;
        this.providerSeqs.set(id, ch.seq);
        if (ch.seq > this.maxProviderSeq) this.maxProviderSeq = ch.seq;
        if (ch.op === "remove") {
          this.removedProviders.add(id);
          return this.providersMap.delete(id);
        }
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          this.removedProviders.delete(id);
          this.providersMap.set(id, ch.object as ProviderView);
          return true;
        }
        return false;
      }
      case "pool": {
        const name = typeof ch.subject.pool === "string" ? ch.subject.pool : "";
        if (!name) return false;
        const prev = this.poolSeqs.get(name) ?? -1;
        if (ch.seq <= prev) return false;
        this.poolSeqs.set(name, ch.seq);
        if (ch.seq > this.maxPoolSeq) this.maxPoolSeq = ch.seq;
        if (ch.op === "remove") return this.poolsMap.delete(name);
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          this.poolsMap.set(name, ch.object as PoolView);
          return true;
        }
        return false;
      }
      case "effect": {
        const id = typeof ch.subject.effect === "string" ? ch.subject.effect : "";
        if (!id) return false;
        const prev = this.effectSeqs.get(id) ?? -1;
        if (ch.seq <= prev) return false;
        this.effectSeqs.set(id, ch.seq);
        if (ch.seq > this.maxEffectSeq) this.maxEffectSeq = ch.seq;
        if (ch.op === "remove") {
          this.removedEffects.add(id);
          return this.effectsMap.delete(id);
        }
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          this.removedEffects.delete(id);
          this.effectsMap.set(id, ch.object as EffectView);
          return true;
        }
        return false;
      }
      case "lineage": {
        const name = typeof ch.subject.lineage === "string" ? ch.subject.lineage : "";
        if (!name) return false;
        const prev = this.lineageSeqs.get(name) ?? -1;
        if (ch.seq <= prev) return false;
        this.lineageSeqs.set(name, ch.seq);
        if (ch.seq > this.maxLineageSeq) this.maxLineageSeq = ch.seq;
        if (ch.op === "remove") {
          this.removedLineages.add(name);
          return this.lineagesMap.delete(name);
        }
        if (ch.op === "upsert" && ch.object && typeof ch.object === "object") {
          this.removedLineages.delete(name);
          this.lineagesMap.set(name, ch.object as LineageView);
          return true;
        }
        return false;
      }
      default:
        // docket hints or future kinds: ignored safely.
        return false;
    }
  }

  /**
   * Drop every cached subject on a 410 `cursor_expired` and mark
   * `resyncing = true` so views show nothing stale as actionable meanwhile.
   */
  private clearForResync() {
    this.runs.clear();
    this.lists.clear();
    this.workersMap.clear();
    this.providersMap.clear();
    this.poolsMap.clear();
    this.effectsMap.clear();
    this.lineagesMap.clear();
    this.runSeqs.clear();
    this.workerSeqs.clear();
    this.providerSeqs.clear();
    this.poolSeqs.clear();
    this.effectSeqs.clear();
    this.lineageSeqs.clear();
    this.removedProviders.clear();
    this.removedEffects.clear();
    this.removedLineages.clear();
    this.maxProviderSeq = 0;
    this.maxPoolSeq = 0;
    this.maxEffectSeq = 0;
    this.maxLineageSeq = 0;
    this.cursor = null;
    this.cursorSeq = 0;
    this.resyncing = true;
    this.changed();
  }

  /**
   * Take a full snapshot page by page. Restarts from page 1
   * if a page token expires with 410 mid-snapshot.
   */
  async snapshot(kinds = FEED_KINDS, limit = 200): Promise<void> {
    for (let attempt = 0; attempt < 3; attempt++) {
      const items: FeedChange[] = [];
      let cursor: string | null = null;
      let pageToken: string | null = null;
      let expired = false;
      while (true) {
        const qs = new URLSearchParams({ kinds, limit: String(limit) });
        if (pageToken) qs.set("page", pageToken);
        const g = await this.f(`/api/v1/snapshot?${qs.toString()}`);
        if (g.status === 404) {
          this.feedUnsupported = true;
          this.resyncing = false;
          this.retryFailures = 0;
          this.clearRetry();
          return;
        }
        if (g.status === 410) {
          expired = true;
          break;
        }
        if (g.status !== 200) {
          const err = errorOf(g);
          throw new FeedError(err.message, { retryAfterMs: err.retry_after_ms, status: g.status });
        }
        const body = g.body as SnapshotPage;
        if (!cursor) cursor = body.cursor;
        if (Array.isArray(body.items)) items.push(...body.items);
        if (!body.page) break;
        pageToken = body.page;
      }
      if (expired) continue;
      this.runs.clear();
      this.workersMap.clear();
      this.providersMap.clear();
      this.poolsMap.clear();
      this.effectsMap.clear();
      this.lineagesMap.clear();
      this.runSeqs.clear();
      this.workerSeqs.clear();
      this.providerSeqs.clear();
      this.poolSeqs.clear();
      this.effectSeqs.clear();
      this.lineageSeqs.clear();
      this.removedProviders.clear();
      this.removedEffects.clear();
      this.removedLineages.clear();
      this.maxProviderSeq = 0;
      this.maxPoolSeq = 0;
      this.maxEffectSeq = 0;
      this.maxLineageSeq = 0;
      for (const item of items) this.applyChange(item);
      this.cursor = cursor;
      this.cursorSeq = parseCursorSeq(cursor);
      this.feedActive = true;
      this.resyncing = false;
      this.retryFailures = 0;
      this.clearRetry();
      this.changed();
      return;
    }
    throw new FeedError("The snapshot cursor expired repeatedly.");
  }

  /**
   * Poll `/api/v1/changes` from the held cursor.
   * Follows `more: true` immediately; on 410 drops all cached state and takes
   * a fresh snapshot; on transport or 5xx/429 failure leaves the cursor
   * unchanged and schedules a retry with exponential backoff (honoring `retry_after_ms`).
   */
  pullChanges(o: { waitMs?: number; kinds?: string; limit?: number } = {}): Promise<void> {
    const kinds = o.kinds ?? FEED_KINDS;
    const limit = o.limit ?? 500;
    return this.once("feed:sync", async () => {
      this.clearRetry();
      try {
        if (this.feedUnsupported) return;
        if (!this.cursor) {
          await this.snapshot(kinds);
          return;
        }
        let waitMs = o.waitMs ?? 0;
        while (true) {
          const qs = new URLSearchParams({ cursor: this.cursor, kinds, limit: String(limit) });
          if (waitMs > 0) qs.set("wait_ms", String(waitMs));
          const g = await this.f(`/api/v1/changes?${qs.toString()}`);
          if (g.status === 410) {
            this.clearForResync();
            await this.snapshot(kinds);
            return;
          }
          if (g.status !== 200) {
            const err = errorOf(g);
            throw new FeedError(err.message, { retryAfterMs: err.retry_after_ms, status: g.status });
          }
          const page = g.body as ChangesPage;
          let dirty = false;
          for (const ch of page.changes ?? []) {
            if (this.applyChange(ch)) dirty = true;
          }
          if (page.next) {
            this.cursor = page.next;
            this.cursorSeq = parseCursorSeq(page.next);
          }
          this.retryFailures = 0;
          if (dirty) this.changed();
          if (!page.more) return;
          waitMs = 0;
        }
      } catch (e) {
        this.scheduleRetry(e);
        throw e;
      }
    });
  }

  /** Ensure the feed is initialized (snapshot if needed, else pull changes). */
  sync(): Promise<void> {
    return this.pullChanges();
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

  /** A docket's runs, every status, newest first (its first page of 200). Never clobbers feed-owned runs. */
  readList(docket: string): Promise<void> {
    return this.once(`list:${docket}`, async () => {
      const g = await this.f(`/api/v1/runs?docket=${encodeURIComponent(docket)}&status=all&limit=200`);
      if (g.status !== 200) throw new Error(errorOf(g).message);
      const page = g.body as { runs: RunState[]; next?: string | null };
      for (const r of page.runs) {
        if (this.feedActive && this.runSeqs.has(r.run)) continue;
        const had = this.runs.get(r.run);
        if (!had || had.run.revision < r.revision) this.runs.set(r.run, { run: r, etag: null });
      }
      this.lists.set(docket, { ids: page.runs.map((r) => r.run), more: !!page.next });
      this.changed();
    });
  }

  /** One run, with `If-None-Match` when its own bytes are held: a 304 keeps them. Never overwrites newer feed state. */
  readRun(id: string): Promise<void> {
    return this.once(`run:${id}`, async () => {
      const had = this.runs.get(id);
      const seqBefore = this.runSeqs.get(id) ?? -1;
      const g = await this.f(runPath(id), { etag: had?.etag ?? null });
      if (g.status === 304) return;
      if (g.status !== 200) throw new Error(errorOf(g).message);
      const run = g.body as RunState;
      const seqAfter = this.runSeqs.get(id) ?? -1;
      // A newer change-feed row arrived while this GET was in flight (even at the same revision).
      if (seqAfter > seqBefore) return;
      const now = this.runs.get(id);
      if (now && now.run.revision > run.revision) return;
      // Feed-authoritative state with `permitted` at the same revision stands.
      if (this.feedActive && seqAfter >= 0 && now && now.run.revision === run.revision && now.run.permitted) return;
      this.runs.set(run.run, { run, etag: g.etag });
      const l = this.lists.get(run.docket);
      if (l && !l.ids.includes(run.run)) l.ids.push(run.run);
      this.changed();
    });
  }

  /** Read all providers (`GET /api/v1/providers`), without clobbering feed-owned providers. */
  readProviders(): Promise<ProviderView[]> {
    let out: ProviderView[] = [];
    return this.once("providers:list", async () => {
      const g = await this.f("/api/v1/providers");
      if (g.status === 404) return;
      if (g.status !== 200) throw new Error(errorOf(g).message);
      const body = g.body as { providers?: ProviderView[] };
      let dirty = false;
      for (const p of body.providers ?? []) {
        out.push(p);
        if (this.removedProviders.has(p.provider)) continue;
        if (this.feedActive && this.providerSeqs.has(p.provider)) continue;
        const had = this.providersMap.get(p.provider);
        if (!had || had.revision < p.revision) {
          this.providersMap.set(p.provider, p);
          dirty = true;
        }
      }
      if (dirty) this.changed();
    }).then(() => out);
  }

  /** Read one provider (`GET /api/v1/providers/{id}`). */
  async readProvider(id: string): Promise<ProviderView> {
    const seqBefore = this.providerSeqs.get(id) ?? -1;
    const g = await this.f(`/api/v1/providers/${encodeURIComponent(id)}`);
    if (g.status !== 200) throw new Error(errorOf(g).message);
    const view = g.body as ProviderView;
    const seqAfter = this.providerSeqs.get(id) ?? -1;
    if (seqAfter === seqBefore && !this.removedProviders.has(id)) {
      const had = this.providersMap.get(id);
      if (!had || had.revision < view.revision || (!this.feedActive && had.revision === view.revision)) {
        this.providersMap.set(id, view);
        this.changed();
      }
    }
    return view;
  }

  /** Read all pages of effects (`GET /api/v1/effects`) following `next` cursors, without clobbering feed-owned effects. */
  readEffects(opts: { docket?: string; state?: EffectState; limit?: number } = {}): Promise<EffectsListResponse> {
    const baseQs = new URLSearchParams();
    if (opts.docket) baseQs.set("docket", opts.docket);
    if (opts.state) baseQs.set("state", opts.state);
    baseQs.set("limit", String(opts.limit ?? 200));
    const key = `effects:${baseQs.toString()}`;
    let out: EffectsListResponse = { effects: [], next: null };
    return this.once(key, async () => {
      const collected: EffectView[] = [];
      let cursor: string | null = null;
      const seenCursors = new Set<string>();
      let dirty = false;
      for (let page = 0; page < 20; page++) {
        const qs = new URLSearchParams(baseQs);
        if (cursor) qs.set("after", cursor);
        const g = await this.f(`/api/v1/effects?${qs.toString()}`);
        if (g.status === 404) return;
        if (g.status !== 200) throw new Error(errorOf(g).message);
        const body = g.body as EffectsListResponse;
        for (const e of body.effects ?? []) {
          collected.push(e);
          if (this.removedEffects.has(e.effect)) continue;
          if (this.feedActive && this.effectSeqs.has(e.effect)) continue;
          const had = this.effectsMap.get(e.effect);
          if (!had || had.revision < e.revision) {
            this.effectsMap.set(e.effect, e);
            dirty = true;
          }
        }
        const next = body.next ?? null;
        if (!next || seenCursors.has(next)) {
          cursor = null;
          break;
        }
        seenCursors.add(next);
        cursor = next;
      }
      out = { effects: collected, next: cursor };
      if (dirty) this.changed();
    }).then(() => out);
  }

  /** Read one effect with its last 10 lookups (`GET /api/v1/effects/{id}`). */
  async readEffect(id: string): Promise<EffectDetailResponse> {
    const seqBefore = this.effectSeqs.get(id) ?? -1;
    const g = await this.f(`/api/v1/effects/${encodeURIComponent(id)}`);
    if (g.status !== 200) throw new Error(errorOf(g).message);
    const detail = g.body as EffectDetailResponse;
    const seqAfter = this.effectSeqs.get(id) ?? -1;
    if (seqAfter === seqBefore && !this.removedEffects.has(id)) {
      const had = this.effectsMap.get(id);
      if (!had || had.revision < detail.revision || (!this.feedActive && had.revision === detail.revision)) {
        const { lookups: _lookups, ...view } = detail;
        this.effectsMap.set(id, view);
        this.changed();
      }
    }
    return detail;
  }

  /** Read one lineage (`GET /api/v1/lineages/{lineage}`). */
  async readLineage(name: string): Promise<LineageView | null> {
    const seqBefore = this.lineageSeqs.get(name) ?? -1;
    const g = await this.f(`/api/v1/lineages/${encodeURIComponent(name)}`);
    if (g.status === 404) return null;
    if (g.status !== 200) throw new Error(errorOf(g).message);
    const view = g.body as LineageView;
    const seqAfter = this.lineageSeqs.get(name) ?? -1;
    if (seqAfter === seqBefore && !this.removedLineages.has(name)) {
      const had = this.lineagesMap.get(name);
      if (!had || had.revision < view.revision || (!this.feedActive && had.revision === view.revision)) {
        this.lineagesMap.set(name, view);
        this.changed();
      }
    }
    return view;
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
  follow(c: { all: boolean; refresh: boolean; runs: Map<string, { docket: string; revision: number }>; changesSeq?: number | null }): Promise<void>[] {
    if (this.seen.has(c)) return [];
    this.seen.add(c);
    // Stream reconnected: a restarted hub may not send `changes` hints yet, so re-enable the M1 fallback until a hint arrives.
    if (c.all) this.hasChangesHint = false;
    if (c.changesSeq != null) {
      this.hasChangesHint = true;
      if (c.changesSeq > this.wantedSeq) this.wantedSeq = c.changesSeq;
      if (!this.feedActive || !this.cursor) return [this.sync().catch(() => {})];
      if (c.changesSeq > this.cursorSeq || c.all || c.refresh) return [this.pullChanges().catch(() => {})];
      return [];
    }
    if (this.feedActive || this.resyncing) {
      if (c.all || c.refresh) return [this.pullChanges().catch(() => {})];
      // Before the server wires `changes` hints, M1's `run` event wakes a changes pull.
      // Once `changes` hints are arriving, M1's `run` event is ignored.
      if (c.runs.size > 0 && !this.hasChangesHint) return [this.pullChanges().catch(() => {})];
      return [];
    }
    if (c.all || c.refresh) return this.rereadAll();
    return this.onEvents([...c.runs].map(([run, r]) => ({ run, docket: r.docket, revision: r.revision })));
  }
}

// ---- workers (`wh workers`) ----

/** A worker's slots: `2 of 4 slots free`, or `no slot limit` (the embedded worker). */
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
  if (q === "waking") return "progress";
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

/** Human-readable byte size for result files (`34 B`, `2.4 KB`, `1.2 MB`). */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1).replace(/\.0$/, "")} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1).replace(/\.0$/, "")} MB`;
}

/** URL to view or download a run's admitted result file (`GET /api/v1/runs/{run}/results/{digest}`). */
export function runResultFilePath(runId: string, digest: string, download = false): string {
  const base = `${runPath(runId)}/results/${encodeURIComponent(digest)}`;
  return download ? `${base}?download=1` : base;
}

/** Basename of a result file path for `download` attribute. */
export function resultFileName(path: string): string {
  const trimmed = path.trim().replace(/\/+$/, "");
  const slash = trimmed.lastIndexOf("/");
  return slash >= 0 ? trimmed.slice(slash + 1) || "result" : trimmed || "result";
}

/** Display label for a run's role: label if set, else kind (`claude reviewer`, `checker`, `builder`). */
export function runRoleLabel(r: Pick<RunState, "role">): string {
  if (r.role.label?.trim()) return r.role.label.trim();
  return r.role.kind.replace(/_/g, " ");
}

/** A group of runs on a docket, optionally grouped by round (Review or Build address rounds). */
export type RunGroup = {
  key: string;
  label: string | null;
  round: number | null;
  runs: RunState[];
};

/**
 * Group a docket's runs by `role.round` when any run belongs to a round
 * (newest round first, reviewers before checker), placing ungrouped runs last.
 * When no run has a round, returns one unlabelled group in `orderRuns` order.
 */
export function groupRunsForDocket(runs: RunState[]): RunGroup[] {
  const ordered = orderRuns(runs);
  if (!ordered.some((r) => typeof r.role.round === "number")) {
    return ordered.length ? [{ key: "all", label: null, round: null, runs: ordered }] : [];
  }
  const byRound = new Map<number, RunState[]>();
  const other: RunState[] = [];
  for (const r of ordered) {
    if (typeof r.role.round === "number") {
      const list = byRound.get(r.role.round) ?? [];
      list.push(r);
      byRound.set(r.role.round, list);
    } else {
      other.push(r);
    }
  }
  const roleOrder = (kind: string) => (kind === "builder" ? 0 : kind === "reviewer" ? 1 : kind === "checker" ? 2 : 3);
  const groups: RunGroup[] = [...byRound.entries()]
    .sort((a, b) => b[0] - a[0])
    .map(([round, list]) => ({
      key: `r${round}`,
      label: `Round ${round}`,
      round,
      runs: [...list].sort((a, b) => roleOrder(a.role.kind) - roleOrder(b.role.kind) || a.alias.localeCompare(b.alias)),
    }));
  if (other.length > 0) {
    groups.push({ key: "other", label: "Other runs", round: null, runs: other });
  }
  return groups;
}
