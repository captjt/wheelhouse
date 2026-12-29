// Workers joining, pausing, rotating, granting and leaving: what `wh workers
// invite [--rotate]`, `grant`, `drain`, `undrain` and `revoke` do, as the
// web asks for them; and the runs other control planes placed on this Mac
// (`elsewhere`), as `wh run ls` lists them. Pure: no React, no fetch.
import { duration } from "./evidence.ts";
import {
  errorOf,
  type AgentCap,
  type AttemptBrief,
  type AttemptState,
  type Capabilities,
  type Fetcher,
  type Got,
  type LinkView,
  type ProviderView,
  type RuntimeView,
  type Tone,
  type WorkerConfig,
  type WorkerConfigKey,
  type WorkerConfigReport,
  type WorkerConfigView,
  type WorkerView,
} from "./runs.ts";

// ---- shared validation rules ----

/** The roles a worker may run (`RoleKind`). None chosen: the hub's default, agent. */
export const ROLES = ["agent", "reviewer", "checker", "builder", "helper"] as const;
export type Role = (typeof ROLES)[number];

/** How long an invite's code works: the CLI's 15 minutes by default, up to a day. */
export const TTLS: { s: number; words: string }[] = [
  { s: 15 * 60, words: "15 minutes" },
  { s: 60 * 60, words: "1 hour" },
  { s: 24 * 60 * 60, words: "24 hours" },
];

/** A host pool's name, and an owner label's: `^[a-z0-9][a-z0-9-]{0,31}$`. */
export const poolNameOk = (name: string) => /^[a-z0-9][a-z0-9-]{0,31}$/.test(name.trim());

/** A repo pattern a grant or pool allows: `*`, `owner/*`, or `owner/name`. */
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

// ---- the invite (pools/labels/rotate) ----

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

/** The invite's body, as `wh workers invite NAME --projects … --roles … --pool … --label … --ttl …` sends it. */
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
  /** Present on a rotation invite. */
  rotates?: string | null;
};

/** What to run on the other Mac. The code never goes in it: `wh worker enroll` asks for it. */
export const enrollCommand = (endpoint: string) => `wh worker enroll --server ${endpoint || "https://<this Mac>.<tailnet>.ts.net:7500"}`;

/** What to run on the other Mac for a rotation. The code never goes in argv. */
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

/** Whether a worker can rotate its key by invite (`enroll.rs`: any non-embedded, non-revoked worker, including quarantined). */
export function canRotateWorker(w: Pick<WorkerView, "kind" | "state">): boolean {
  return w.kind !== "embedded" && w.state !== "revoked";
}

/** `POST /api/v1/workers/invites` body for rotating a live worker's key. Omits `grant` so the worker keeps its grant. */
export function rotateInviteBody(label: string, ttl_s: number): { label: string; kind: "host"; rotate: true; ttl_s: number } {
  return { label: label.trim(), kind: "host", rotate: true, ttl_s };
}

/** Make a rotation invite for a live worker. */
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

// ---- grant editing ----

export type GrantAsk = {
  pools: string[];
  labels: string;
  projects: string;
  roles: Role[];
  max_slots: string;
  reason: string;
};

/** Whether a worker can take a grant change (any non-revoked worker, embedded included). */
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

/** `POST /api/v1/workers/{worker}/commands` body for `action: "grant"`. */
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

/** Send a grant change on a worker; re-reads on stale_revision. */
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

// ---- drain, undrain and revoke ----

export type WorkerAction = "drain" | "undrain" | "revoke";

/** What an owner may do to a worker now: none to this hub's own, or a revoked one. A quarantined one (a clone) is revoked. */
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

/** The command's body, against the enrollment the owner saw. */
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

// ---- full WorkerView formatting helpers ----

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

/** Format a remote worker's LinkView diagnostics. */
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

// ---- the runs other control planes placed here (`elsewhere`) ----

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

// ---- sandbox providers (invite, grant, drain, undrain, revoke) ----

export const providerPath = (id: string) => `/api/v1/providers/${encodeURIComponent(id)}`;

/** Check a provider pool token (`<label>:<template>` or bare `<template>`). */
export function parseProviderPoolToken(label: string, raw: string): { pool: string } | { error: string } {
  const lbl = label.trim();
  const tok = raw.trim();
  if (!tok) return { error: "Pool name cannot be empty." };
  if (tok.includes(":")) {
    const idx = tok.indexOf(":");
    const prov = tok.slice(0, idx);
    const tpl = tok.slice(idx + 1);
    if (!lbl || prov !== lbl || !poolNameOk(tpl)) {
      return { error: `"${tok}" isn't a pool of provider ${lbl || "<name>"}: use ${lbl || "<name>"}:<template>.` };
    }
    return { pool: `${prov}:${tpl}` };
  }
  if (!poolNameOk(tok)) {
    return { error: `"${tok}" isn't a pool template: 1 to 32 lowercase letters, digits and dashes.` };
  }
  return { pool: lbl ? `${lbl}:${tok}` : tok };
}

/** Normalize space/comma-separated provider pool inputs into canonical `<label>:<template>` names. */
export function normalizeProviderPools(label: string, raw: string): string[] {
  const out: string[] = [];
  for (const tok of tokensOf(raw)) {
    const res = parseProviderPoolToken(label, tok);
    if ("pool" in res && !out.includes(res.pool)) out.push(res.pool);
  }
  return out;
}

export type ProviderInviteAsk = {
  label: string;
  pools: string;
  projects: string;
  roles: Role[];
  labels: string;
  max_slots: string;
  ttl_s: number;
};

export const emptyProviderInvite = (): ProviderInviteAsk => ({
  label: "",
  pools: "",
  projects: "",
  roles: ["agent"],
  labels: "",
  max_slots: "",
  ttl_s: TTLS[0].s,
});

/** Validate a provider invite (`POST /api/v1/workers/invites` with `kind: "provider"`). */
export function providerInviteProblem(a: ProviderInviteAsk): string | null {
  if (!a.label.trim()) return "Name the provider (for example, yard).";
  if (!labelOk(a.label)) return "A provider's name is 1 to 40 letters, digits, dashes, dots or underscores.";
  if (a.roles.length === 0) return "Pick at least one role this provider may run.";
  const badProj = projectsOf(a.projects).find((p) => !patternOk(p));
  if (badProj) return `"${badProj}" isn't a project pattern: use *, owner/* or owner/name.`;
  for (const tok of tokensOf(a.pools)) {
    const res = parseProviderPoolToken(a.label, tok);
    if ("error" in res) return res.error;
  }
  const badLabel = tokensOf(a.labels).find((l) => !poolNameOk(l));
  if (badLabel) return `"${badLabel}" isn't a label: 1 to 32 lowercase letters, digits and dashes.`;
  if (a.max_slots.trim() !== "") {
    const n = Number(a.max_slots.trim());
    if (!Number.isInteger(n) || n < 0) return "Slots must be 0 (unlimited) or a positive whole number.";
  }
  return null;
}

/** Request body for `POST /api/v1/workers/invites` with `kind: "provider"`. */
export function providerInviteBody(a: ProviderInviteAsk): {
  label: string;
  kind: "provider";
  grant: { projects?: string[]; roles?: Role[]; pools?: string[]; labels?: string[]; max_slots?: number };
  ttl_s: number;
} {
  const grant: { projects?: string[]; roles?: Role[]; pools?: string[]; labels?: string[]; max_slots?: number } = {};
  const projects = projectsOf(a.projects);
  if (projects.length) grant.projects = projects;
  if (a.roles.length) grant.roles = [...a.roles];
  const pools = normalizeProviderPools(a.label, a.pools);
  if (pools.length) grant.pools = pools;
  const labels = tokensOf(a.labels);
  if (labels.length) grant.labels = labels;
  if (a.max_slots.trim() !== "") grant.max_slots = Number(a.max_slots.trim());
  return { label: a.label.trim(), kind: "provider", grant, ttl_s: a.ttl_s };
}

/** Issue a one-time invite code for a sandbox provider (`kind: "provider"`). */
export async function sendProviderInvite(
  f: Fetcher,
  a: ProviderInviteAsk,
): Promise<{ ok: true; invited: Invited } | { ok: false; message: string }> {
  let g: Got;
  try {
    g = await f("/api/v1/workers/invites", { method: "POST", body: providerInviteBody(a) });
  } catch (e) {
    return { ok: false, message: `${(e as Error).message || "The hub didn't answer"}. No code came back: make the invite again.` };
  }
  const b = g.body as Partial<Invited> | null;
  if (g.status === 201 && b && typeof b.code === "string") return { ok: true, invited: b as Invited };
  return { ok: false, message: errorOf(g).message };
}

export type ProviderGrantAsk = {
  pools: string;
  labels: string;
  projects: string;
  roles: Role[];
  max_slots: string;
  reason: string;
};

export function canEditProviderGrant(p: Pick<ProviderView, "state">): boolean {
  return p.state !== "revoked";
}

export function providerGrantAskFrom(p: Pick<ProviderView, "grant">): ProviderGrantAsk {
  const g = p.grant;
  const max = g?.max_slots;
  const slotsStr = max === undefined || max === 0 || max >= 4294967295 ? "0" : String(max);
  const roles = (g?.roles ?? ["agent"]).filter((r): r is Role => (ROLES as readonly string[]).includes(r));
  return {
    pools: (g?.pools ?? []).join(", "),
    labels: (g?.labels ?? []).join(", "),
    projects: (g?.projects ?? []).join(", "),
    roles: roles.length ? roles : ["agent"],
    max_slots: slotsStr,
    reason: "",
  };
}

export function providerGrantProblem(label: string, a: ProviderGrantAsk): string | null {
  if (a.roles.length === 0) return "Pick at least one role this provider may run.";
  const badProj = projectsOf(a.projects).find((p) => !patternOk(p));
  if (badProj) return `"${badProj}" isn't a project pattern: use *, owner/* or owner/name.`;
  for (const tok of tokensOf(a.pools)) {
    const res = parseProviderPoolToken(label, tok);
    if ("error" in res) return res.error;
  }
  const badLabel = tokensOf(a.labels).find((l) => !poolNameOk(l));
  if (badLabel) return `"${badLabel}" isn't a label: 1 to 32 lowercase letters, digits and dashes.`;
  const n = Number(a.max_slots.trim() || "0");
  if (!Number.isInteger(n) || n < 0) return "Slots must be 0 (no limit) or a positive whole number.";
  return null;
}

/** `POST /api/v1/providers/{provider}/commands` body for `action: "grant"`. */
export function providerGrantCommandBody(
  p: Pick<ProviderView, "label" | "revision">,
  a: ProviderGrantAsk,
  commandId: string,
) {
  return {
    command_id: commandId,
    action: "grant" as const,
    expected_revision: p.revision,
    grant: {
      pools: normalizeProviderPools(p.label, a.pools),
      labels: tokensOf(a.labels),
      projects: projectsOf(a.projects),
      roles: [...a.roles],
      max_slots: Number(a.max_slots.trim() || "0"),
    },
    reason: a.reason.trim() || null,
  };
}

export function providerActions(p: Pick<ProviderView, "state">): WorkerAction[] {
  if (p.state === "revoked") return [];
  if (p.state === "quarantined") return ["revoke"];
  return p.state === "draining" ? ["undrain", "revoke"] : ["drain", "revoke"];
}

export function providerActionView(p: Pick<ProviderView, "label" | "attempts">, action: WorkerAction): WorkerActionView {
  const live = p.attempts?.length ?? 0;
  switch (action) {
    case "drain":
      return {
        action,
        label: "Drain",
        ask: `Drain provider ${p.label}?`,
        detail: `No new runs are offered to ${p.label}'s pools. ${live ? `Its ${live} live run${live === 1 ? "" : "s"} keep running.` : "Nothing runs on it now."}`,
        needsReason: false,
      };
    case "undrain":
      return {
        action,
        label: "Undrain",
        ask: `Let provider ${p.label} take runs again?`,
        detail: `New runs can be placed on ${p.label}'s offered pools again.`,
        needsReason: false,
      };
    case "revoke":
      return {
        action,
        label: "Revoke",
        ask: `Revoke provider ${p.label}?`,
        detail: `Its key stops working at once, all of its sandboxes are revoked and released, and it needs a new invite to rejoin. ${runsWords(live)}`,
        needsReason: true,
      };
  }
}

export function providerCommandBody(
  p: Pick<ProviderView, "revision">,
  action: WorkerAction,
  reason: string,
  commandId: string,
) {
  return {
    command_id: commandId,
    action,
    expected_revision: p.revision,
    reason: reason.trim() || null,
  };
}

export function providerDoneWords(label: string, action: WorkerAction): string {
  if (action === "drain") return `Provider ${label} is draining: no new runs will be offered to it.`;
  if (action === "undrain") return `Provider ${label} takes runs again.`;
  return `Provider ${label} is revoked: its key and sandboxes have been revoked.`;
}

export type ProviderSent =
  | { kind: "done"; provider: ProviderView }
  | { kind: "stale"; message: string; provider: ProviderView | null }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

/** Send `drain`, `undrain`, or `revoke` to `POST /api/v1/providers/{provider}/commands`. */
export async function sendProviderCommand(
  f: Fetcher,
  p: ProviderView,
  action: WorkerAction,
  reason: string,
  commandId: string,
): Promise<ProviderSent> {
  let g: Got;
  try {
    g = await f(`${providerPath(p.provider)}/commands`, {
      method: "POST",
      body: providerCommandBody(p, action, reason, commandId),
    });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${p.label} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "provider" in g.body) {
    return { kind: "done", provider: g.body as ProviderView };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  try {
    const again = await f(providerPath(p.provider));
    return { kind: "stale", message: err.message, provider: again.status === 200 ? (again.body as ProviderView) : null };
  } catch {
    return { kind: "stale", message: err.message, provider: null };
  }
}

/** Send `grant` update to `POST /api/v1/providers/{provider}/commands`. */
export async function sendProviderGrantCommand(
  f: Fetcher,
  p: ProviderView,
  a: ProviderGrantAsk,
  commandId: string,
): Promise<ProviderSent> {
  let g: Got;
  try {
    g = await f(`${providerPath(p.provider)}/commands`, {
      method: "POST",
      body: providerGrantCommandBody(p, a, commandId),
    });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${p.label} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "provider" in g.body) {
    return { kind: "done", provider: g.body as ProviderView };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  try {
    const again = await f(providerPath(p.provider));
    return { kind: "stale", message: err.message, provider: again.status === 200 ? (again.body as ProviderView) : null };
  } catch {
    return { kind: "stale", message: err.message, provider: null };
  }
}

/** Active/non-revoked sandbox workers derived from a given provider (`<label>:<sandbox>`). */
export function providerSandboxes(
  provider: Pick<ProviderView, "label">,
  workers: readonly WorkerView[] | null | undefined,
): WorkerView[] {
  if (!workers || workers.length === 0) return [];
  const prefix = `${provider.label}:`;
  return workers
    .filter((w) => w.kind === "sandbox" && w.state !== "revoked" && w.label.startsWith(prefix))
    .sort((a, b) => a.label.localeCompare(b.label, undefined, { sensitivity: "base" }));
}

// ---- centralized per-worker config (`GET`/`PATCH /api/v1/workers/{worker}/config`) ----

export const workerConfigPath = (id: string) => `${workerPath(id)}/config`;

/** Provenance of one effective worker config key. */
export type WorkerConfigSource = "locked" | "control_plane" | "worker_local" | "default";

export function workerConfigSourceLabel(src: WorkerConfigSource): string {
  switch (src) {
    case "locked":
      return "Locked by worker";
    case "control_plane":
      return "Control plane";
    case "worker_local":
      return "Worker local";
    case "default":
      return "Default";
  }
}

export function workerConfigSourceTone(src: WorkerConfigSource): Tone {
  switch (src) {
    case "locked":
      return "warn";
    case "control_plane":
      return "progress";
    case "worker_local":
      return "working";
    case "default":
      return "idle";
  }
}

/** Whether a worker can take config updates (any non-revoked worker). */
export function canEditWorkerConfig(w: Pick<WorkerView, "state">): boolean {
  return w.state !== "revoked";
}

/** Resolve which layer owns a key in `WorkerConfigView`: locked > control_plane > worker_local > default. */
export function workerConfigKeySource(
  view: Pick<WorkerConfigView, "desired" | "report" | "locked_keys">,
  key: WorkerConfigKey,
): WorkerConfigSource {
  if (view.locked_keys.includes(key)) return "locked";
  const desiredVal = view.desired[key];
  const localVal = view.report?.local?.[key];
  if (key === "checkouts") {
    if (desiredVal && typeof desiredVal === "object" && Object.keys(desiredVal as Record<string, string>).length > 0) {
      return "control_plane";
    }
    if (localVal && typeof localVal === "object" && Object.keys(localVal as Record<string, string>).length > 0) {
      return "worker_local";
    }
    return "default";
  }
  if (desiredVal !== undefined && desiredVal !== null) return "control_plane";
  if (localVal !== undefined && localVal !== null) return "worker_local";
  return "default";
}

/** Sync badge summary comparing control-plane desired revision to the worker's last applied revision. */
export function workerConfigSyncStatus(input: {
  desired?: Pick<WorkerConfig, "revision"> | null;
  report?: Pick<WorkerConfigReport, "applied_revision"> | null;
}): { synced: boolean; tone: Tone; label: string; detail?: string } {
  const desiredRev = input.desired?.revision ?? 0;
  if (!input.report) {
    return desiredRev > 0
      ? { synced: false, tone: "warn", label: "Pending sync…", detail: `desired rev ${desiredRev}, awaiting worker report` }
      : { synced: true, tone: "idle", label: "Not reported yet" };
  }
  const applied = input.report.applied_revision;
  if (applied >= desiredRev) {
    return { synced: true, tone: "working", label: `Applied rev ${applied}` };
  }
  return {
    synced: false,
    tone: "warn",
    label: "Pending sync…",
    detail: `applied rev ${applied} · desired rev ${desiredRev}`,
  };
}

/** Exact `owner/name` repo slug (no wildcard `*`), matching Rust `valid_repo`. */
export function checkoutKeyOk(repo: string): boolean {
  const s = repo.trim();
  const i = s.indexOf("/");
  if (i <= 0 || i !== s.lastIndexOf("/") || i === s.length - 1) return false;
  const owner = s.slice(0, i);
  const name = s.slice(i + 1);
  const part = (x: string) => x !== "." && x !== ".." && /^[A-Za-z0-9._-]{1,100}$/.test(x);
  return part(owner) && part(name);
}

/** Partial patch object accepted by `PATCH /api/v1/workers/{worker}/config` (`null` clears an override). */
export type WorkerConfigPatch = Partial<Record<WorkerConfigKey, unknown>>;

/** Client-side validation matching Rust `WorkerConfig::validate`. Returns a human message or null. */
export function workerConfigPatchProblem(patch: WorkerConfigPatch): string | null {
  if ("slots" in patch && patch.slots !== null && patch.slots !== undefined) {
    const n = Number(patch.slots);
    if (!Number.isInteger(n) || n < 0 || n > 10_000) {
      return "Slots must be a whole number between 0 (unlimited) and 10,000.";
    }
  }
  if ("min_disk_mb" in patch && patch.min_disk_mb !== null && patch.min_disk_mb !== undefined) {
    const n = Number(patch.min_disk_mb);
    if (!Number.isInteger(n) || n < 0 || n > 1_048_576) {
      return "Min free disk must be a whole number between 0 and 1,048,576 MB.";
    }
  }
  if ("register_deadline_s" in patch && patch.register_deadline_s !== null && patch.register_deadline_s !== undefined) {
    const n = Number(patch.register_deadline_s);
    if (!Number.isInteger(n) || n < 10 || n > 600) {
      return "Register deadline must be a whole number between 10 and 600 seconds.";
    }
  }
  if ("rex" in patch && patch.rex !== null && patch.rex !== undefined) {
    const v = String(patch.rex).trim().toLowerCase();
    if (v !== "auto" && v !== "api" && v !== "cli") {
      return "Rex backend must be auto, api, or cli.";
    }
  }
  if ("checkouts" in patch && patch.checkouts !== null && patch.checkouts !== undefined) {
    if (typeof patch.checkouts !== "object" || Array.isArray(patch.checkouts)) {
      return "Checkouts must map owner/name to a local path.";
    }
    for (const [repo, p] of Object.entries(patch.checkouts as Record<string, unknown>)) {
      if (p === null) continue;
      if (!checkoutKeyOk(repo)) {
        return `"${repo}" isn't a valid owner/name repo slug.`;
      }
      if (typeof p !== "string" || !p.trim()) {
        return `Checkout path for "${repo}" cannot be empty.`;
      }
    }
  }
  if ("allowed_folders" in patch && patch.allowed_folders !== null && patch.allowed_folders !== undefined) {
    if (!Array.isArray(patch.allowed_folders)) return "Allowed folders must be a list of paths.";
    for (const p of patch.allowed_folders) {
      if (typeof p !== "string" || !p.trim()) return "Allowed folder paths cannot be empty.";
    }
  }
  if ("path_dirs" in patch && patch.path_dirs !== null && patch.path_dirs !== undefined) {
    if (!Array.isArray(patch.path_dirs)) return "Extra PATH dirs must be a list of paths.";
    for (const p of patch.path_dirs) {
      if (typeof p !== "string" || !p.trim()) return "PATH directory entries cannot be empty.";
    }
  }
  return null;
}

export type WorkerConfigGot = { ok: true; view: WorkerConfigView } | { ok: false; message: string };

/** Read `GET /api/v1/workers/{worker}/config`. */
export async function getWorkerConfig(f: Fetcher, id: string): Promise<WorkerConfigGot> {
  let g: Got;
  try {
    g = await f(workerConfigPath(id));
  } catch (e) {
    return { ok: false, message: (e as Error).message || "The hub didn't answer." };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "desired" in g.body) {
    return { ok: true, view: g.body as WorkerConfigView };
  }
  return { ok: false, message: errorOf(g).message };
}

export type WorkerConfigSent =
  | { kind: "done"; view: WorkerConfigView }
  | { kind: "stale"; message: string; view: WorkerConfigView | null }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

/** Send `PATCH /api/v1/workers/{worker}/config` with CAS `expected_revision` and optional `command_id`; re-reads on `stale_revision`. */
export async function patchWorkerConfig(
  f: Fetcher,
  id: string,
  expectedRevision: number,
  patch: WorkerConfigPatch,
  commandId?: string,
): Promise<WorkerConfigSent> {
  const body: Record<string, unknown> = { expected_revision: expectedRevision, patch };
  if (commandId) body.command_id = commandId;
  let g: Got;
  try {
    g = await f(workerConfigPath(id), { method: "PATCH", body });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: reload and check the configuration.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "desired" in g.body) {
    return { kind: "done", view: g.body as WorkerConfigView };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  const fresh = await getWorkerConfig(f, id);
  return { kind: "stale", message: err.message, view: fresh.ok ? fresh.view : null };
}

/** Normalize `Capabilities.agents` into structured `AgentCap` items for UI display & missing-hook detection. */
export function probedAgents(caps?: Capabilities | null): AgentCap[] {
  if (!caps?.agents) return [];
  return caps.agents.map((a) => (typeof a === "string" ? { app: a, hooks: true } : a));
}

// ---- worker build commit-skew helpers ----

export const WORKER_UPDATE_COMMAND = "git pull && just update";

function usableCommit(raw?: string | null): string | null {
  const s = raw?.trim();
  if (!s || s.toLowerCase() === "unknown") return null;
  return s;
}

/** 7-character display prefix of a commit SHA, or null if absent/unknown. */
export function shortCommit(commit?: string | null): string | null {
  const s = usableCommit(commit);
  return s ? s.slice(0, 7) : null;
}

/** True when both commits are known and disagree (7+ char hex prefix matches count as equal). */
export function commitsDiffer(workerCommit?: string | null, controlCommit?: string | null): boolean {
  const w = usableCommit(workerCommit)?.toLowerCase();
  const c = usableCommit(controlCommit)?.toLowerCase();
  if (!w || !c) return false;
  if (w === c) return false;
  const isHex = (s: string) => s.length >= 7 && /^[0-9a-f]+$/.test(s);
  if (isHex(w) && isHex(c) && (w.startsWith(c) || c.startsWith(w))) return false;
  return true;
}

/** Derive the control plane's build commit from the embedded worker's `config_report.commit` (or an explicit fallback). */
export function controlPlaneCommit(
  workers: readonly Pick<WorkerView, "kind" | "config_report">[] | null | undefined,
  fallbackCommit?: string | null,
): string | null {
  const embedded = workers?.find((w) => w.kind === "embedded");
  return usableCommit(embedded?.config_report?.commit) ?? usableCommit(fallbackCommit);
}

export type WorkerBuildSkew =
  | { outdated: false; status: "current" | "unknown"; workerCommit: string | null; controlCommit: string | null }
  | { outdated: true; status: "skewed"; workerCommit: string; controlCommit: string }
  | { outdated: true; status: "legacy"; workerCommit: null; controlCommit: string };

/** Compare a worker's reported commit against the control plane's commit. */
export function workerBuildSkew(
  w: Pick<WorkerView, "kind" | "config_report">,
  controlCommit?: string | null,
): WorkerBuildSkew {
  const cc = usableCommit(controlCommit);
  if (w.kind === "embedded") {
    return { outdated: false, status: "current", workerCommit: usableCommit(w.config_report?.commit), controlCommit: cc };
  }
  if (!cc || !w.config_report) {
    return { outdated: false, status: "unknown", workerCommit: usableCommit(w.config_report?.commit), controlCommit: cc };
  }
  if (w.config_report.commit == null) {
    return { outdated: true, status: "legacy", workerCommit: null, controlCommit: cc };
  }
  const wc = usableCommit(w.config_report.commit);
  if (!wc) {
    return { outdated: false, status: "unknown", workerCommit: null, controlCommit: cc };
  }
  if (commitsDiffer(wc, cc)) {
    return { outdated: true, status: "skewed", workerCommit: wc, controlCommit: cc };
  }
  return { outdated: false, status: "current", workerCommit: wc, controlCommit: cc };
}

/** Format a worker's reported version and short commit (`0.1.0 (f231cc4)`). */
export function workerVersionText(report?: Pick<WorkerConfigReport, "version" | "commit"> | null): string | null {
  if (!report) return null;
  const ver = report.version?.trim() || null;
  const sha = shortCommit(report.commit);
  if (ver && sha) return `${ver} (${sha})`;
  return ver ?? sha;
}
