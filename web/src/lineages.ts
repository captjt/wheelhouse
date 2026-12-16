// Writable workspace lineage helpers and owner API commands (docs/fleet-v2.md §26.5, §28.4).
// Pure logic except the command senders which take a `Fetcher`, so `node --test` runs it all.

import {
  COMMAND_TIMEOUT_MS,
  errorOf,
  newCommandId,
  runRoleLabel,
  type AcceptLoss,
  type AttemptRef,
  type Excluded,
  type ExcludeWhy,
  type Fetcher,
  type Got,
  type LineageState,
  type LineageView,
  type PreviewMove,
  type RunState,
  type Tone,
} from "./runs.ts";

export const lineagePath = (name: string) => `/api/v1/lineages/${encodeURIComponent(name)}`;

export function lineageStateLabel(state: LineageState): string {
  switch (state) {
    case "live":
      return "live";
    case "moving":
      return "moving";
    case "parked":
      return "parked";
    case "ended":
      return "ended";
    default:
      return state.replace(/_/g, " ");
  }
}

export function lineageTone(state: LineageState): Tone {
  switch (state) {
    case "live":
      return "working";
    case "moving":
      return "progress";
    case "parked":
      return "warn";
    case "ended":
    default:
      return "idle";
  }
}

export function excludeWhyLabel(why: ExcludeWhy): string {
  switch (why) {
    case "ignored":
      return "ignored by git";
    case "oversized":
      return "over 25 MiB limit";
    case "symlink_outside":
      return "symlink outside workspace";
    case "lfs":
      return "Git LFS object";
    case "submodule":
      return "submodule";
    case "hard_link":
      return "hard link";
    case "special_file":
      return "special file";
    case "unsafe_path":
      return "unsafe path";
    default:
      return why.replace(/_/g, " ");
  }
}

/** Whether an exclusion represents real content beyond git-ignored build files. */
export function isNonIgnoredExclusion(ex: Pick<Excluded, "why">): boolean {
  return ex.why !== "ignored";
}

/** Human description of a lost attempt, naming both the attempt and whose it was (§26.5, M4-H brief). */
export type LostAttemptInfo = {
  attempt: AttemptRef;
  alias: string;
  owner: string;
  summary: string;
};

/**
 * Resolve a lost attempt to its alias and whose it was (worker label and role),
 * using held runs when available and falling back to the lineage's home label.
 */
export function describeLostAttempt(
  attempt: AttemptRef,
  lineage: Pick<LineageView, "docket" | "label" | "worker">,
  runs: RunState[] = [],
): LostAttemptInfo {
  const run = runs.find((r) => r.run === attempt.run);
  const att = run?.attempts?.find((a) => a.attempt.n === attempt.n);
  const alias = att?.alias ?? (run ? `${run.alias}.${attempt.n}` : `${attempt.run.slice(0, 8)}.${attempt.n}`);
  const role = run ? runRoleLabel(run) : null;
  const worker = att?.worker_label || lineage.label || (lineage.worker ? lineage.worker.slice(0, 8) : null);
  const ownerParts = [role, worker ? `on ${worker}` : null].filter(Boolean);
  const owner = ownerParts.length > 0 ? ownerParts.join(" ") : `run ${attempt.run.slice(0, 8)}`;
  return {
    attempt,
    alias,
    owner,
    summary: `Attempt ${alias} (${owner})`,
  };
}

/** Plain guidance for parked or moving lineages (§26.5). */
export function lineageGuidance(l: Pick<LineageView, "state" | "reason" | "label" | "worker" | "checkpoint">): { tone: "warn" | "info"; headline: string; body: string } | null {
  if (l.state === "parked") {
    const canRevive = !!l.worker;
    const why = l.reason ? l.reason.replace(/_/g, " ") : "no verified checkpoint";
    if (l.reason === "checkpoint_mismatch") {
      return {
        tone: "warn",
        headline: "Lineage parked after restore mismatch",
        body: "The restore did not match the checkpoint tree. Move with explicit loss acceptance from an earlier checkpoint, or restore from the remote branch.",
      };
    }
    return {
      tone: "warn",
      headline: `Lineage parked (${why})`,
      body: canRevive
        ? `Waiting on ${l.label ?? "its home worker"} to return, or move with explicit loss acceptance, or restore from the remote branch.`
        : "No worker holds a usable worktree for this generation. Move from an earlier verified checkpoint with loss acceptance, or restore from the remote branch.",
    };
  }
  if (l.state === "moving") {
    return {
      tone: "info",
      headline: "Moving to a new worker",
      body: "The next builder run will place on an eligible worker and restore the verified checkpoint.",
    };
  }
  return null;
}

export type PreviewMoveResult =
  | { ok: true; preview: PreviewMove }
  | { ok: false; code: string; message: string };

/**
 * Preview moving a lineage (`POST /api/v1/lineages/{lineage}/commands` with `action: "preview_move"`).
 * Writes nothing. Omits `to` because `control/lineages.rs` places the next builder via §18 with no pin.
 */
export async function sendPreviewMove(
  f: Fetcher,
  lineage: Pick<LineageView, "lineage" | "revision">,
  commandId: string = newCommandId(),
): Promise<PreviewMoveResult> {
  let g: Got;
  try {
    g = await f(`${lineagePath(lineage.lineage)}/commands`, {
      method: "POST",
      body: {
        command_id: commandId,
        action: "preview_move",
        expected_revision: lineage.revision,
        reason: "",
      },
    });
  } catch (e) {
    return { ok: false, code: "unavailable", message: (e as Error).message || "The hub didn't answer." };
  }
  if (g.status >= 200 && g.status < 300 && g.body && typeof g.body === "object") {
    return { ok: true, preview: g.body as PreviewMove };
  }
  const err = errorOf(g);
  return { ok: false, code: err.code, message: err.message };
}

export type LineageCommandSent =
  | { kind: "done"; lineage: LineageView }
  | { kind: "stale"; message: string; lineage: LineageView | null; reread?: string }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

async function sendLineageWrite(
  f: Fetcher,
  lineageName: string,
  body: Record<string, unknown>,
): Promise<LineageCommandSent> {
  let g: Got;
  try {
    g = await f(`${lineagePath(lineageName)}/commands`, { method: "POST", body });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? `The hub didn't answer in ${COMMAND_TIMEOUT_MS / 1000} s` : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${lineageName} again.` };
  }
  if (g.status >= 200 && g.status < 300) {
    const view = g.body as LineageView | null;
    if (view && typeof view.lineage === "string") return { kind: "done", lineage: view };
    return { kind: "unknown", message: `The hub's answer had no lineage: look at ${lineageName} again.` };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  let fresh: LineageView | null = null;
  let reread: string | undefined;
  try {
    const again = await f(lineagePath(lineageName));
    if (again.status === 200) fresh = again.body as LineageView;
    else reread = errorOf(again).message;
  } catch (ex) {
    reread = (ex as Error).message || "the hub didn't answer";
  }
  return { kind: "stale", message: err.message, lineage: fresh, reread };
}

/** Commit a lineage move using `expected_checkpoint` from `preview_move` (§26.5 step 3–4). */
export function sendMoveLineage(
  f: Fetcher,
  lineage: Pick<LineageView, "lineage" | "revision">,
  opts: { expectedCheckpoint: string; acceptLoss?: AcceptLoss | null; reason: string },
  commandId: string = newCommandId(),
): Promise<LineageCommandSent> {
  const body: Record<string, unknown> = {
    command_id: commandId,
    action: "move",
    expected_checkpoint: opts.expectedCheckpoint,
    expected_revision: lineage.revision,
    reason: opts.reason.trim(),
  };
  if (opts.acceptLoss) {
    body.accept_loss = opts.acceptLoss;
  }
  return sendLineageWrite(f, lineage.lineage, body);
}

/** Restore a parked lineage from a remote Git branch tip (§26.5, §28.4). */
export function sendRestoreFromBranch(
  f: Fetcher,
  lineage: Pick<LineageView, "lineage" | "revision">,
  opts: { branch?: string; acceptLoss: AcceptLoss; reason: string },
  commandId: string = newCommandId(),
): Promise<LineageCommandSent> {
  const body: Record<string, unknown> = {
    command_id: commandId,
    action: "restore_from_branch",
    accept_loss: opts.acceptLoss,
    expected_revision: lineage.revision,
    reason: opts.reason.trim(),
  };
  if (opts.branch?.trim()) {
    body.branch = opts.branch.trim();
  }
  return sendLineageWrite(f, lineage.lineage, body);
}
