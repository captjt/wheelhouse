/**
 * Docket ids and this hub's fleet identity (src/fleet.rs, docs/fleet.md).
 *
 * An id's shape says whose it is: `X-n`, one capital letter, is a fleet
 * node's docket (`D-12` the MacBook Pro's, `S-3` the Studio's); `ACME-n`,
 * 2 to 10 capitals and digits, is a Teams workspace's shared docket. A hub
 * numbers its own under its prefix, which `/api/state` says (`fleet`).
 */

/** This hub in the fleet, as `/api/state` serves it. Older hubs leave it out. */
export type Fleet = {
  node: string | null;
  prefix: string;
  suffix: string;
};

let own = "D";

/** Keep the hub's prefix once `/api/state` says it. Anything but one capital letter (not F, the fleet log's) is ignored. */
export function setFleet(f?: Partial<Fleet> | null): void {
  if (typeof f?.prefix === "string" && /^[A-EG-Z]$/.test(f.prefix))
    own = f.prefix;
}

/** The prefix this hub numbers its own dockets under: `D`, the Studio's `S`. */
export const ownPrefix = (): string => own;

const ID = /^([A-Z][A-Z0-9]{0,9})-(0|[1-9][0-9]{0,8})$/;

/** A docket id in its one spelling, or null. */
export function parseDocketId(
  id: unknown,
): { prefix: string; n: number } | null {
  if (typeof id !== "string") return null;
  const m = ID.exec(id);
  return m ? { prefix: m[1], n: Number(m[2]) } : null;
}

/** Any fleet node's docket (`D-12`, `S-3`): never a Teams shared docket or a log. */
export function isFleetDocket(id: unknown): boolean {
  const d = parseDocketId(id);
  return !!d && d.prefix.length === 1 && d.n >= 1;
}

/** One of this hub's own dockets: a fleet docket under its prefix. */
export function isOwnDocket(id: unknown, prefix: string = own): boolean {
  const d = parseDocketId(id);
  return !!d && d.prefix.length === 1 && d.prefix === prefix && d.n >= 1;
}

const str = (v: unknown): string => (typeof v === "string" ? v : "");

/**
 * A historical `pen` entry, said plainly (docs/record.md): what was done with the pen,
 * after who did it. `hub` when the fleet log brought it home, not a person.
 * Display only; anything not a string reads as missing.
 */
export function penSaid(data: unknown): { hub: boolean; text: string } {
  const d = (data && typeof data === "object" ? data : {}) as Record<string, unknown>;
  const req = (d.request && typeof d.request === "object" ? d.request : {}) as Record<string, unknown>;
  const to = str(d.to) || "another Mac";
  if (req.how === "reclaim") return { hub: true, text: `brought the pen home to ${to}: the fleet log revoked ${str(req.revoked) || "another Mac"}` };
  const w = (d.work && typeof d.work === "object" ? d.work : null) as Record<string, unknown> | null;
  const work = w ? `, with its work on ${str(w.branch) || "its branch"}${w.snapshot === true ? " and changes not committed" : ""}` : "";
  return { hub: false, text: `${req.how === "ask" ? `asked for the pen on ${to}` : `handed the pen to ${to}`}${work}` };
}

/** A docket's number, for ordering: 12 for `D-12` and `ACME-12`; 0 for anything else. */
export const docketNumber = (id: unknown): number => parseDocketId(id)?.n ?? 0;
