// Placement targets, previews, explanations and run submission.
// Pure, so `npm test` runs it.
import { duration } from "./evidence.ts";
import { workerIdFromHost, type HostInfo } from "./hosts.ts";
import { errorOf, newCommandId, runPath, type Fetcher, type Got, type RunState, type RunStatus, type Tone, type WorkerView } from "./runs.ts";

export type Priority = "interactive" | "normal" | "background";

export const PRIORITIES: { value: Priority; label: string }[] = [
  { value: "interactive", label: "Interactive" },
  { value: "normal", label: "Normal" },
  { value: "background", label: "Background" },
];

export type Stage =
  | "held"
  | "eligibility"
  | "capacity"
  | "permits"
  | "queue"
  | "provider"
  | "preparation"
  | "startup"
  | "placed"
  | "ended";

export type QueueView = {
  priority: Priority;
  effective: Priority;
  waited_ms: number;
  ahead_in_flow: number;
  flows: number;
};

export type Rank = {
  affinity: number;
  origin: boolean;
  free_permille: number;
  tie: string;
};

export type CandidateView = {
  kind: "worker" | "pool" | string;
  label: string;
  worker?: string | null;
  eligible: boolean;
  reasons?: string[];
  slots?: [number, number] | null;
  rank?: Rank | null;
  score: number;
  chosen: boolean;
};

export type PermitView = {
  account: string;
  charged: number;
  max: number;
};

/** The scheduler's Explanation, returned by `/runs/{run}/placement` and `/placement/preview`. */
export type Explanation = {
  run?: string | null;
  revision?: number | null;
  status?: RunStatus | null;
  stage: Stage;
  code?: string | null;
  text: string;
  queue?: QueueView | null;
  candidates?: CandidateView[];
  permits?: PermitView[];
  at: string;
};

export type TargetKind = "auto" | "worker" | "pool";

/** One row in the placement picker. */
export type PlacementTarget = {
  kind: TargetKind;
  worker?: string | null;
  pool?: string | null;
  label: string;
  reachable: boolean;
  /** `(used, total)` slots; null/undefined means unlimited or a pool. */
  slots?: [number, number] | null;
  members?: string[];
  note: string;
  /** Pool kind when `kind === "pool"`: `"host"` or `"provider"` (Yard sandbox pool). */
  pool_kind?: "host" | "provider" | string | null;
  /** Owning provider label when `pool_kind === "provider"`. */
  provider_label?: string | null;
  /** Sandbox runtime isolation (e.g. `"gvisor"`, `"runc"`). */
  isolation?: string | null;
  /** Sandbox egress profile (e.g. `"review"`, `"build"`, `"custom"`). */
  egress_profile?: string | null;
  /** Active sandbox count for a provider pool. */
  active_sandboxes?: number | null;
  /** Max sandbox cap for a provider pool (null/0 means elastic). */
  max_sandboxes?: number | null;
  /** Whether a provider pool is opted into Auto placement. */
  auto_eligible?: boolean | null;
  /** On `kind === "auto"`, opted-in provider pools when non-empty. */
  auto_pools?: string[] | null;
};

export type TargetGroupId = "auto" | "workers" | "host_pools" | "sandbox_pools";

export type PlacementTargetGroup = {
  id: TargetGroupId;
  title: string;
  targets: PlacementTarget[];
};

export type TargetBadge = {
  key: string;
  label: string;
  tone: "idle" | "done" | "working" | "warn" | "progress";
  title?: string;
};

export type PlacementDefault =
  | { kind: "auto" }
  | { kind: "worker"; worker: string }
  | { kind: "pool"; pool: string };

export type PlacementTargets = {
  targets: PlacementTarget[];
  default: PlacementDefault;
};

/** One repo returned by `GET /api/v1/placement/repos`. */
export type RepoInfo = {
  repo: string;
  configured: boolean;
  mirror: boolean;
  workers: string[];
  default_branch?: string | null;
};

/** One branch returned by `GET /api/v1/placement/refs?repo=owner/name`. */
export type BranchRef = {
  name: string;
  head: string;
};

/** Response of `GET /api/v1/placement/refs?repo=owner/name`. */
export type RepoRefs = {
  repo: string;
  default_branch?: string | null;
  head?: string | null;
  branches: BranchRef[];
};

// ---- picker state and validation ----

export type WorkspaceChoice = "folder" | "git";

export type TargetChoice =
  | { mode: "auto" }
  | { mode: "this_device" }
  | { mode: "pin"; worker: string; label?: string }
  | { mode: "pool"; pool: string };

export type WhereValue = {
  workspace: WorkspaceChoice;
  /** Host for a folder workspace: `local`, `worker:<workerId>`, or `rex:<name>`. */
  host: string;
  cwd: string;
  repo: string;
  /** Optional branch or ref name resolved server-side (empty = repo default branch). */
  gitRef?: string;
  /** Optional explicit 40- or 64-char commit SHA override (takes precedence over `gitRef`). */
  head: string;
  target: TargetChoice;
  requires: string;
  priority: Priority;
};

export const emptyWhere = (cwd = "", host = "local"): WhereValue => ({
  workspace: "folder",
  host: host || "local",
  cwd,
  repo: "",
  gitRef: "",
  head: "",
  target: { mode: "this_device" },
  requires: "",
  priority: "interactive",
});

/**
 * Parse a docket agent's stored `cwd` and `host` into an absolute/home folder
 * path and a host id (`local`, `worker:<id-or-label>`, or `rex:<name>`).
 * Handles prefixed paths such as `rex:mini:/p`, `worker:mbp:/p`, and `mini:/p`.
 */
export function parseAgentWhere(cwd?: string | null, host?: string | null): { host: string; cwd: string } {
  const raw = (cwd ?? "").trim();
  let h = (host ?? "").trim() || "local";
  let path = raw;
  const full = /^(rex|worker):([^:/~]+):([/~].*)$/.exec(raw);
  if (full) {
    h = `${full[1]}:${full[2]}`;
    path = full[3];
  } else {
    const short = /^([^:/~]+):([/~].*)$/.exec(raw);
    if (short) {
      path = short[2];
      if (h === "local") h = `rex:${short[1]}`;
    }
  }
  return { host: h, cwd: path };
}

/**
 * Merge a late `/api/v1/placement/targets` default into the live picker value
 * without discarding edits (`cwd`, `repo`, `head`, `host`, `requires`, `priority`).
 */
export function applyTargetsDefault(prev: WhereValue, res: PlacementTargets, fallbackTarget?: PlacementTarget): WhereValue {
  const list = res.targets.length > 0 ? res.targets : fallbackTarget ? [fallbackTarget] : [];
  if (prev.workspace === "folder") {
    if (prev.host !== "local") return prev;
    return { ...prev, target: choiceFromDefault(res.default, list, "folder") };
  }
  return { ...prev, target: choiceFromDefault(res.default, list, "git") };
}

/**
 * One `request_id` per serialized run spec: retrying after a timeout or error
 * replays the same ID instead of creating a second run. Editing any
 * field produces a fresh ID.
 */
export class RequestIds {
  private key: string | null = null;
  private id = "";
  private make: () => string;
  constructor(make: () => string = newCommandId) {
    this.make = make;
  }
  for(spec: Record<string, unknown>): string {
    const key = JSON.stringify(spec);
    if (key !== this.key) {
      this.key = key;
      this.id = this.make();
    }
    return this.id;
  }
}

/** Split comma- or space-separated `requires` entries, deduplicated in order. */
export function parseRequires(s: string): string[] {
  const out: string[] = [];
  for (const raw of s.split(/[\s,]+/)) {
    const t = raw.trim();
    if (t && !out.includes(t)) out.push(t);
  }
  return out;
}

/** Valid `owner/name` repo slug for Git workspaces. */
export function isValidRepo(s: string): boolean {
  const t = s.trim();
  const i = t.indexOf("/");
  if (i <= 0 || i !== t.lastIndexOf("/") || i === t.length - 1) return false;
  const part = (p: string) => /^[A-Za-z0-9._-]{1,100}$/.test(p);
  return part(t.slice(0, i)) && part(t.slice(i + 1));
}

/** Valid Git object ID: 40 or 64 lowercase hex digits. */
export function isValidGitOid(s: string): boolean {
  const t = s.trim().toLowerCase();
  return /^[0-9a-f]{40}$/.test(t) || /^[0-9a-f]{64}$/.test(t);
}

/** Valid Git branch/ref name for server-side resolution (mirrors `valid_git_ref_name`). */
export function isValidGitRef(s: string): boolean {
  const t = s.trim();
  if (!t || t.length > 256 || t.startsWith("-") || t.includes("..")) return false;
  return !/[\s\x00-\x1f\x7f]/.test(t);
}

/** Enrolled Owner-trust host workers eligible for remote Folder browsing & pinned runs. */
export function ownerFolderHosts(workers: readonly WorkerView[] | null | undefined): HostInfo[] {
  if (!workers || workers.length === 0) return [];
  return workers
    .filter(
      (w) =>
        w.kind === "host" &&
        w.state !== "revoked" &&
        w.grant?.trust === "owner" &&
        w.capabilities?.workspace?.folder !== false,
    )
    .sort((a, b) => a.label.localeCompare(b.label, undefined, { sensitivity: "base" }))
    .map((w) => {
      const unreachable = w.observation.quality === "unreachable";
      const ready = w.state === "active" && !unreachable;
      const note = w.state !== "active" ? w.state : unreachable ? "unreachable" : null;
      return {
        id: `worker:${w.worker}`,
        kind: "worker" as const,
        name: w.label,
        title: w.label,
        state: w.state,
        ready,
        note,
      };
    });
}

/** Merge `GET /api/v1/placement/repos` with any fallback repo slugs from worker capabilities. */
export function mergeKnownRepos(serverRepos: readonly RepoInfo[], fallbackSlugs: readonly string[] = []): RepoInfo[] {
  const bySlug = new Map<string, RepoInfo>();
  for (const r of serverRepos) {
    if (!isValidRepo(r.repo)) continue;
    bySlug.set(r.repo, r);
  }
  for (const slug of fallbackSlugs) {
    const s = slug.trim();
    if (!isValidRepo(s) || bySlug.has(s)) continue;
    bySlug.set(s, { repo: s, configured: false, mirror: false, workers: [], default_branch: null });
  }
  return [...bySlug.values()].sort((a, b) => a.repo.localeCompare(b.repo));
}

/**
 * The rows the picker offers for the selected workspace kind:
 * a folder offers only This Mac; a Git workspace offers Auto, This Mac, each
 * worker and each pool.
 */
export function targetsForWorkspace(targets: PlacementTarget[], workspace: WorkspaceChoice): PlacementTarget[] {
  if (workspace === "folder") {
    const local = targets.find((t) => t.kind === "worker" && t.label === "This Mac");
    return [local ?? { kind: "worker", label: "This Mac", reachable: true, slots: null, note: "this Mac" }];
  }
  return targets;
}

/** Stable row key for a PlacementTarget. */
export function targetKey(t: PlacementTarget): string {
  if (t.kind === "auto") return "auto";
  if (t.kind === "pool") return `pool:${t.pool ?? t.label}`;
  if (t.label === "This Mac" && !t.worker) return "this_device";
  return `worker:${t.worker ?? t.label}`;
}

/** Convert a PlacementTarget row into a TargetChoice. */
export function choiceFromTarget(t: PlacementTarget): TargetChoice {
  if (t.kind === "auto") return { mode: "auto" };
  if (t.kind === "pool") return { mode: "pool", pool: t.pool ?? t.label };
  if (t.label === "This Mac" && !t.worker) return { mode: "this_device" };
  return t.worker ? { mode: "pin", worker: t.worker, label: t.label } : { mode: "this_device" };
}

/** Convert the server's PlacementDefault into a TargetChoice, honoring the folder rules. */
export function choiceFromDefault(def: PlacementDefault, targets: PlacementTarget[], workspace: WorkspaceChoice): TargetChoice {
  if (workspace === "folder") {
    const local = targets.find((t) => t.kind === "worker" && t.label === "This Mac");
    return local?.worker ? { mode: "pin", worker: local.worker, label: "This Mac" } : { mode: "this_device" };
  }
  if (def.kind === "auto") return { mode: "auto" };
  if (def.kind === "pool") return { mode: "pool", pool: def.pool };
  const match = targets.find((t) => t.kind === "worker" && t.worker === def.worker);
  return { mode: "pin", worker: def.worker, label: match?.label };
}

/** Whether a PlacementTarget row matches the current TargetChoice. */
export function targetSelected(t: PlacementTarget, choice: TargetChoice): boolean {
  if (choice.mode === "auto") return t.kind === "auto";
  if (choice.mode === "pool") return t.kind === "pool" && (t.pool ?? t.label) === choice.pool;
  if (choice.mode === "this_device") return t.kind === "worker" && t.label === "This Mac";
  return t.kind === "worker" && t.worker === choice.worker;
}

/** Compact `used/total` slots text for a picker target or candidate row. */
export function slotsRatio(slots: [number, number] | null | undefined): string | null {
  if (!slots) return null;
  return `${slots[0]}/${slots[1]}`;
}

/** Whether a placement target is a Yard / provider sandbox pool. */
export function isSandboxPoolTarget(t: Pick<PlacementTarget, "kind" | "pool_kind">): boolean {
  return t.kind === "pool" && t.pool_kind === "provider";
}

/** Human-friendly display label for a sandbox isolation runtime (`gvisor` -> `gVisor`). */
export function formatIsolation(isolation?: string | null): string | null {
  const raw = isolation?.trim();
  if (!raw) return null;
  if (raw.toLowerCase() === "gvisor") return "gVisor";
  return raw;
}

/** Capacity label for a sandbox pool (`2/8` when capped, else `elastic`). */
export function sandboxCapacityLabel(t: Pick<PlacementTarget, "active_sandboxes" | "max_sandboxes">): string {
  const max = t.max_sandboxes;
  if (typeof max === "number" && max > 0) {
    const active = typeof t.active_sandboxes === "number" && t.active_sandboxes >= 0 ? t.active_sandboxes : 0;
    return `${active}/${max}`;
  }
  return "elastic";
}

/** Crisp metadata badges for a placement target row (Auto hint or Sandbox pool badges). */
export function targetBadges(t: PlacementTarget): TargetBadge[] {
  if (t.kind === "auto") {
    const autoPools = (t.auto_pools ?? []).filter(Boolean);
    if (autoPools.length > 0) {
      return [
        {
          key: "auto_pools",
          label: "Includes sandbox pools",
          tone: "done",
          title: `Opted-in sandbox pools: ${autoPools.join(", ")}`,
        },
      ];
    }
    return [];
  }
  if (!isSandboxPoolTarget(t)) {
    return t.kind === "pool" ? [{ key: "pool", label: "pool", tone: "idle" }] : [];
  }
  const badges: TargetBadge[] = [];
  const iso = formatIsolation(t.isolation);
  if (iso) {
    badges.push({ key: "isolation", label: iso, tone: iso === "gVisor" ? "working" : "idle", title: `Isolation: ${iso}` });
  }
  const profile = t.egress_profile?.trim();
  if (profile) {
    badges.push({ key: "egress", label: profile, tone: "idle", title: `Egress profile: ${profile}` });
  }
  if (t.auto_eligible) {
    badges.push({ key: "auto", label: "auto", tone: "done", title: "Opted into Auto placement" });
  }
  const cap = sandboxCapacityLabel(t);
  const atCap = typeof t.max_sandboxes === "number" && t.max_sandboxes > 0 && (t.active_sandboxes ?? 0) >= t.max_sandboxes;
  badges.push({
    key: "capacity",
    label: cap,
    tone: atCap ? "warn" : "idle",
    title: cap === "elastic" ? "Elastic sandbox capacity" : `${t.active_sandboxes ?? 0} of ${t.max_sandboxes} sandboxes active`,
  });
  return badges;
}

/**
 * Group placement targets into non-empty sections for Start sheets:
 * Auto, Macs, Host pools, Sandbox pools (Yard).
 */
export function groupPlacementTargets(targets: readonly PlacementTarget[]): PlacementTargetGroup[] {
  const auto: PlacementTarget[] = [];
  const workers: PlacementTarget[] = [];
  const hostPools: PlacementTarget[] = [];
  const sandboxPools: PlacementTarget[] = [];
  for (const t of targets) {
    if (t.kind === "auto") auto.push(t);
    else if (t.kind === "worker") workers.push(t);
    else if (isSandboxPoolTarget(t)) sandboxPools.push(t);
    else hostPools.push(t);
  }
  const groups: PlacementTargetGroup[] = [
    { id: "auto", title: "Auto", targets: auto },
    { id: "workers", title: "Macs", targets: workers },
    { id: "host_pools", title: "Host pools", targets: hostPools },
    { id: "sandbox_pools", title: "Sandbox pools (Yard)", targets: sandboxPools },
  ];
  return groups.filter((g) => g.targets.length > 0);
}

/**
 * Single-copy slot and status note for a picker target row: avoids duplicating
 * `0/8` beside `8 of 8 free` when `note` already gives the free/total count.
 */
export function targetNote(t: PlacementTarget): string {
  if (isSandboxPoolTarget(t)) {
    const parts: string[] = [];
    if (t.provider_label && !t.label.startsWith(`${t.provider_label}:`)) {
      parts.push(t.provider_label);
    }
    if (typeof t.active_sandboxes === "number" && t.active_sandboxes > 0 && !(typeof t.max_sandboxes === "number" && t.max_sandboxes > 0)) {
      parts.push(`${t.active_sandboxes} active`);
    }
    const base = t.note?.trim();
    if (base) parts.push(base);
    return parts.join(" · ");
  }
  if (t.kind === "pool") {
    return t.members && t.members.length > 0 ? `${t.note} (${t.members.join(", ")})` : t.note;
  }
  const ratio = slotsRatio(t.slots);
  if (!ratio) return t.note;
  if (/\b\d+\s+of\s+\d+\s+free\b/i.test(t.note)) return t.note;
  return t.note ? `${ratio} · ${t.note}` : ratio;
}

/** Common worker capability / platform requirements suggested in placement editors. */
export const SUGGESTED_REQUIRES = ["os:macos", "os:linux", "xcode", "gvisor"] as const;

/** Validate an `auto_pools` entry (`<provider>:<pool>`, single colon, no whitespace). */
export function isValidAutoPool(raw: string): boolean {
  const s = raw.trim();
  const i = s.indexOf(":");
  if (i <= 0 || i !== s.lastIndexOf(":") || i === s.length - 1) return false;
  return !/[\s\x00-\x1f\x7f]/.test(s);
}

export type PlacementSettingGroup = "inherit" | "auto" | "sandbox_pools" | "host_pools" | "workers" | "custom";

export type PlacementSettingOption = {
  value: string;
  label: string;
  group: PlacementSettingGroup;
};

/** Provider (Yard sandbox) pool descriptors extracted from `/api/v1/placement/targets`. */
export type ProviderPoolOption = {
  name: string;
  label: string;
  subtitle: string;
  reachable: boolean;
  autoEligible: boolean;
};

/** Extract available Yard/provider pools (`<provider>:<pool>`) from placement targets. */
export function providerPoolOptions(targets: readonly PlacementTarget[]): ProviderPoolOption[] {
  const out: ProviderPoolOption[] = [];
  const seen = new Set<string>();
  for (const t of targets) {
    if (!isSandboxPoolTarget(t)) continue;
    const rawName = (t.pool ?? t.label).trim();
    const prov = t.provider_label?.trim() ?? "";
    const name = isValidAutoPool(rawName)
      ? rawName
      : prov && rawName && isValidAutoPool(`${prov}:${rawName}`)
        ? `${prov}:${rawName}`
        : "";
    if (!name || seen.has(name)) continue;
    seen.add(name);
    const parts = [
      formatIsolation(t.isolation),
      t.egress_profile?.trim() || null,
      sandboxCapacityLabel(t),
      !t.reachable ? "offline" : null,
    ].filter((x): x is string => Boolean(x));
    out.push({
      name,
      label: t.label || name,
      subtitle: parts.join(" · "),
      reachable: t.reachable,
      autoEligible: Boolean(t.auto_eligible),
    });
  }
  return out;
}

/**
 * Build grouped `<select>` options for Review & Build per-repo placement settings
 * (`auto`, `pool:<name>` with Sandbox/gVisor/profile subtitle, `pin:<label>`,
 * optional `"Inherit repo default"` for role overrides, and preserved offline custom values).
 */
export function placementSettingOptions(
  targets: readonly PlacementTarget[],
  opts: {
    allowInherit?: boolean;
    currentValue?: string | null;
    workers?: readonly Pick<WorkerView, "worker" | "label">[];
  } = {},
): PlacementSettingOption[] {
  const out: PlacementSettingOption[] = [];
  const seen = new Set<string>();
  const push = (opt: PlacementSettingOption) => {
    if (seen.has(opt.value)) return;
    seen.add(opt.value);
    out.push(opt);
  };

  if (opts.allowInherit) {
    push({ value: "", label: "Inherit repo default", group: "inherit" });
  }

  const autoTarget = targets.find((t) => t.kind === "auto");
  const autoPools = (autoTarget?.auto_pools ?? []).filter(Boolean);
  push({
    value: "auto",
    label: autoPools.length > 0 ? "Auto (includes sandbox pools)" : "Auto",
    group: "auto",
  });

  // Sandbox pools (Yard)
  for (const t of targets) {
    if (!isSandboxPoolTarget(t)) continue;
    const poolName = (t.pool ?? t.label).trim();
    if (!poolName || /\s/.test(poolName)) continue;
    const bits = [
      "Sandbox",
      formatIsolation(t.isolation),
      t.egress_profile?.trim() || null,
      sandboxCapacityLabel(t),
      !t.reachable ? "offline" : null,
    ].filter((x): x is string => Boolean(x));
    push({
      value: `pool:${poolName}`,
      label: `${poolName} — ${bits.join(" · ")}`,
      group: "sandbox_pools",
    });
  }

  // Host pools
  for (const t of targets) {
    if (t.kind !== "pool" || isSandboxPoolTarget(t)) continue;
    const poolName = (t.pool ?? t.label).trim();
    if (!poolName || /\s/.test(poolName)) continue;
    const members = t.members && t.members.length > 0 ? ` (${t.members.join(", ")})` : "";
    push({
      value: `pool:${poolName}`,
      label: `${poolName} — Host pool${members}${t.reachable ? "" : " · offline"}`,
      group: "host_pools",
    });
  }

  // Macs / Workers (`pin:<label>`)
  for (const t of targets) {
    if (t.kind !== "worker") continue;
    let pinToken: string | null = null;
    if (t.label && !/\s/.test(t.label)) {
      pinToken = t.label;
    } else if (t.worker) {
      const realWorker = opts.workers?.find((w) => w.worker === t.worker);
      if (realWorker?.label && !/\s/.test(realWorker.label)) {
        pinToken = realWorker.label;
      } else if (!/\s/.test(t.worker)) {
        pinToken = t.worker;
      }
    }
    if (!pinToken) continue;
    const display =
      t.label === pinToken
        ? `${t.label}${t.reachable ? "" : " (offline)"}`
        : `${t.label} (${pinToken})${t.reachable ? "" : " (offline)"}`;
    push({
      value: `pin:${pinToken}`,
      label: display,
      group: "workers",
    });
  }

  // Preserve any custom/offline saved value so nothing is silently dropped.
  const cur = opts.currentValue?.trim();
  if (cur && !seen.has(cur)) {
    push({
      value: cur,
      label: `${cur} (saved)`,
      group: "custom",
    });
  }

  return out;
}

/** Human summary of the chosen target for the phone sheet trigger button. */
export function targetSummary(choice: TargetChoice, targets: PlacementTarget[]): { label: string; note: string } {
  const row = targets.find((t) => targetSelected(t, choice));
  if (row) {
    return { label: row.label, note: targetNote(row) };
  }
  if (choice.mode === "auto") return { label: "Auto", note: "the best worker for each run" };
  if (choice.mode === "this_device") return { label: "This Mac", note: "" };
  if (choice.mode === "pool") return { label: choice.pool, note: "pool" };
  return { label: choice.label || choice.worker.slice(0, 8), note: "" };
}

/** Why the picker cannot submit or preview yet, or null when ready. */
export function whereProblem(w: WhereValue): string | null {
  if (w.workspace === "folder") {
    if (!w.cwd.trim()) {
      if (w.host === "local") return "Pick a folder on this Mac.";
      if (workerIdFromHost(w.host)) return "Pick a folder on that worker.";
      return "Pick a folder on that host.";
    }
    return null;
  }
  if (!w.repo.trim()) return "Enter a repository as owner/name.";
  if (!isValidRepo(w.repo)) return "A repository is owner/name (for example, acme/api).";
  if (w.head.trim() && !isValidGitOid(w.head)) {
    return "Head must be a 40- or 64-character lowercase hex commit SHA.";
  }
  if (!w.head.trim() && w.gitRef?.trim() && !isValidGitRef(w.gitRef)) {
    return "Branch or ref name contains invalid characters.";
  }
  return null;
}

/** Build the RawPlacement object for a RawRunSpec. Folder pins to this device, an enrolled worker, or a Rex basic host. */
export function buildRawPlacement(w: WhereValue): Record<string, unknown> {
  const reqs = parseRequires(w.requires);
  const extra = reqs.length > 0 ? { requires: reqs } : {};
  if (w.workspace === "folder") {
    const worker = workerIdFromHost(w.host);
    if (worker) {
      return { mode: "pin", worker, ...extra };
    }
    if (w.host && w.host !== "local" && w.host.startsWith("rex:")) {
      return { mode: "basic", host: w.host };
    }
    return { mode: "this_device", ...extra };
  }
  switch (w.target.mode) {
    case "auto":
      return { mode: "auto", ...extra };
    case "this_device":
      return { mode: "this_device", ...extra };
    case "pin":
      return { mode: "pin", worker: w.target.worker, ...extra };
    case "pool":
      return { mode: "pool", pool: w.target.pool, ...extra };
  }
}

/** Build a RawRunSpec for `/api/v1/placement/preview` or `/api/v1/runs`. Returns null when incomplete or when the folder host is unsupported. */
export function buildRawRunSpec(opts: {
  docket?: string | null;
  app: string;
  prompt?: string;
  title?: string;
  where: WhereValue;
}): Record<string, unknown> | null {
  if (whereProblem(opts.where)) return null;
  if (
    opts.where.workspace === "folder" &&
    opts.where.host &&
    opts.where.host !== "local" &&
    !workerIdFromHost(opts.where.host) &&
    !opts.where.host.startsWith("rex:")
  ) {
    return null;
  }
  let workspace: Record<string, unknown>;
  if (opts.where.workspace === "git") {
    const head = opts.where.head.trim().toLowerCase();
    const gitRef = opts.where.gitRef?.trim() ?? "";
    workspace = {
      kind: "git",
      repo: opts.where.repo.trim(),
      ...(head ? { head } : gitRef ? { ref: gitRef } : {}),
      mode: "isolated",
    };
  } else {
    workspace = { kind: "folder", path: opts.where.cwd.trim() };
  }
  const spec: Record<string, unknown> = {
    v: 1,
    target: opts.docket ? { kind: "docket", docket: opts.docket } : { kind: "new_docket" },
    role: { kind: "agent" },
    agent: { app: opts.app },
    workspace,
    placement: buildRawPlacement(opts.where),
    priority: opts.where.priority,
  };
  if (opts.prompt?.trim()) spec.prompt = { text: opts.prompt.trim() };
  if (!opts.docket && opts.title?.trim()) spec.title = opts.title.trim();
  return spec;
}

// ---- API helpers ----

export async function fetchTargets(f: Fetcher, docket?: string | null): Promise<PlacementTargets | null> {
  const path = docket ? `/api/v1/placement/targets?docket=${encodeURIComponent(docket)}` : "/api/v1/placement/targets";
  try {
    const g = await f(path);
    if (g.status === 200 && g.body && typeof g.body === "object") return g.body as PlacementTargets;
    return null;
  } catch {
    return null;
  }
}

/** `GET /api/v1/placement/repos`: known configured, mirrored, and worker-reported repos. */
export async function fetchPlacementRepos(f: Fetcher): Promise<RepoInfo[]> {
  try {
    const g = await f("/api/v1/placement/repos");
    if (g.status === 200 && g.body && typeof g.body === "object") {
      const repos = (g.body as { repos?: RepoInfo[] }).repos;
      if (Array.isArray(repos)) return repos;
    }
    return [];
  } catch {
    return [];
  }
}

export type RepoRefsResult =
  | { ok: true; refs: RepoRefs }
  | { ok: false; code: string; message: string };

/** `GET /api/v1/placement/refs?repo=owner/name`: branches and default branch head on Studio. */
export async function fetchPlacementRefs(f: Fetcher, repo: string): Promise<RepoRefsResult> {
  if (!isValidRepo(repo)) {
    return { ok: false, code: "malformed", message: "Repository must be owner/name." };
  }
  try {
    const g = await f(`/api/v1/placement/refs?repo=${encodeURIComponent(repo.trim())}`);
    if (g.status === 200 && g.body && typeof g.body === "object") {
      return { ok: true, refs: g.body as RepoRefs };
    }
    const err = errorOf(g);
    return { ok: false, code: err.code, message: err.message };
  } catch (e) {
    return { ok: false, code: "unavailable", message: (e as Error).message || "The hub didn't answer." };
  }
}

export type PreviewResult =
  | { ok: true; explanation: Explanation }
  | { ok: false; code: string; message: string };

/** `POST /api/v1/placement/preview`: explains where a run would go; nothing is accepted. */
export async function fetchPreview(f: Fetcher, spec: Record<string, unknown>): Promise<PreviewResult> {
  let g: Got;
  try {
    g = await f("/api/v1/placement/preview", { method: "POST", body: { spec } });
  } catch (e) {
    return { ok: false, code: "unavailable", message: (e as Error).message || "The hub didn't answer." };
  }
  if (g.status === 200 && g.body && typeof g.body === "object") {
    return { ok: true, explanation: g.body as Explanation };
  }
  const err = errorOf(g);
  return { ok: false, code: err.code, message: err.message };
}

/** `GET /api/v1/runs/{run}/placement`: live placement explanation for an existing run. */
export async function fetchRunPlacement(f: Fetcher, runId: string): Promise<{ ok: true; explanation: Explanation } | { ok: false; message: string }> {
  let g: Got;
  try {
    g = await f(`${runPath(runId)}/placement`);
  } catch (e) {
    return { ok: false, message: (e as Error).message || "The hub didn't answer." };
  }
  if (g.status === 200 && g.body && typeof g.body === "object") {
    return { ok: true, explanation: g.body as Explanation };
  }
  return { ok: false, message: errorOf(g).message };
}

export type SubmitResult =
  | { ok: true; run: RunState }
  | { ok: false; code: string; message: string; retryAfterMs?: number };

/** `POST /api/v1/runs`: submit a new run with an idempotent request ID. */
export async function submitRun(f: Fetcher, spec: Record<string, unknown>, requestId: string = newCommandId()): Promise<SubmitResult> {
  let g: Got;
  try {
    g = await f("/api/v1/runs", { method: "POST", body: { v: 1, request_id: requestId, spec } });
  } catch (e) {
    return { ok: false, code: "unavailable", message: (e as Error).message || "The hub didn't answer." };
  }
  if (g.status >= 200 && g.status < 300 && g.body && typeof g.body === "object") {
    const run = (g.body as { run?: RunState }).run;
    if (run) return { ok: true, run };
  }
  const err = errorOf(g);
  return { ok: false, code: err.code, message: err.message, retryAfterMs: err.retry_after_ms };
}

// ---- words for explanations, stages, candidates and queue codes ----

const REASON_WORDS: Record<string, string> = {
  pinned_worker_offline: "pinned worker isn't reporting",
  pinned_worker_draining: "pinned worker is draining",
  no_capacity: "no free slot",
  interactive_reserve: "last slot kept for interactive work",
  preparing_full: "preparation slots full",
  permit_exhausted: "account at its limit",
  fair_share: "other runs took the free slots first",
  project_cap: "project active limit reached",
  not_in_pool: "not in pool",
  missing_tool: "missing required tool or label",
  missing_agent: "missing required agent",
  os_mismatch: "platform mismatch",
  missing_feature: "missing feature",
  no_source: "repo not checked out",
  unsupported_mode: "workspace mode unsupported",
  worker_unreachable: "isn't reporting",
  worker_draining: "draining",
  worker_quarantined: "quarantined",
  runtime_unavailable: "Rex isn't available",
  identity_conflict: "Rex belongs to an enrolled worker",
  withdrawn: "taken back from quiet worker",
  grant_project: "repo not allowed by grant",
  grant_role: "role not allowed by grant",
  disk_low: "low on disk",
  no_eligible_worker: "no worker can take it now",
  declined_here: "declined recently",
  workspace_locked: "workspace held by earlier attempt",
  docket_not_writable: "docket isn't writable here",
};

/** Plain-English words for a scheduler reason/queue code. */
export function reasonWord(code: string): string {
  return REASON_WORDS[code] ?? code.replace(/_/g, " ");
}

/** Stage label for display in RunDetail. */
export function stageWord(stage: Stage): string {
  switch (stage) {
    case "queue":
      return "queued";
    case "preparation":
      return "preparing";
    case "startup":
      return "starting";
    default:
      return stage;
  }
}

/** Color token tone for a placement stage. */
export function stageTone(stage: Stage): Tone {
  switch (stage) {
    case "placed":
      return "working";
    case "ended":
      return "idle";
    case "held":
    case "eligibility":
    case "capacity":
    case "permits":
      return "warn";
    default:
      return "progress";
  }
}

/** Tone for a preview line: green when it would start now, else its stage's tone. */
export function previewTone(x: Explanation): Tone {
  if (x.text.startsWith("Would start")) return "working";
  return stageTone(x.stage);
}

/** Queue position line from Explanation.queue. */
export function queueWords(q: QueueView): string {
  const pri = q.effective !== q.priority ? `${q.priority} (aged to ${q.effective})` : q.priority;
  const waited = q.waited_ms > 0 ? `waited ${duration(q.waited_ms)}` : null;
  const ahead = q.ahead_in_flow === 0 ? "next in flow" : `${q.ahead_in_flow} ahead in flow`;
  const flows = q.flows === 1 ? "1 flow" : `${q.flows} flows`;
  return [pri, waited, ahead, flows].filter(Boolean).join(" · ");
}

/**
 * One-line queue text for RunsPanel: uses the hub's stored text
 * without doubling "Waiting ·", or falls back to the code's words when
 * text is absent.
 */
export function queueLine(r: Pick<RunState, "status" | "queue">): string | null {
  const text = r.queue?.text?.trim();
  if (text) return /^waiting\b/i.test(text) ? text : `Waiting · ${text}`;
  if (r.queue?.code) return `Waiting · ${reasonWord(r.queue.code)}`;
  if (r.status === "queued") return "Waiting";
  return null;
}
