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
  names?: Record<string, unknown>;
  /** The phone's one app's address, when this hub is the phone's origin (fleet phase 8). */
  phone_app?: string | null;
};

let own = "D";
let names = new Map<string, string>();

/** Keep the hub's prefix once `/api/state` says it. Anything but one capital letter (not F, the fleet log's) is ignored. */
export function setFleet(f?: Partial<Fleet> | null): void {
  if (typeof f?.prefix === "string" && /^[A-EG-Z]$/.test(f.prefix))
    own = f.prefix;
  // Each Mac's name to show, as the hub has it: strings only, one line.
  if (f && typeof f.names === "object" && f.names) {
    const next = new Map<string, string>();
    for (const [node, name] of Object.entries(f.names))
      if (typeof name === "string" && name && name.length <= 40 && !/[\u0000-\u001f\u007f]/.test(name)) next.set(node, name);
    names = next;
  }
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

/**
 * The Mac a docket is written on now, when it isn't this one: its pen is
 * there (fleet phase 6, docs/fleet.md). Null when this Mac writes it, or
 * outside a fleet, or from an older hub that doesn't say.
 */
export function penAway(d: { writer?: string | null; written_here?: boolean }): string | null {
  return d.written_here === false && typeof d.writer === "string" && d.writer ? d.writer : null;
}

/**
 * What a message to an agent in `state` does, on docket `d`: it's sent, or
 * queued for the turn's end, or, to an agent at work on another Mac (its
 * pen is there), it waits: that Mac's hub takes one from here only between
 * turns, never queued (Send now still steers an agent that takes it).
 */
export function composeMode(
  state: string | null | undefined,
  d: { writer?: string | null; written_here?: boolean },
): "send" | "queue" | "wait" {
  if (state !== "working" && state !== "starting" && state !== "blocked") return "send";
  return penAway(d) ? "wait" : "queue";
}

/** The box's hint while it waits, for an agent at work on `node`. */
export const waitsWords = (app: string, node: string): string =>
  `${app} is busy on ${macName(node)}: message it when its turn ends`;

/** A node's name to show: the Mac's own name as the hub has it ("MacBook Pro"), else its node id. Display only. */
export const macName = (node: string): string => (node ? (names.get(node) ?? node) : "The other Mac");

const str = (v: unknown): string => (typeof v === "string" ? v : "");

/**
 * A `pen` entry, said plainly (docs/record.md): what was done with the pen,
 * after who did it. `hub` when the fleet log brought it home, not a person.
 * Display only; anything not a string reads as missing.
 */
export function penSaid(data: unknown): { hub: boolean; text: string } {
  const d = (data && typeof data === "object" ? data : {}) as Record<string, unknown>;
  const req = (d.request && typeof d.request === "object" ? d.request : {}) as Record<string, unknown>;
  const to = macName(str(d.to));
  if (req.how === "reclaim") return { hub: true, text: `brought the pen home to ${to}: the fleet log revoked ${macName(str(req.revoked))}` };
  const w = (d.work && typeof d.work === "object" ? d.work : null) as Record<string, unknown> | null;
  const work = w ? `, with its work on ${str(w.branch) || "its branch"}${w.snapshot === true ? " and changes not committed" : ""}` : "";
  return { hub: false, text: `${req.how === "ask" ? `asked for the pen on ${to}` : `handed the pen to ${to}`}${work}` };
}

/** A docket's number, for ordering: 12 for `D-12` and `ACME-12`; 0 for anything else. */
export const docketNumber = (id: unknown): number => parseDocketId(id)?.n ?? 0;

/** Another Mac in the fleet as this hub last heard it (`presence` in /api/state): display only. */
export type PeerPresence = {
  node: string;
  prefix?: string | null;
  awake: boolean;
  last_heard?: number | null;
  asks?: number | null;
};

/** An agent's message to you on another Mac, on a docket it serves this one (`fleet_items` in /api/state). */
export type FleetMessage = {
  node: string;
  entry: string;
  docket: string;
  title?: string | null;
  from: string;
  from_app?: string | null;
  subject?: string | null;
  body: string;
  /** The words were cut to fit: read them whole on that Mac. */
  cut?: boolean;
  options: string[];
  created_at?: string | null;
  /** That Mac isn't heard from: shown greyed, nothing to press. */
  away?: boolean;
  /** Whether that Mac takes this one's answers (`fleet.answer` there): if not, nothing to press. */
  answers?: boolean;
};

/** Whether a peer's message can be answered from here now. */
export const answerableThere = (m: FleetMessage): boolean =>
  !m.away && m.answers !== false;

/** A review on another Mac that needs you: read only here, answered on that Mac. */
export type FleetReview = {
  node: string;
  docket: string;
  key?: string | null;
  title?: string | null;
  attention: {
    kind?: string | null;
    round?: number | null;
    text?: string | null;
  };
  updated_at?: string | null;
  away?: boolean;
};

export type FleetItems = { messages: FleetMessage[]; reviews: FleetReview[] };

/** The Mac a docket is on, when it's another Mac's: by its prefix, from presence. Null for this hub's own and a team's. */
export function nodeOfDocket(
  id: unknown,
  presence?: readonly PeerPresence[] | null,
): string | null {
  const d = parseDocketId(id);
  if (!d || d.prefix.length !== 1 || d.prefix === own) return null;
  return presence?.find((p) => p.prefix === d.prefix)?.node ?? null;
}

/** "Mac Studio asleep" or "waiting on Mac Studio (asleep)": how an item on a Mac that isn't heard from is labelled, by the Mac's name. */
export const asleepBadge = (node?: string | null): string =>
  `${node ? macName(node) : "Other Mac"} asleep`;
export const waitingOn = (node?: string | null): string =>
  `waiting on ${node ? macName(node) : "the other Mac"} (asleep)`;

/** The banner on a docket another Mac writes: "on Mac Studio's pen". */
export const penBanner = (node: string): string => `on ${macName(node)}'s pen`;
/** The button that passes a docket's pen: "Hand to Mac Studio". */
export const handTo = (node: string): string => `Hand to ${macName(node)}`;

/** An Inbox key for another Mac's item: never one of this hub's (`m12`, `rv:…`). */
export const fleetMessageKey = (
  m: Pick<FleetMessage, "node" | "entry">,
): string => `fm:${m.node}:${m.entry}`;
export const fleetReviewKey = (
  r: Pick<FleetReview, "node" | "docket" | "key">,
): string => `fr:${r.node}:${r.docket}:${r.key ?? ""}`;
