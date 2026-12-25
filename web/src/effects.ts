// Outward effects ledger helpers and owner API commands.
// Pure logic except `sendEffectCommand` which takes a `Fetcher`, so `node --test` runs it all.

import {
  COMMAND_TIMEOUT_MS,
  errorOf,
  newCommandId,
  type EffectAction,
  type EffectDetailResponse,
  type EffectKind,
  type EffectState,
  type EffectView,
  type Fetcher,
  type Got,
  type ProviderReceipt,
  type Tone,
} from "./runs.ts";

export const MAX_EFFECT_SENDS = 3;

export const effectPath = (id: string) => `/api/v1/effects/${encodeURIComponent(id)}`;

export const effectPayloadPath = (id: string) => `${effectPath(id)}/payload`;

export const effectHref = (id: string) => `#/effects/${encodeURIComponent(id)}`;

/**
 * Breadcrumb parent for a docket page: when opened from Effects, use the
 * docket's own place (Reviews, Builds, Done, or Active) instead of "Effects".
 */
export function docketCrumb(
  d: { status?: string; protocol?: string; review?: unknown; build?: unknown },
  from: { path: string; title: string },
): { path: string; title: string } {
  if (from.path !== "/effects" && !from.path.startsWith("/effects/")) return from;
  if (d.protocol === "review" || d.review) return { path: "/reviews", title: "Reviews" };
  if (d.protocol === "build" || d.build) return { path: "/builds", title: "Builds" };
  if (d.status === "done" || d.status === "dropped") return { path: "/view/done", title: "Done" };
  return { path: "/view/active", title: "Active" };
}

/** Human label for an effect kind. */
export function effectKindLabel(kind: EffectKind): string {
  switch (kind) {
    case "push":
      return "Push branch";
    case "pr_create":
      return "Open pull request";
    case "review_post":
      return "Post review";
    case "comment_reply":
      return "Reply to comment";
    case "issue_comment":
      return "Post comment";
    case "reviewers_request":
      return "Request reviewers";
    default:
      return kind.replace(/_/g, " ");
  }
}

/** Human label for an effect state. */
export function effectStateLabel(state: EffectState): string {
  switch (state) {
    case "proposed":
      return "proposed";
    case "authorized":
      return "authorized";
    case "sending":
      return "sending";
    case "confirmed":
      return "confirmed";
    case "unknown":
      return "unknown";
    case "denied":
      return "denied";
    case "invalidated":
      return "invalidated";
    case "failed":
      return "failed";
    default:
      return state.replace(/_/g, " ");
  }
}

/** Visual tone for an effect state. */
export function effectTone(state: EffectState): Tone {
  switch (state) {
    case "confirmed":
      return "working";
    case "sending":
    case "authorized":
      return "progress";
    case "proposed":
    case "unknown":
      return "warn";
    case "failed":
      return "error";
    case "denied":
    case "invalidated":
    default:
      return "idle";
  }
}

export type EffectFilter = "all" | "attention" | "pending" | "settled";

/** Invalidated reasons that mean the effect is already superseded or no longer actionable. */
export const SUPPRESSED_EFFECT_REASONS = new Set([
  "retried",
  "newer_version",
  "draft_changed",
  "docket_closed",
  "head_moved",
  "parent_failed",
]);

/** Parse a versioned `op_key` (`<base>:v<n>` with canonical positive integer `n`, matching `control/effects.rs`). */
export function parseOpKey(opKey?: string | null): { base: string; version: number } | null {
  if (!opKey) return null;
  const idx = opKey.lastIndexOf(":v");
  if (idx <= 0) return null;
  const base = opKey.slice(0, idx);
  const ver = opKey.slice(idx + 2);
  if (!/^[1-9]\d*$/.test(ver)) return null;
  const version = Number(ver);
  if (!Number.isSafeInteger(version) || version < 1) return null;
  return { base, version };
}

/** Whether a newer `:v<n>` version of the same `op_key` base exists in `allEffects`. */
export function isEffectSuperseded(
  e: Pick<EffectView, "effect" | "op_key">,
  allEffects: ReadonlyArray<Pick<EffectView, "effect" | "op_key">> = [],
): boolean {
  const parsed = parseOpKey(e.op_key);
  if (!parsed || allEffects.length === 0) return false;
  for (const other of allEffects) {
    if (other.effect === e.effect) continue;
    const o = parseOpKey(other.op_key);
    if (o && o.base === parsed.base && o.version > parsed.version) return true;
  }
  return false;
}

/** Whether any known effect depends on `e` as its `parent`. */
export function effectHasChildren(
  e: Pick<EffectView, "effect">,
  allEffects: ReadonlyArray<Pick<EffectView, "parent">> = [],
): boolean {
  return allEffects.some((other) => other.parent === e.effect);
}

function isSuppressedReason(e: Pick<EffectView, "state" | "reason">): boolean {
  return (e.state === "failed" || e.state === "invalidated") && !!e.reason && SUPPRESSED_EFFECT_REASONS.has(e.reason);
}

/** Actions offered in the UI, hiding `retry` on superseded versions or suppressed terminal states. */
export function effectPermittedActions(
  e: Pick<EffectView, "effect" | "op_key" | "state" | "reason" | "permitted">,
  allEffects: ReadonlyArray<Pick<EffectView, "effect" | "op_key">> = [],
): EffectAction[] {
  const suppressRetry = isEffectSuperseded(e, allEffects) || isSuppressedReason(e);
  return e.permitted.filter((a): a is EffectAction => {
    if (a !== "authorize" && a !== "deny" && a !== "lookup" && a !== "resolve" && a !== "retry") return false;
    if (a === "retry" && suppressRetry) return false;
    return true;
  });
}

/** Whether an effect needs owner attention right now. */
export function effectNeedsAttention(
  e: Pick<EffectView, "effect" | "op_key" | "state" | "reason" | "permitted">,
  allEffects: ReadonlyArray<Pick<EffectView, "effect" | "op_key">> = [],
): boolean {
  if (isEffectSuperseded(e, allEffects) || isSuppressedReason(e)) return false;
  if (e.state === "invalidated") return e.permitted.includes("retry");
  if (e.state === "unknown" || e.state === "failed" || e.state === "proposed") return true;
  return false;
}

export function effectFilterMatches(
  e: Pick<EffectView, "effect" | "op_key" | "state" | "reason" | "permitted">,
  filter: EffectFilter,
  allEffects: ReadonlyArray<Pick<EffectView, "effect" | "op_key">> = [],
): boolean {
  switch (filter) {
    case "all":
      return true;
    case "attention":
      return effectNeedsAttention(e, allEffects);
    case "pending":
      return e.state === "proposed" || e.state === "authorized" || e.state === "sending" || e.state === "unknown";
    case "settled":
      return e.state === "confirmed" || e.state === "denied" || e.state === "invalidated" || e.state === "failed";
  }
}

const STATE_RANK: Record<string, number> = {
  unknown: 0,
  failed: 1,
  proposed: 2,
  sending: 3,
  authorized: 4,
  invalidated: 5,
  denied: 6,
  confirmed: 7,
};

/** Order effects with Unknown, Failed, and Proposed first, then newest first within each tier. */
export function orderEffects(effects: EffectView[]): EffectView[] {
  return [...effects].sort((a, b) => {
    const ra = STATE_RANK[a.state] ?? 8;
    const rb = STATE_RANK[b.state] ?? 8;
    if (ra !== rb) return ra - rb;
    return b.created_at.localeCompare(a.created_at) || b.effect.localeCompare(a.effect);
  });
}

/** Plain explanation for the owner of what happened and what to do next. */
export type EffectGuidance = {
  tone: "warn" | "error" | "info";
  headline: string;
  body: string;
  next: string;
};

export function effectGuidance(e: Pick<EffectView, "kind" | "state" | "target" | "sends" | "reason" | "detail" | "permitted">): EffectGuidance | null {
  const what = effectKindLabel(e.kind).toLowerCase();
  const reasonWords = e.reason ? e.reason.replace(/_/g, " ") : null;

  if (e.state === "unknown") {
    const canRetry = e.permitted.includes("retry");
    const mayHave =
      e.kind === "pr_create"
        ? `The pull request for ${e.target} may have opened on GitHub.`
        : e.kind === "push"
          ? `The push to ${e.target} may have reached GitHub.`
          : e.kind === "review_post"
            ? `The review on ${e.target} may have posted to GitHub.`
            : `The ${what} on ${e.target} may have reached GitHub.`;
    const why =
      e.reason === "publisher_restarted"
        ? "The publisher restarted while this request was in flight."
        : e.reason === "restored"
          ? "This store was restored from backup, so Wheelhouse must check GitHub before sending again."
          : "GitHub did not answer in time or the connection dropped.";
    const next = canRetry
      ? `Absence was proved after ${e.sends} sends. Check GitHub, then Retry to propose a fresh version, Look again, or Resolve with what you see.`
      : `Look on GitHub first. Run Look again to re-check GitHub now, or Resolve as confirmed or failed once you know what landed.`;
    return {
      tone: "warn",
      headline: "Outcome unknown",
      body: `${mayHave} ${why}`,
      next,
    };
  }

  if (e.state === "failed") {
    const why = e.detail?.trim() || (reasonWords ? `Refused (${reasonWords}).` : "GitHub refused this write.");
    const next = e.permitted.includes("retry")
      ? e.kind === "push"
        ? "Nothing was overwritten. Check the remote branch, rebase if needed, then Retry to propose a new version."
        : "Nothing was written. Review the refusal above, then Retry to propose a fresh version."
      : "Nothing was written. Check the docket for the next step.";
    return {
      tone: "error",
      headline: "Failed",
      body: why,
      next,
    };
  }

  if (e.state === "proposed") {
    return {
      tone: "info",
      headline: "Waiting for your approval",
      body: `Ready to ${what} on ${e.target}. Nothing goes to GitHub until you authorize it.`,
      next: "Review the target and payload digest, then Authorize to send or Deny to cancel.",
    };
  }

  if (e.state === "invalidated") {
    const why = e.detail?.trim() || (reasonWords ? `Invalidated: ${reasonWords}.` : "Preconditions changed before sending.");
    const next = e.permitted.includes("retry")
      ? "Retry to re-render and propose a new version against the current state."
      : "This version was superseded or is no longer needed.";
    return {
      tone: "info",
      headline: "Invalidated",
      body: why,
      next,
    };
  }

  return null;
}

/** Display summary of a provider receipt. */
export function receiptSummary(r?: ProviderReceipt | null): { text: string; url?: string; badge?: string } | null {
  if (!r) return null;
  switch (r.kind) {
    case "pushed": {
      const sha = typeof r.sha === "string" ? r.sha.slice(0, 7) : "";
      return { text: `Pushed ${r.branch} at ${sha}` };
    }
    case "pr":
      return {
        text: `PR #${r.number}`,
        url: typeof r.url === "string" && r.url ? r.url : undefined,
        badge: r.reused ? "reused" : undefined,
      };
    case "review":
      return {
        text: `Review #${r.id} (${r.state})`,
        url: typeof r.url === "string" && r.url ? r.url : undefined,
      };
    case "comment":
      return {
        text: `Comment #${r.id}`,
        url: typeof r.url === "string" && r.url ? r.url : undefined,
      };
    case "requested":
      return {
        text: `Requested ${Array.isArray(r.reviewers) ? r.reviewers.join(", ") : ""}`,
      };
    default:
      return { text: String(r.kind) };
  }
}

/** Effect command draft built by the UI before posting to `/api/v1/effects/{id}/commands`. */
export type EffectCommandDraft =
  | { action: "authorize"; reason: string }
  | { action: "deny" }
  | { action: "lookup" }
  | { action: "retry" }
  | { action: "resolve"; as: "confirmed" | "failed" | null; reason: string; prNumber: string; prUrl: string };

export function effectCommandDraft(action: EffectAction): EffectCommandDraft {
  switch (action) {
    case "authorize":
      return { action: "authorize", reason: "" };
    case "deny":
      return { action: "deny" };
    case "lookup":
      return { action: "lookup" };
    case "retry":
      return { action: "retry" };
    case "resolve":
      return { action: "resolve", as: null, reason: "", prNumber: "", prUrl: "" };
  }
}

export function effectActionView(e: Pick<EffectView, "kind" | "state" | "target" | "sends">, action: EffectAction): { label: string; ask: string; detail: string; primary?: boolean; destructive?: boolean } {
  switch (action) {
    case "authorize":
      return {
        label: "Authorize",
        ask: `Authorize ${effectKindLabel(e.kind).toLowerCase()}?`,
        detail: `Approves the exact stored payload for ${e.target} (and any dependent child effects) and queues it for the publisher.`,
        primary: true,
      };
    case "deny":
      return {
        label: "Deny",
        ask: `Deny ${effectKindLabel(e.kind).toLowerCase()}?`,
        detail: `Marks this effect denied so nothing is sent to ${e.target}.`,
        destructive: true,
      };
    case "lookup":
      return {
        label: "Look again",
        ask: "Look up on GitHub now?",
        detail: `Asks the publisher to check ${e.target} immediately instead of waiting for the next scheduled lookup.`,
      };
    case "resolve":
      return {
        label: "Resolve",
        ask: "Resolve this unknown effect?",
        detail: "Records your word on whether it landed on GitHub (confirmed) or did not (failed), and wakes the controller.",
      };
    case "retry":
      return {
        label: "Retry",
        ask: "Propose a new version?",
        detail:
          e.state === "unknown"
            ? `Ends this version after ${e.sends} sends and asks the controller to propose the next version.`
            : "Asks the controller to re-render from current state and propose the next version.",
        primary: true,
      };
  }
}

export function effectCommandReady(draft: EffectCommandDraft, opts: { requirePrReceipt?: boolean } = {}): boolean {
  if (draft.action !== "resolve") return true;
  if (!draft.as) return false;
  if (!draft.reason.trim()) return false;
  if (draft.as === "confirmed") {
    const raw = draft.prNumber.trim();
    if (opts.requirePrReceipt && !raw) return false;
    if (raw) {
      const n = Number(raw);
      if (!Number.isInteger(n) || n <= 0) return false;
    }
  }
  return true;
}

export function buildEffectCommandBody(e: Pick<EffectView, "kind" | "repo" | "revision">, draft: EffectCommandDraft, commandId: string): Record<string, unknown> {
  const base: Record<string, unknown> = {
    command_id: commandId,
    action: draft.action,
    expected_revision: e.revision,
  };
  if (draft.action === "authorize" && draft.reason.trim()) {
    base.reason = draft.reason.trim();
  }
  if (draft.action === "resolve") {
    base.as = draft.as;
    base.reason = draft.reason.trim();
    if (draft.as === "confirmed" && e.kind === "pr_create" && draft.prNumber.trim()) {
      const n = Number(draft.prNumber.trim());
      if (Number.isInteger(n) && n > 0) {
        const url = draft.prUrl.trim() || `https://github.com/${e.repo}/pull/${n}`;
        base.receipt = { kind: "pr", number: n, url, reused: false };
      }
    }
  }
  return base;
}

export type EffectCommandSent =
  | { kind: "done"; effect: EffectView }
  | { kind: "stale"; message: string; effect: EffectDetailResponse | null; again: boolean; reread?: string }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

/** Send an owner command to `POST /api/v1/effects/{effect}/commands`. */
export async function sendEffectCommand(
  f: Fetcher,
  e: EffectView,
  draft: EffectCommandDraft,
  commandId: string = newCommandId(),
): Promise<EffectCommandSent> {
  let g: Got;
  try {
    g = await f(`${effectPath(e.effect)}/commands`, {
      method: "POST",
      body: buildEffectCommandBody(e, draft, commandId),
    });
  } catch (err) {
    const ex = err as Error;
    const why = ex.name === "TimeoutError" ? `The hub didn't answer in ${COMMAND_TIMEOUT_MS / 1000} s` : ex.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at effect ${e.effect.slice(0, 8)} again.` };
  }
  if (g.status >= 200 && g.status < 300) {
    const updated = g.body as EffectView | null;
    if (updated && typeof updated.effect === "string") return { kind: "done", effect: updated };
    return { kind: "unknown", message: `The hub's answer had no effect: look at ${e.effect.slice(0, 8)} again.` };
  }
  const err = errorOf(g);
  if (err.code !== "stale_revision") return { kind: "refused", code: err.code, message: err.message };
  let fresh: EffectDetailResponse | null = null;
  let reread: string | undefined;
  try {
    const again = await f(effectPath(e.effect));
    if (again.status === 200) fresh = again.body as EffectDetailResponse;
    else reread = errorOf(again).message;
  } catch (ex) {
    reread = (ex as Error).message || "the hub didn't answer";
  }
  if (!fresh) return { kind: "stale", message: err.message, effect: null, again: false, reread: reread ?? "the hub's answer had no effect" };
  return { kind: "stale", message: err.message, effect: fresh, again: fresh.permitted.includes(draft.action) };
}

// ---- Effect payload preview (`GET /api/v1/effects/{effect}/payload`) ----

export type ReviewInlineComment = {
  path?: string;
  line?: number;
  start_line?: number;
  side?: string;
  body?: string;
};

export type EffectPayload =
  | {
      kind: "push";
      repo: string;
      branch: string;
      new: string;
      bundle: string;
      lease?: string | null;
      rewrite?: boolean;
    }
  | {
      kind: "pr_create";
      repo: string;
      base: string;
      branch: string;
      head: string;
      title: string;
      body: string;
      draft?: boolean;
      body_text?: string | null;
      body_missing?: boolean;
      body_truncated?: boolean;
    }
  | {
      kind: "review_post";
      repo: string;
      pr: number;
      head: string;
      marker: string;
      review: {
        event?: string;
        body?: string;
        commit_id?: string;
        comments?: ReviewInlineComment[];
      };
    }
  | {
      kind: "comment_reply";
      repo: string;
      pr: number;
      reply_to: number;
      body: string;
    }
  | {
      kind: "issue_comment";
      repo: string;
      number: number;
      body: string;
    }
  | {
      kind: "reviewers_request";
      repo: string;
      pr: number | { number?: number; from_parent?: string };
      reviewers: string[];
    };

export type EffectPayloadResponse = {
  effect: string;
  kind: EffectKind;
  docket: string;
  repo: string;
  target: string;
  state: EffectState;
  digest: string;
  payload: EffectPayload;
};

export type EffectPayloadResult =
  | { ok: true; data: EffectPayloadResponse }
  | { ok: false; message: string };

/** Fetch the decoded outward write payload for an effect before authorization. */
export async function fetchEffectPayload(f: Fetcher, id: string): Promise<EffectPayloadResult> {
  let g: Got;
  try {
    g = await f(effectPayloadPath(id));
  } catch (err) {
    return { ok: false, message: (err as Error).message || "The hub didn't answer." };
  }
  if (g.status === 200 && g.body && typeof g.body === "object") {
    const data = g.body as EffectPayloadResponse;
    if (data.payload && typeof data.payload === "object") return { ok: true, data };
  }
  return { ok: false, message: errorOf(g).message };
}

/** Human-readable PR reference for `reviewers_request` payloads. */
export function reviewersPrLabel(pr: number | { number?: number; from_parent?: string }): string {
  if (typeof pr === "number") return `#${pr}`;
  if (typeof pr?.number === "number") return `#${pr.number}`;
  if (pr?.from_parent) return "PR opened by parent effect";
  return "PR";
}

/** Human label for a GitHub review event (`APPROVE`, `REQUEST_CHANGES`, `COMMENT`). */
export function reviewEventLabel(event?: string | null): { label: string; tone: Tone } {
  switch ((event ?? "").toUpperCase()) {
    case "APPROVE":
      return { label: "Approve", tone: "working" };
    case "REQUEST_CHANGES":
      return { label: "Request changes", tone: "warn" };
    case "COMMENT":
      return { label: "Comment", tone: "progress" };
    default:
      return { label: event || "Review", tone: "idle" };
  }
}
