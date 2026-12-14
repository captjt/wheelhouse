// Workers joining, pausing, rotating, granting and leaving
// (docs/fleet-v2.md §9.2, §10.3, §19.2–§19.4, §23.2): what `wh workers
// invite [--rotate]`, `grant`, `drain`, `undrain` and `revoke` do, as the
// web asks for them; and the runs other control planes placed on this Mac
// (`elsewhere`, M2-B), as `wh run ls` lists them. Pure: no React, no fetch.
import { duration } from "./evidence.ts";
import { errorOf, type AttemptBrief, type AttemptState, type Fetcher, type Got, type LinkView, type RuntimeView, type WorkerView } from "./runs.ts";

// ---- shared validation rules (§18.3, §19.1, §19.3) ----

/** The roles a worker may run (§3.2's `RoleKind`). None chosen: the hub's default, agent. */
export const ROLES = ["agent", "reviewer", "checker", "builder", "helper"] as const;
export type Role = (typeof ROLES)[number];

/** How long an invite's code works: the CLI's 15 minutes by default, up to a day (§10.3). */
export const TTLS: { s: number; words: string }[] = [
  { s: 15 * 60, words: "15 minutes" },
  { s: 60 * 60, words: "1 hour" },
  { s: 24 * 60 * 60, words: "24 hours" },
];

/** A host pool's name, and an owner label's (§19.1, §19.3): `^[a-z0-9][a-z0-9-]{0,31}$`. */
export const poolNameOk = (name: string) => /^[a-z0-9][a-z0-9-]{0,31}$/.test(name.trim());

/** A repo pattern a grant or pool allows (§18.3 row 5): `*`, `owner/*`, or `owner/name`. */
export function patternOk(p: string): boolean {
  const s = p.trim();
  if (s === "*") return true;
  const i = s.indexOf("/");
  if (i <= 0 || i !== s.lastIndexOf("/") || i === s.length - 1) return false;
  const owner = s.slice(0, i);
  const name = s.slice(i + 1);
  const part = (x: string) => /^[A-Za-z0-9._-]{1,100}$/.test(x);
  return part(owner) && (name === "*" || part(name));
}

/** A worker's name as the hub takes it: 1 to 40 letters, digits, dashes, dots or underscores. */
export const labelOk = (l: string) => /^[A-Za-z0-9._-]{1,40}$/.test(l.trim());

/** Split space- or comma-separated tokens, deduplicated in order. */
export function tokensOf(s: string): string[] {
  const out: string[] = [];
  for (const raw of s.split(/[\s,]+/)) {
    const t = raw.trim();
    if (t && !out.includes(t)) out.push(t);
  }
  return out;
}

/** The projects asked for, one per word or comma: `captjt/*, acme/api`. */
export const projectsOf = (s: string) => tokensOf(s);

// ---- the invite (§10.3 step 1, §19.4 pools/labels/rotate) ----

export type InviteAsk = {
  label: string;
  projects: string;
  roles: Role[];
  ttl_s: number;
  pools?: string[];
  labels?: string;
  max_slots?: string;
};

export const emptyInvite = (): InviteAsk => ({ label: "", projects: "", roles: ["agent"], ttl_s: TTLS[0].s });

/** Why the invite can't be asked for yet, or null. */
export function inviteProblem(a: InviteAsk): string | null {
  if (!a.label.trim()) return "Name the worker: the other Mac's name, like mbp.";
  if (!labelOk(a.label)) return "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores.";
  if (a.roles.length === 0) return "Pick at least one role it may run.";
  const badProj = projectsOf(a.projects).find((p) => !patternOk(p));
  if (badProj) return `"${badProj}" isn't a project pattern: use *, owner/* or owner/name.`;
  const badLabel = tokensOf(a.labels ?? "").find((l) => !poolNameOk(l));
  if (badLabel) return `"${badLabel}" isn't a label: 1 to 32 lowercase letters, digits and dashes.`;
  if (a.max_slots !== undefined && a.max_slots.trim() !== "") {
    const n = Number(a.max_slots.trim());
    if (!Number.isInteger(n) || n < 0) return "Slots must be 0 (unlimited) or a positive whole number.";
  }
  return null;
}

/** §9.2 & §19.4's body, as `wh workers invite NAME --projects … --roles … --pool … --label … --ttl …` sends it. */
export function inviteBody(a: InviteAsk): {
  label: string;
  kind: "host";
  grant: { projects?: string[]; roles?: Role[]; pools?: string[]; labels?: string[]; max_slots?: number };
  ttl_s: number;
} {
  const grant: { projects?: string[]; roles?: Role[]; pools?: string[]; labels?: string[]; max_slots?: number } = {};
  const projects = projectsOf(a.projects);
  if (projects.length) grant.projects = projects;
  if (a.roles.length) grant.roles = [...a.roles];
  const pools = (a.pools ?? []).filter(Boolean);
  if (pools.length) grant.pools = [...new Set(pools)];
  const labels = tokensOf(a.labels ?? "");
  if (labels.length) grant.labels = labels;
  if (a.max_slots !== undefined && a.max_slots.trim() !== "") {
    grant.max_slots = Number(a.max_slots.trim());
  }
  return { label: a.label.trim(), kind: "host", grant, ttl_s: a.ttl_s };
}

/** `201` from `POST /api/v1/workers/invites`: `code` is shown once and never kept. */
export type Invited = {
  invite: string;
  code: string;
  expires_at: string;
  control: { id: string; fingerprint: string; endpoint: string };
  /** Present on a rotation invite (§19.4). */
  rotates?: string | null;
};

/** What to run on the other Mac. The code never goes in it: `wh worker enroll` asks for it (V14b). */
export const enrollCommand = (endpoint: string) => `wh worker enroll --server ${endpoint || "https://<this Mac>.<tailnet>.ts.net:7500"}`;

/** What to run on the other Mac for a rotation (§19.4). The code never goes in argv (V14b). */
export const rotateCommand = () => "wh worker rotate";

/**
 * The invite flow, one step at a time. The code lives only in the `shown`
 * step: Done drops it, and nothing else holds it (no storage, no cache, no
 * log), so it's never shown again. Opening the flow again starts a new
 * invite.
 */
export type InviteStep =
  | { at: "closed" }
  | { at: "form"; ask: InviteAsk; error: string | null }
  | { at: "sending"; ask: InviteAsk }
  | { at: "shown"; label: string; invited: Invited; copied: "no" | "yes" | "failed" };

export type InviteEvent =
  | { e: "open" }
  | { e: "edit"; ask: InviteAsk }
  | { e: "send" }
  | { e: "sent"; invited: Invited }
  | { e: "refused"; message: string }
  | { e: "copied"; ok: boolean }
  | { e: "done" };

export function inviteStep(s: InviteStep, ev: InviteEvent): InviteStep {
  switch (ev.e) {
    case "open":
      // A code on screen stays until Done: opening again never hides it unread.
      return s.at === "closed" ? { at: "form", ask: emptyInvite(), error: null } : s;
    case "edit":
      return s.at === "form" ? { ...s, ask: ev.ask, error: null } : s;
    case "send": {
      if (s.at !== "form") return s;
      const why = inviteProblem(s.ask);
      return why ? { ...s, error: why } : { at: "sending", ask: s.ask };
    }
    case "sent":
      return s.at === "sending" ? { at: "shown", label: s.ask.label.trim(), invited: ev.invited, copied: "no" } : s;
    case "refused":
      return s.at === "sending" ? { at: "form", ask: s.ask, error: ev.message } : s;
    case "copied":
      return s.at === "shown" ? { ...s, copied: ev.ok ? "yes" : "failed" } : s;
    case "done":
      // The form's own Cancel, or Done under the code: either way it's gone.
      return { at: "closed" };
  }
}

/** The lines shown with the code, as `wh workers invite` prints them. */
export function inviteWords(label: string, i: Invited): { until: string; enroll: string; asks: string; once: string; fingerprint: string } {
  return {
    until: i.expires_at ? i.expires_at.replace("T", " ").replace(/\.\d+Z$/, "Z") : "",
    enroll: i.rotates ? rotateCommand() : enrollCommand(i.control?.endpoint ?? ""),
    asks: `It asks for the code: paste it there. The code never goes on the command line.`,
    once: `It won't be shown again: Wheelhouse keeps only its hash. Copy it now, then run this on ${label}.`,
    fingerprint: i.control?.fingerprint ?? "",
  };
}

/** Make the invite. A refusal (a name in use, a bad name) is the hub's own words. */
export async function sendInvite(f: Fetcher, a: InviteAsk): Promise<{ ok: true; invited: Invited } | { ok: false; message: string }> {
  let g: Got;
  try {
    g = await f("/api/v1/workers/invites", { method: "POST", body: inviteBody(a) });
  } catch (e) {
    return { ok: false, message: `${(e as Error).message || "The hub didn't answer"}. No code came back: make the invite again.` };
  }
  const b = g.body as Partial<Invited> | null;
  if (g.status === 201 && b && typeof b.code === "string") return { ok: true, invited: b as Invited };
  return { ok: false, message: errorOf(g).message };
}

/** Whether a worker can rotate its key by invite (§19.4, `enroll.rs`: any non-embedded, non-revoked worker, including quarantined). */
export function canRotateWorker(w: Pick<WorkerView, "kind" | "state">): boolean {
  return w.kind !== "embedded" && w.state !== "revoked";
}

/** `POST /api/v1/workers/invites` body for rotating a live worker's key (§19.4). Omits `grant` so the worker keeps its grant. */
export function rotateInviteBody(label: string, ttl_s: number): { label: string; kind: "host"; rotate: true; ttl_s: number } {
  return { label: label.trim(), kind: "host", rotate: true, ttl_s };
}

/** Make a rotation invite for a live worker (§19.4). */
export async function sendRotateInvite(
  f: Fetcher,
  label: string,
  ttl_s: number,
): Promise<{ ok: true; invited: Invited } | { ok: false; message: string }> {
  let g: Got;
  try {
    g = await f("/api/v1/workers/invites", { method: "POST", body: rotateInviteBody(label, ttl_s) });
  } catch (e) {
    return { ok: false, message: `${(e as Error).message || "The hub didn't answer"}. No code came back: try again.` };
  }
  const b = g.body as Partial<Invited> | null;
  if (g.status === 201 && b && typeof b.code === "string") return { ok: true, invited: b as Invited };
  return { ok: false, message: errorOf(g).message };
}

// ---- grant editing (§19.2) ----

export type GrantAsk = {
  pools: string[];
  labels: string;
  projects: string;
  roles: Role[];
  max_slots: string;
  reason: string;
};

/** Whether a worker can take a grant change (§19.2: any non-revoked worker, embedded included). */
export function canEditGrant(w: Pick<WorkerView, "state">): boolean {
  return w.state !== "revoked";
}

/** Initialize a grant form from the worker's current grant. */
export function grantAskFrom(w: Pick<WorkerView, "grant" | "pools">): GrantAsk {
  const g = w.grant;
  const max = g?.max_slots;
  const slotsStr = max === undefined || max === 0 || max >= 4294967295 ? "0" : String(max);
  const roles = (g?.roles ?? ["agent"]).filter((r): r is Role => (ROLES as readonly string[]).includes(r));
  return {
    pools: [...(g?.pools ?? w.pools ?? [])],
    labels: (g?.labels ?? []).join(", "),
    projects: (g?.projects ?? []).join(", "),
    roles: roles.length ? roles : ["agent"],
    max_slots: slotsStr,
    reason: "",
  };
}

/** Why the grant change cannot be sent yet, or null. */
export function grantProblem(a: GrantAsk): string | null {
  if (a.roles.length === 0) return "Pick at least one role this worker may run.";
  const badProj = projectsOf(a.projects).find((p) => !patternOk(p));
  if (badProj) return `"${badProj}" isn't a project pattern: use *, owner/* or owner/name.`;
  const badLabel = tokensOf(a.labels).find((l) => !poolNameOk(l));
  if (badLabel) return `"${badLabel}" isn't a label: 1 to 32 lowercase letters, digits and dashes.`;
  const n = Number(a.max_slots.trim() || "0");
  if (!Number.isInteger(n) || n < 0) return "Slots must be 0 (no limit) or a positive whole number.";
  return null;
}

/** `POST /api/v1/workers/{worker}/commands` body for `action: "grant"` (§19.2). */
export function grantCommandBody(w: Pick<WorkerView, "enrollment">, a: GrantAsk, commandId: string) {
  return {
    command_id: commandId,
    action: "grant" as const,
    expected_enrollment: w.enrollment ?? 1,
    grant: {
      pools: [...new Set(a.pools.filter(Boolean))],
      labels: tokensOf(a.labels),
      projects: projectsOf(a.projects),
      roles: [...a.roles],
      max_slots: Number(a.max_slots.trim() || "0"),
    },
    reason: a.reason.trim() || null,
  };
}

/** Send a grant change on a worker (§19.2); re-reads on stale_revision. */
export async function sendGrantCommand(f: Fetcher, w: WorkerView, a: GrantAsk, commandId: string): Promise<WorkerSent> {
  let g: Got;
  try {
    g = await f(`${workerPath(w.worker)}/commands`, { method: "POST", body: grantCommandBody(w, a, commandId) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${w.label} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "worker" in g.body) return { kind: "done", worker: g.body as WorkerView };
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  try {
    const again = await f(workerPath(w.worker));
    return { kind: "stale", message: err.message, worker: again.status === 200 ? (again.body as WorkerView) : null };
  } catch {
    return { kind: "stale", message: err.message, worker: null };
  }
}

// ---- drain, undrain and revoke (§9.2) ----

export type WorkerAction = "drain" | "undrain" | "revoke";

/** What an owner may do to a worker now: none to this hub's own, or a revoked one. A quarantined one (a clone) is revoked (§10.3). */
export function workerActions(w: Pick<WorkerView, "kind" | "state">): WorkerAction[] {
  if (w.kind === "embedded" || w.state === "revoked") return [];
  if (w.state === "quarantined") return ["revoke"];
  return w.state === "draining" ? ["undrain", "revoke"] : ["drain", "revoke"];
}

export type WorkerActionView = { action: WorkerAction; label: string; ask: string; detail: string; needsReason: boolean };

const runsWords = (n: number) => (n === 0 ? "No run is live on it." : n === 1 ? "Its 1 live run goes uncertain until it's settled." : `Its ${n} live runs go uncertain until they're settled.`);

/** A command's question and what it does, in `wh workers`'s words. Revoke always asks why. */
export function workerActionView(w: Pick<WorkerView, "label" | "attempts">, action: WorkerAction): WorkerActionView {
  const live = w.attempts?.length ?? 0;
  switch (action) {
    case "drain":
      return { action, label: "Drain", ask: `Drain ${w.label}?`, detail: `It gets no new runs. ${live ? `Its ${live} live run${live === 1 ? "" : "s"} go${live === 1 ? "es" : ""} on.` : "Nothing runs on it now."}`, needsReason: false };
    case "undrain":
      return { action, label: "Undrain", ask: `Let ${w.label} take runs again?`, detail: "New runs can be placed on it again.", needsReason: false };
    case "revoke":
      return { action, label: "Revoke", ask: `Revoke ${w.label}?`, detail: `Its key stops working at once, and it can't come back without a new invite. ${runsWords(live)}`, needsReason: true };
  }
}

/** Whether a command may be sent: a revoke needs its reason (as `wh workers revoke --reason`). */
export const workerCommandReady = (action: WorkerAction, reason: string) => action !== "revoke" || reason.trim().length > 0;

/** §9.2's body, against the enrollment the owner saw. */
export function workerCommandBody(w: Pick<WorkerView, "enrollment">, action: WorkerAction, reason: string, commandId: string) {
  return { command_id: commandId, action, expected_enrollment: w.enrollment ?? 1, reason: reason.trim() || null };
}

/** What happened, as `wh workers` says it. */
export function workerDoneWords(label: string, action: WorkerAction): string {
  const done = action === "drain" ? "is draining: it gets no new runs" : action === "undrain" ? "takes runs again" : "is revoked: its key stops working, and its live runs go uncertain until they're settled";
  return `${label} ${done}.`;
}

export type WorkerSent =
  | { kind: "done"; worker: WorkerView }
  /** It enrolled again since it was read (409 `stale_revision`): it as it is now, to ask again. */
  | { kind: "stale"; message: string; worker: WorkerView | null }
  | { kind: "refused"; code: string; message: string }
  /** Nothing came back after it was sent: it may have gone through. */
  | { kind: "unknown"; message: string };

export const workerPath = (id: string) => `/api/v1/workers/${encodeURIComponent(id)}`;

/** Send a drain, undrain or revoke, checked against the enrollment read; on a stale one, the worker is read again. */
export async function sendWorkerCommand(f: Fetcher, w: WorkerView, action: WorkerAction, reason: string, commandId: string): Promise<WorkerSent> {
  let g: Got;
  try {
    g = await f(`${workerPath(w.worker)}/commands`, { method: "POST", body: workerCommandBody(w, action, reason, commandId) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${w.label} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "worker" in g.body) return { kind: "done", worker: g.body as WorkerView };
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  try {
    const again = await f(workerPath(w.worker));
    return { kind: "stale", message: err.message, worker: again.status === 200 ? (again.body as WorkerView) : null };
  } catch {
    return { kind: "stale", message: err.message, worker: null };
  }
}

// ---- full WorkerView formatting helpers (§23.2) ----

/** Format one RuntimeView row: `api · complete coverage`, with `missing` or `why` and `quarantined` when flagged. */
export function runtimeSummary(r: RuntimeView): string {
  let cov: string | null = null;
  if (r.coverage) {
    if (r.coverage.coverage === "complete") {
      cov = "complete coverage";
    } else if (r.coverage.coverage === "partial") {
      const missing = r.coverage.missing?.length ? ` (missing: ${r.coverage.missing.join(", ")})` : "";
      cov = `partial coverage${missing}`;
    } else if (r.coverage.coverage === "failed") {
      const why = r.coverage.why ? `: ${r.coverage.why}` : "";
      cov = `failed coverage${why}`;
    }
  }
  const id = r.instance ? r.instance.slice(0, 8) : null;
  return [r.backend, cov, id, r.quarantined ? "quarantined" : null].filter(Boolean).join(" · ");
}

/** Format a remote worker's LinkView diagnostics (§23.2). */
export function linkSummary(l: LinkView): string {
  const parts = [`conn ${l.connection}`];
  const age = duration(l.session_age_ms);
  if (age) parts.push(`up ${age}`);
  parts.push(`proto 1.${l.minor}`);
  parts.push(`inv rev ${l.inventory_rev}`);
  if (l.commands_pending > 0) parts.push(`${l.commands_pending} cmd${l.commands_pending === 1 ? "" : "s"} pending`);
  if (l.events_held > 0) parts.push(`${l.events_held} held`);
  if (l.streams_stopped > 0) parts.push(`${l.streams_stopped} stopped`);
  return parts.join(" · ");
}

/** Format disk free MB in human units: `29.3 GB free`, `512 MB free`. */
export function diskWords(mb?: number | null): string | null {
  if (mb == null || !Number.isFinite(mb)) return null;
  if (mb >= 1024) return `${(mb / 1024).toFixed(1)} GB free`;
  return `${Math.round(mb)} MB free`;
}

/** Unified attempt items for WorkerDetail: prefers `live` (with block info) and preserves `held` from `attempts`. */
export type WorkerAttemptItem = {
  alias: string;
  phase: AttemptBrief["phase"];
  observation: AttemptBrief["observation"];
  block?: string | null;
  held: boolean;
};

export function workerAttemptItems(w: Pick<WorkerView, "live" | "attempts">): WorkerAttemptItem[] {
  const heldByAlias = new Map<string, boolean>();
  const briefs: AttemptBrief[] = [];
  for (const a of w.attempts ?? []) {
    if ("alias" in a && typeof a.alias === "string") {
      briefs.push(a);
      heldByAlias.set(a.alias, !!a.held);
    }
  }
  if (w.live && w.live.length > 0) {
    const items: WorkerAttemptItem[] = w.live.map((a: AttemptState) => ({
      alias: a.alias,
      phase: a.phase,
      observation: a.observation,
      block: a.binding?.block ?? null,
      held: heldByAlias.get(a.alias) ?? false,
    }));
    // Include any held ended attempts present in `attempts` but not in `live`.
    const seen = new Set(items.map((x) => x.alias));
    for (const b of briefs) {
      if (!seen.has(b.alias)) {
        items.push({ alias: b.alias, phase: b.phase, observation: b.observation, held: !!b.held });
      }
    }
    return items;
  }
  return briefs.map((b) => ({ alias: b.alias, phase: b.phase, observation: b.observation, held: !!b.held }));
}

// ---- the runs other control planes placed here (M2-B's `elsewhere`) ----

/** One of `GET /api/v1/runs`'s `elsewhere`: a run another control plane placed on this Mac, from its worker's journal. */
export type Elsewhere = {
  control: string;
  /** Its control plane's name: `studio`. */
  name: string;
  endpoint?: string | null;
  run: string;
  attempt: number;
  pane?: string | null;
  block?: string | null;
  /** `starting`, `running` or `stopping`. */
  state: string;
  since?: string | null;
};

/** As `wh run ls` lists one: `6f8a0c2e.1`, its state, `on studio`, its pane. */
export function elsewhereWords(e: Elsewhere): { id: string; state: string; on: string; pane: string | null } {
  return { id: `${e.run.slice(0, 8)}.${e.attempt}`, state: e.state, on: `on ${e.name || "another control plane"}`, pane: e.pane ? `pane ${e.pane}` : null };
}
