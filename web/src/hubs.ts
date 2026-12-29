/**
 * One app on the phone (fleet phase 8, docs/fleet.md "One app on the
 * phone"). The app loads from one Mac's hub (the phone's origin) and reads
 * each other Mac's hub at that Mac's own address, for that Mac's dockets:
 * lists, docket pages, events, answers, approvals and messages. A hub
 * answers this app from another address only when that address is a fleet
 * member's, exactly (src/fleet/web.rs), so nothing here widens what a page
 * can reach beyond the Macs in the fleet.
 *
 * Each docket is taken from one hub: the one that writes it (it holds its
 * pen, `written_here`), when the app can reach it; otherwise this hub's own
 * copy (a docket the other Mac serves it, read only, greyed as asleep).
 * What's tied to a docket (its asks, agents, messages, attention) comes from
 * the same hub. A request about a docket or a message goes to the hub it
 * came from.
 */

import type { Ask, Attention, Docket, HubAgent, HubState, Msg } from "./api.ts";
import type { FleetReview, PeerPresence } from "./fleet.ts";
import { parseDocketId } from "./fleet.ts";

/** Another Mac as the origin's `presence` says it, with what this app needs. */
export type PeerMac = PeerPresence & {
  /** Its name to show, from its hello. */
  name?: string | null;
  /** Its app's address, when its hello names one its hub answers (fleet phase 8). */
  web?: string | null;
  /** Whether it seals its pushes for the phone. */
  relay?: boolean;
  /** How many open dockets it doesn't serve the origin, as it last said. */
  unserved?: number | null;
};

/** One other Mac's hub as this app reads it. */
export type PeerRead = {
  node: string;
  base: string;
  state: HubState | null;
  /** Its state read lately, without an error since. */
  live: boolean;
};

/** A Mac the app can't show whole, and why, by name. */
export type AwayMac = {
  node: string;
  name: string;
  why: "asleep" | "older" | "unreachable";
  lastHeard?: number | null;
  unserved?: number | null;
};

/** An app address as a hub hands it out: https on a tailnet name, or a stand-in's loopback; nothing else is reached. */
export function webOk(w: unknown): w is string {
  if (typeof w !== "string" || w.length > 200) return false;
  return /^https:\/\/([a-z0-9-]+\.){2,}ts\.net(:[1-9][0-9]{0,4})?$/.test(w) || /^http:\/\/(127\.0\.0\.1|localhost):[1-9][0-9]{0,4}$/.test(w);
}

/** The other Macs the origin's state names. */
export function peerMacs(s: HubState | null | undefined): PeerMac[] {
  return ((s?.presence ?? []) as PeerMac[]).filter((p) => p && typeof p.node === "string");
}

/** Whether this is the phone's one app: loaded from the address the hub says it's at, as the phone's origin. */
export function phoneApp(s: HubState | null | undefined, here: string | undefined = typeof location === "undefined" ? undefined : location.origin): boolean {
  const app = (s?.fleet as { phone_app?: unknown } | undefined)?.phone_app;
  return !!here && webOk(app) && app === here;
}

/**
 * The other Macs this app reads directly: those whose app address it has,
 * and only when this is the phone's one app, loaded from the address the
 * other Macs answer (`fleet.phone_app`). Anywhere else (this Mac's app on
 * loopback, or a Mac that isn't the origin) it reads its own hub only, as
 * before: the others wouldn't answer it.
 */
export function readable(s: HubState | null | undefined, here: string | undefined = typeof location === "undefined" ? undefined : location.origin): { node: string; base: string }[] {
  if (!phoneApp(s, here)) return [];
  return peerMacs(s)
    .filter((p) => webOk(p.web) && p.web !== here)
    .map((p) => ({ node: p.node, base: p.web as string }));
}

// ---- where a request goes ----

let docketBase = new Map<string, string>();
let msgAlias = new Map<number, { base: string; id: number }>();
let peerBases: { node: string; base: string }[] = [];
const peerListeners = new Set<() => void>();

/** The other Macs' addresses the app follows events from. */
export const peers = (): { node: string; base: string }[] => peerBases;

/** Keep the Macs to follow; those listening are told when it changes. */
export function setPeers(list: { node: string; base: string }[]): void {
  const key = (l: { node: string; base: string }[]) => l.map((p) => `${p.node}=${p.base}`).join(" ");
  if (key(list) === key(peerBases)) return;
  peerBases = list;
  peerListeners.forEach((f) => f());
}

export function onPeers(f: () => void): () => void {
  peerListeners.add(f);
  return () => {
    peerListeners.delete(f);
  };
}

/** Where each docket and message came from, as the last merge found. */
export function setRoutes(dockets: Map<string, string>, msgs: Map<number, { base: string; id: number }>): void {
  docketBase = dockets;
  msgAlias = msgs;
}

/**
 * What another Mac's hub answers this app for (method, path), exactly as
 * src/fleet/web.rs's `CROSS` lists it; a test there keeps the two equal.
 * Anything else about a docket (its pen, Linear, calls, checks, PR
 * comments) goes to this hub, as before.
 */
export const CROSS: readonly (readonly [string, string])[] = [
  ["GET", "/api/state"],
  ["GET", "/api/events"],
  ["GET", "/api/dockets/{id}"],
  ["GET", "/api/dockets/{id}/screen"],
  ["GET", "/api/dockets/{id}/terminal/stream"],
  ["GET", "/api/dockets/{id}/subagents"],
  ["GET", "/api/dockets/{id}/record"],
  ["GET", "/api/dockets/{id}/record/{n}"],
  ["GET", "/api/dockets/{id}/picker"],
  ["GET", "/api/dockets/{id}/diff"],
  ["POST", "/api/dockets/{id}/note"],
  ["POST", "/api/dockets/{id}/compose"],
  ["POST", "/api/dockets/{id}/send"],
  ["POST", "/api/dockets/{id}/keys"],
  ["POST", "/api/dockets/{id}/terminal/input"],
  ["POST", "/api/dockets/{id}/approve"],
  ["POST", "/api/dockets/{id}/deny"],
  ["POST", "/api/dockets/{id}/pick"],
  ["POST", "/api/dockets/{id}/standing"],
  ["POST", "/api/dockets/{id}/set"],
  ["POST", "/api/dockets/{id}/hold"],
  ["POST", "/api/dockets/{id}/open"],
  ["POST", "/api/dockets/{id}/intent"],
  ["POST", "/api/dockets/{id}/queue/{n}/cancel"],
  ["POST", "/api/messages/{n}/reply"],
  ["POST", "/api/messages/{n}/done"],
];

/** Whether `method path` (its query aside) is on `CROSS`, segment by segment. */
export function crossOk(method: string, path: string): boolean {
  const segs = path.split(/[?#]/, 1)[0].split("/");
  return CROSS.some(([m, pat]) => {
    if (m !== method) return false;
    const want = pat.split("/");
    return (
      want.length === segs.length &&
      want.every((w, i) => {
        const s = segs[i];
        if (w === "{id}") return parseDocketId(decodeURIComponent(s)) != null;
        if (w === "{n}") return /^[0-9]{1,12}$/.test(s);
        return w === s;
      })
    );
  });
}

/**
 * A request path as it goes: one about a docket or a message to the hub
 * that docket or message came from, at its address, when that hub answers
 * this app for it (`CROSS`); anything else (and a full address already)
 * as it is, to this hub.
 */
export function routed(path: string, method = "GET"): string {
  if (!path.startsWith("/api/")) return path;
  const m = /^\/api\/dockets\/([^/?#]+)(.*)$/.exec(path);
  if (m) {
    const id = decodeURIComponent(m[1]);
    const base = parseDocketId(id) ? docketBase.get(id) : undefined;
    return base && crossOk(method, path) ? `${base}${path}` : path;
  }
  const n = /^\/api\/messages\/(\d+)(\/.*)?$/.exec(path);
  if (n) {
    const a = msgAlias.get(Number(n[1]));
    if (!a) return path;
    const real = `/api/messages/${a.id}${n[2] ?? ""}`;
    // A peer's message is known here only by its alias: off the table, it isn't anywhere.
    return crossOk(method, real) ? `${a.base}${real}` : path;
  }
  return path;
}

/** The hub a docket is read from: its address, or "" for this one. */
export const docketFrom = (id: string): string => docketBase.get(id) ?? "";

// ---- one state from several ----

/** A peer's message to you, numbered apart from this hub's: its hub's number, past any this hub has. */
const ALIAS = 1e12;

/**
 * The origin's state with each other Mac's that the app reads: each docket
 * from one hub (see the top), and what's tied to it from the same hub.
 * Everything else (settings, runtimes, the team, presence) stays the
 * origin's.
 */
// ---- what another hub says, checked ----

const str = (v: unknown): v is string => typeof v === "string";
const optStr = (v: unknown) => v == null || typeof v === "string";

/** A docket as another Mac's hub lists it, in the shape the app shows; else not shown. */
function docketOk(d: unknown): d is Docket {
  const x = d as Partial<Docket> | null;
  return !!x && typeof x === "object" && str(x.id) && parseDocketId(x.id) != null && str(x.title) && str(x.status) && str(x.updated_at) && optStr(x.writer);
}
const askOk = (a: Ask) => !!a && str(a.docket) && str(a.what) && str(a.app) && optStr(a.msg) && optStr(a.title) && optStr(a.kind) && optStr(a.since);
const agentOk = (a: HubAgent) => !!a && str(a.block) && optStr(a.docket) && optStr(a.state) && optStr(a.msg);
const msgOk = (m: Msg) =>
  !!m && str(m.body) && str(m.from) && str(m.status) && optStr(m.subject) && optStr(m.docket) && Array.isArray(m.options) && m.options.every(str);
const attentionOk = (a: Attention) => !!a && optStr(a.docket);

export function mergeStates(
  own: HubState,
  reads: readonly PeerRead[],
): { state: HubState; dockets: Map<string, string>; msgs: Map<number, { base: string; id: number }>; away: AwayMac[] } {
  const live = reads.filter((r) => r.live && r.state);
  const macs = peerMacs(own);
  const prefixOf = new Map(macs.filter((m) => m.prefix).map((m) => [m.node, m.prefix as string]));
  const ownPrefix = own.fleet?.prefix ?? "D";
  // The hubs in order: this one first, so a tie (a team's docket both hold) stays here.
  const srcs: { base: string; node: string | null; prefix: string; s: HubState }[] = [
    { base: "", node: own.fleet?.node ?? null, prefix: ownPrefix, s: own },
    ...live.map((r) => ({ base: r.base, node: r.node, prefix: prefixOf.get(r.node) ?? "", s: r.state as HubState })),
  ];
  const pick = new Map<string, { base: string; d: Docket }>();
  const all = new Map<string, { base: string; prefix: string; d: Docket }[]>();
  // This hub's own word on who writes each docket (its pen), to check another's claim by.
  const ownWriter = new Map((own.dockets ?? []).filter((d) => d && str(d.id)).map((d) => [d.id, d.writer ?? null]));
  for (const src of srcs)
    for (const d of Array.isArray(src.s.dockets) ? src.s.dockets : []) {
      if (src.base === "" ? !d || !str(d.id) : !docketOk(d)) continue;
      // Another Mac lists only its own (its prefix) or one whose pen this hub says it holds.
      if (src.base !== "" && parseDocketId(d.id)?.prefix !== src.prefix && ownWriter.get(d.id) !== src.node) continue;
      const l = all.get(d.id) ?? [];
      l.push({ base: src.base, prefix: src.prefix, d });
      all.set(d.id, l);
    }
  for (const [id, cands] of all) {
    const writer = cands.find((c) => c.d.written_here === true);
    // An older hub doesn't say who writes it: its home, by prefix.
    const home = cands.find((c) => c.d.written_here === undefined && parseDocketId(id)?.prefix === c.prefix);
    const c = writer ?? home ?? cands.find((x) => x.base === "") ?? cands[0];
    pick.set(id, { base: c.base, d: c.d });
  }
  const from = (docket: string | null | undefined, base: string) => !!docket && pick.get(docket)?.base === base;
  const dockets: Docket[] = [];
  const bases = new Map<string, string>();
  for (const [id, p] of pick) {
    dockets.push(p.d);
    if (p.base) bases.set(id, p.base);
  }
  // Newest first, as each hub sends them.
  dockets.sort((a, b) => String(b.updated_at).localeCompare(String(a.updated_at)));
  const asks: Ask[] = [];
  const agents: HubAgent[] = [];
  const attention: Attention[] = [];
  const messages: Msg[] = [];
  const msgs = new Map<number, { base: string; id: number }>();
  const list = <T,>(v: T[] | undefined, own: boolean, ok: (x: T) => boolean): T[] => (Array.isArray(v) ? (own ? v : v.filter(ok)) : []);
  srcs.forEach((src, i) => {
    const mine = src.base === "";
    for (const a of list(src.s.asks, mine, askOk)) if (from(a.docket, src.base)) asks.push(a);
    for (const a of list(src.s.agents, mine, agentOk)) if (a.docket ? from(a.docket, src.base) : mine) agents.push(a);
    for (const a of list(src.s.attention, mine, attentionOk)) if (a.docket ? from(a.docket, src.base) : mine) attention.push(a);
    for (const m of list(src.s.messages, mine, msgOk)) {
      if (m.docket ? !from(m.docket, src.base) : false) continue;
      if (src.base === "") messages.push(m);
      else if (Number.isSafeInteger(m.id) && m.id >= 0 && m.id < ALIAS) {
        const alias = ALIAS * i + m.id;
        msgs.set(alias, { base: src.base, id: m.id });
        messages.push({ ...m, id: alias });
      }
    }
  });
  asks.sort((a, b) => Number(a.what !== "blocked") - Number(b.what !== "blocked"));
  messages.sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)));
  // A Mac read directly: its messages are here already; its reviews that
  // need you are its own review list's (all of them, served or not).
  const direct = new Set(live.map((r) => r.node));
  const items = own.fleet_items ?? { messages: [], reviews: [] };
  const reviews: FleetReview[] = items.reviews.filter((r) => !direct.has(r.node));
  for (const r of live)
    for (const p of Array.isArray(r.state?.review?.prs) ? (r.state?.review?.prs ?? []) : []) {
      const pr = p as { docket?: unknown; key?: unknown; title?: unknown; attention?: unknown; updated_at?: unknown } | null;
      const at = pr?.attention as FleetReview["attention"] | null | undefined;
      const atOk = !!at && typeof at === "object" && optStr(at.kind) && optStr(at.text) && (at.round == null || typeof at.round === "number");
      if (!pr || !atOk || !str(pr.docket) || !parseDocketId(pr.docket) || !optStr(pr.key) || !optStr(pr.title) || !optStr(pr.updated_at)) continue;
      reviews.push({ node: r.node, docket: pr.docket, key: (pr.key as string | null) ?? null, title: (pr.title as string | null) ?? null, attention: at, updated_at: (pr.updated_at as string | null) ?? null });
    }
  const fleetItems = { ...items, messages: items.messages.filter((m) => !direct.has(m.node)), reviews };
  const away: AwayMac[] = macs
    .filter((m) => !direct.has(m.node))
    .map((m) => ({
      node: m.node,
      name: (typeof m.name === "string" && m.name) || m.node,
      // A hub that doesn't say `relay` is an older build; one that does, with no address yet, isn't answering this app.
      why: !m.awake ? ("asleep" as const) : webOk(m.web) || m.relay === true ? ("unreachable" as const) : ("older" as const),
      lastHeard: m.last_heard ?? null,
      unserved: typeof m.unserved === "number" && m.unserved >= 0 ? m.unserved : null,
    }));
  return { state: { ...own, dockets, asks, agents, attention, messages, fleet_items: fleetItems }, dockets: bases, msgs, away };
}

/** "MacBook Pro asleep since 9:12: 4 dockets not shown", said as Recap says a Mac that's missing. */
export function awayWords(m: AwayMac): string {
  const since = m.lastHeard ? ` since ${new Date(m.lastHeard).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}` : "";
  const what =
    m.why === "asleep"
      ? `${m.name} asleep${since}`
      : m.why === "older"
        ? `${m.name} runs an older build of Wheelhouse`
        : `${m.name} isn't answering this app`;
  const n = m.unserved;
  const count = n ? `: ${n} docket${n === 1 ? "" : "s"} not shown` : "";
  return `${what}${count}`;
}

/**
 * What to say of a docket this app can't read because it's kept on another
 * Mac: which Mac, and what would bring it. `null`: it isn't another Mac's,
 * or that Mac answered, so what the hub said stands. `app`: where one app
 * shows every Mac's dockets, when this isn't it. `silent`: the read of it
 * was given up on, before that Mac is known to be away.
 */
export function elsewhereWords(id: string, s: HubState | null | undefined, away: readonly AwayMac[], silent = false, here?: string): { text: string; app: string | null } | null {
  const prefix = parseDocketId(id)?.prefix;
  if (!s || !prefix || prefix === (s.fleet?.prefix ?? "D")) return null;
  const mac = peerMacs(s).find((m) => m.prefix === prefix);
  if (!mac) return null;
  const name = (typeof mac.name === "string" && mac.name) || mac.node;
  const on = `${id} is kept on ${name}`;
  if (!phoneApp(s, here)) {
    const app = (s.fleet as { phone_app?: unknown } | undefined)?.phone_app;
    return { text: `${on}, and this app reads only its own Mac.`, app: webOk(app) ? `${app}/#/d/${encodeURIComponent(id)}` : null };
  }
  const gone = away.find((m) => m.node === mac.node);
  if (gone?.why === "asleep") return { text: `${on}, which is asleep. It opens here when that Mac wakes.`, app: null };
  if (gone || (silent && docketFrom(id))) return { text: `${on}, which isn't answering. It opens here when that Mac does.`, app: null };
  // That Mac has been read: what was said of the docket stands.
  return [...docketBase.values()].includes(mac.web ?? "") ? null : { text: `Asking ${name} for ${id}…`, app: null };
}
