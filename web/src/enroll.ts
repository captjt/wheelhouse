// Workers joining, pausing and leaving (docs/fleet-v2.md §9.2, §10.3):
// what `wh workers invite`, `drain`, `undrain` and `revoke` do, as the web
// asks for them; and the runs other control planes placed on this Mac
// (`elsewhere`, M2-B), as `wh run ls` lists them. Pure: no React, no fetch.
import { errorOf, type Fetcher, type Got, type WorkerView } from "./runs.ts";

// ---- the invite (§10.3 step 1) ----

/** The roles a worker may run (§3.2's `RoleKind`). None chosen: the hub's default, agent. */
export const ROLES = ["agent", "reviewer", "checker", "builder", "helper"] as const;
export type Role = (typeof ROLES)[number];

/** How long an invite's code works: the CLI's 15 minutes by default, up to a day (§10.3). */
export const TTLS: { s: number; words: string }[] = [
  { s: 15 * 60, words: "15 minutes" },
  { s: 60 * 60, words: "1 hour" },
  { s: 24 * 60 * 60, words: "24 hours" },
];

export type InviteAsk = { label: string; projects: string; roles: Role[]; ttl_s: number };

export const emptyInvite = (): InviteAsk => ({ label: "", projects: "", roles: ["agent"], ttl_s: TTLS[0].s });

/** A worker's name as the hub takes it: 1 to 40 letters, digits, dashes, dots or underscores. */
export const labelOk = (l: string) => /^[A-Za-z0-9._-]{1,40}$/.test(l.trim());

/** The projects asked for, one per word or comma: `captjt/*, acme/api`. */
export const projectsOf = (s: string) => s.split(/[\s,]+/).map((p) => p.trim()).filter(Boolean);

/** Why the invite can't be asked for yet, or null. */
export function inviteProblem(a: InviteAsk): string | null {
  if (!a.label.trim()) return "Name the worker: the other Mac's name, like mbp.";
  if (!labelOk(a.label)) return "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores.";
  if (a.roles.length === 0) return "Pick at least one role it may run.";
  return null;
}

/** §9.2's body, as `wh workers invite NAME --projects … --roles … --ttl …` sends it. */
export function inviteBody(a: InviteAsk): { label: string; kind: "host"; grant: { projects?: string[]; roles?: Role[] }; ttl_s: number } {
  const grant: { projects?: string[]; roles?: Role[] } = {};
  const projects = projectsOf(a.projects);
  if (projects.length) grant.projects = projects;
  if (a.roles.length) grant.roles = [...a.roles];
  return { label: a.label.trim(), kind: "host", grant, ttl_s: a.ttl_s };
}

/** `201` from `POST /api/v1/workers/invites`: `code` is shown once and never kept. */
export type Invited = { invite: string; code: string; expires_at: string; control: { id: string; fingerprint: string; endpoint: string } };

/** What to run on the other Mac. The code never goes in it: `wh worker enroll` asks for it (V14b). */
export const enrollCommand = (endpoint: string) => `wh worker enroll --server ${endpoint || "https://<this Mac>.<tailnet>.ts.net:7500"}`;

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
    enroll: enrollCommand(i.control?.endpoint ?? ""),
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
