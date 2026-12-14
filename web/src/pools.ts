// Host pools and provider pools (docs/fleet-v2.md §19.1, §19.6, §24.2):
// listing, creating, editing and removing host pools, and summarizing
// provider pool offers. Pure: no React, no fetch.
import { patternOk, poolNameOk, ROLES, tokensOf, type Role } from "./enroll.ts";
import { errorOf, workerRunsOn, type Fetcher, type Got, type PoolOffer, type PoolView } from "./runs.ts";

export type PoolAsk = {
  name: string;
  description: string;
  projects: string;
  roles: Role[];
};

export const emptyPoolAsk = (): PoolAsk => ({
  name: "",
  description: "",
  projects: "",
  roles: [],
});

export function poolAskFrom(p: PoolView): PoolAsk {
  return {
    name: p.name,
    description: p.description ?? "",
    projects: (p.projects ?? []).join(", "),
    roles: (p.roles ?? []).filter((r): r is Role => (ROLES as readonly string[]).includes(r)),
  };
}

/** Why a host pool form cannot be submitted yet, or null when valid (§19.1, §19.6). */
export function poolProblem(a: PoolAsk, editing = false): string | null {
  if (!editing) {
    if (!a.name.trim()) return "Name the pool (for example, mac or gpu).";
    if (!poolNameOk(a.name)) return "A pool name is 1 to 32 lowercase letters, digits and dashes, starting with a letter or digit.";
  }
  if (a.description.trim().length > 500) return "A pool's description is at most 500 characters.";
  const badProj = tokensOf(a.projects).find((p) => !patternOk(p));
  if (badProj) return `"${badProj}" isn't a project pattern: use *, owner/* or owner/name.`;
  return null;
}

/** `PUT /api/v1/pools/{name}` body (§19.6). Sends `""` when description is cleared so the server clears it. */
export function putPoolBody(a: PoolAsk, commandId: string, expectedRevision?: number): Record<string, unknown> {
  const body: Record<string, unknown> = {
    command_id: commandId,
    description: a.description.trim(),
    projects: tokensOf(a.projects),
    roles: [...a.roles],
  };
  if (expectedRevision !== undefined) body.expected_revision = expectedRevision;
  return body;
}

/** `DELETE /api/v1/pools/{name}` body (§19.6). */
export function deletePoolBody(commandId: string, expectedRevision: number): { command_id: string; expected_revision: number } {
  return { command_id: commandId, expected_revision: expectedRevision };
}

export const poolPath = (name: string) => `/api/v1/pools/${encodeURIComponent(name.trim())}`;

export type PoolPutResult =
  | { kind: "done"; pool: PoolView }
  | { kind: "stale"; message: string }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

/** Create (`expectedRevision` omitted) or update a host pool (§19.6). */
export async function sendPutPool(
  f: Fetcher,
  name: string,
  a: PoolAsk,
  commandId: string,
  expectedRevision?: number,
): Promise<PoolPutResult> {
  let g: Got;
  try {
    g = await f(poolPath(name), { method: "PUT", body: putPoolBody(a, commandId, expectedRevision) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${name} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object" && "name" in g.body) {
    return { kind: "done", pool: g.body as PoolView };
  }
  const err = errorOf(g);
  if (err.code === "stale_revision") return { kind: "stale", message: err.message };
  return { kind: "refused", code: err.code, message: err.message };
}

export type PoolDeleteResult =
  | { kind: "done"; removed: string }
  | { kind: "stale"; message: string }
  | { kind: "refused"; code: string; message: string }
  | { kind: "unknown"; message: string };

/** Remove a host pool (§19.6). 409 `invalid_state` names any members or live runs. */
export async function sendDeletePool(
  f: Fetcher,
  name: string,
  expectedRevision: number,
  commandId: string,
): Promise<PoolDeleteResult> {
  let g: Got;
  try {
    g = await f(poolPath(name), { method: "DELETE", body: deletePoolBody(commandId, expectedRevision) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unknown", message: `${why}. It may have gone through: look at ${name} again.` };
  }
  if (g.status === 200 && g.body && typeof g.body === "object") {
    const removed = (g.body as { removed?: string }).removed ?? name;
    return { kind: "done", removed };
  }
  const err = errorOf(g);
  if (err.code === "stale_revision") return { kind: "stale", message: err.message };
  return { kind: "refused", code: err.code, message: err.message };
}

/**
 * Merge live host pools from RunBook's change feed with provider pools from
 * `GET /api/v1/pools` (snapshot omits provider pools until M5, §21.3 item 5).
 */
export function mergePools(feedPools: PoolView[] | undefined, apiPools: PoolView[] | undefined): PoolView[] | undefined {
  if (feedPools === undefined) return apiPools;
  const byName = new Map<string, PoolView>();
  for (const p of apiPools ?? []) {
    if (p.kind === "provider") byName.set(p.name, p);
  }
  for (const p of feedPools) byName.set(p.name, p);
  return [...byName.values()].sort((a, b) => {
    if (a.kind !== b.kind) return a.kind === "host" ? -1 : 1;
    return a.name.localeCompare(b.name);
  });
}

/** Human summary of a provider pool's offer (`src/execution/wire.rs`, §3.13, §24.2). */
export function providerOfferWords(offer: PoolOffer | null | undefined): string {
  if (!offer) return "";
  const parts: string[] = [];
  if (offer.template) parts.push(offer.template);
  if (offer.max != null) parts.push(`max ${offer.max}`);
  if (offer.affinity && offer.affinity !== "none") parts.push(`${offer.affinity} affinity`);
  const slots = offer.capabilities?.limits?.slots;
  if (slots && slots < 4294967295) parts.push(`${slots} slot${slots === 1 ? "" : "s"} per sandbox`);
  const runsOn = workerRunsOn(offer.capabilities);
  if (runsOn) parts.push(runsOn);
  if (offer.capabilities?.tools?.length) parts.push(`tools: ${offer.capabilities.tools.join(", ")}`);
  return parts.join(" · ");
}
