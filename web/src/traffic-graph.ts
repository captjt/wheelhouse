// The Traffic view's graph: agents as nodes that pull toward whoever they
// talk to, and each message as a dot that flies from sender to receiver,
// circles the receiver while it waits for a gap between turns, and drops in
// when it's typed in (a green ring) or given up (a red one).
//
// Drawn imperatively into one <svg>, at the element's real pixel size: a
// frame loop moves a few dozen nodes and dots, which React would re-render
// sixty times a second. Traffic.tsx owns the data and calls `update`,
// `send`, `park` and `settle`. Colours are the app's CSS variables
// (styles/traffic.css), so both themes follow.

import type { Edge, Item } from "./traffic-data";
import { HUB, YOU } from "./traffic-data";

export type GraphNode = {
  key: string;
  name: string;
  /** The line under the name: its docket and state. */
  sub: string;
  /** `claude-code`, `codex`, `agy`, `pi`: the avatar's colour and letter. */
  app: string | null;
  /** Its live state (`working`, `blocked`, …), or null when its pane is gone. */
  state: string | null;
  /** A hover note: what it's doing now. */
  note?: string;
};

type N = GraphNode & { x: number; y: number; vx: number; vy: number; g: SVGGElement | null; parts?: Parts; hw: number; moved?: boolean; goneAt?: number };
type Parts = { body: SVGElement; ring: SVGCircleElement; letter: SVGTextElement; name: SVGTextElement; sub: SVGTextElement; badge: SVGGElement; badgeText: SVGTextElement; tip: SVGTitleElement };
type Packet = { uid: string; from: string; to: string; cls: string; born: number; phase: "travel" | "park" | "land" | "fail"; final: "land" | "fail" | null; settleAt: number; ang: number; x: number; y: number; sx: number; sy: number; t: number; el: SVGCircleElement; done?: boolean };
type Ring = { key: string; cls: string; born: number; el: SVGCircleElement };

const NS = "http://www.w3.org/2000/svg";
/** Dots that circle one node at most; the rest are its badge's count. */
const ORBIT = 8;
const TRAVEL = 1000;
const LAND = 350;
const RING = 700;
/** Dots kept at most: past it, the oldest go first. */
const MAX_PACKETS = 600;
/** A node not shown this long is forgotten (its place with it). */
const FORGET = 10 * 60_000;
/** The layout's resting heat: below it, with nothing moving, the graph stops drawing. */
const COOL = 0.04;

function el<K extends keyof SVGElementTagNameMap>(tag: K, attrs: Record<string, string | number>, parent?: Element): SVGElementTagNameMap[K] {
  const e = document.createElementNS(NS, tag);
  for (const k in attrs) e.setAttribute(k, String(attrs[k]));
  parent?.appendChild(e);
  return e;
}

const letterOf = (n: GraphNode) => {
  if (n.key === YOU) return "You";
  if (n.key === HUB) return "W";
  const a = n.app ?? "";
  return a === "codex" ? "X" : a.startsWith("claude") ? "C" : a === "pi" ? "π" : a ? "A" : "·";
};

export class TrafficGraph {
  private svg: SVGSVGElement;
  private gEdges: SVGGElement;
  private gPackets: SVGGElement;
  private gNodes: SVGGElement;
  private gRings: SVGGElement;
  private nodes = new Map<string, N>();
  private shown: N[] = [];
  private edges: (Edge & { el?: SVGLineElement })[] = [];
  private edgeEls = new Map<string, SVGLineElement>();
  private waiting = new Map<string, number>();
  private packets: Packet[] = [];
  private rings: Ring[] = [];
  private focus: Set<string> | null = null;
  private W = 800;
  private H = 500;
  private narrow = false;
  private alpha = 1;
  private drag: N | null = null;
  private raf = 0;
  private ro: ResizeObserver;

  constructor(
    private host: HTMLElement,
    private opts: { onPick: (key: string | null) => void; reduce: boolean },
  ) {
    this.svg = el("svg", { class: "tg", role: "group", "aria-label": "Agents, and the messages moving between them" }, host);
    this.gEdges = el("g", {}, this.svg);
    this.gPackets = el("g", {}, this.svg);
    this.gNodes = el("g", {}, this.svg);
    this.gRings = el("g", {}, this.svg);
    this.svg.addEventListener("pointerdown", (e) => {
      if (e.target === this.svg) this.opts.onPick(null);
    });
    this.ro = new ResizeObserver(() => this.resize());
    this.ro.observe(host);
    this.resize();
    this.wake();
  }

  /** Draw again: the loop stops itself once nothing moves (`frame`). */
  private wake() {
    if (!this.raf) this.raf = requestAnimationFrame(this.frame);
  }

  destroy() {
    cancelAnimationFrame(this.raf);
    this.ro.disconnect();
    this.svg.remove();
  }

  private resize() {
    const b = this.host.getBoundingClientRect();
    this.W = Math.max(280, b.width);
    this.narrow = this.W < 600;
    this.H = Math.max(240, this.narrow ? this.tallFor(this.shown.length) : b.height);
    this.svg.setAttribute("viewBox", `0 0 ${this.W} ${this.H}`);
    this.alpha = Math.max(this.alpha, 0.6);
    this.wake();
  }

  /**
   * On a phone the graph grows down with its nodes rather than squeezing them,
   * but no taller than most of a phone's screen: the messages are below it.
   */
  private tallFor(n: number) {
    return Math.min(580, Math.max(420, n * 52 + 110));
  }

  /** The nodes to draw, the lines between them, how many wait at each, and which to bring forward. */
  update(nodes: GraphNode[], edges: Edge[], waiting: Map<string, number>, focus: Set<string> | null) {
    const keep = new Set(nodes.map((n) => n.key));
    const at = performance.now();
    for (const n of nodes) {
      const had = this.nodes.get(n.key);
      if (had) Object.assign(had, n, { goneAt: undefined });
      else {
        // New nodes start near whoever they talk to, else on a ring around the middle.
        const near = edges.find((e) => e.a === n.key || e.b === n.key);
        const peer = near ? this.nodes.get(near.a === n.key ? near.b : near.a) : undefined;
        const a = Math.random() * Math.PI * 2;
        const x = peer ? peer.x + Math.cos(a) * 60 : this.W / 2 + Math.cos(a) * this.W * 0.3;
        const y = peer ? peer.y + Math.sin(a) * 60 : this.H / 2 + Math.sin(a) * this.H * 0.3;
        this.nodes.set(n.key, { ...n, x, y, vx: 0, vy: 0, g: null, hw: 40 });
        this.alpha = 1;
      }
    }
    for (const [k, n] of this.nodes) {
      if (keep.has(k)) continue;
      if (n.g) {
        n.g.remove();
        n.g = null;
        n.parts = undefined;
      }
      n.goneAt ??= at;
      if (at - n.goneAt > FORGET) this.nodes.delete(k);
    }
    this.shown = nodes.map((n) => this.nodes.get(n.key)!);
    this.edges = edges.filter((e) => keep.has(e.a) && keep.has(e.b));
    this.waiting = waiting;
    this.focus = focus;
    this.wake();
    if (this.narrow) {
      const h = this.tallFor(this.shown.length);
      if (Math.abs(h - this.H) > 1) {
        this.host.style.height = `${h}px`;
        this.resize();
      }
    } else if (this.host.style.height) this.host.style.height = "";
    this.paintNodes();
  }

  /** Take one's dot away, with no ring: it's gone from view, not delivered. */
  drop(uid: string) {
    for (const p of this.packets) if (p.uid === uid) p.done = true;
    this.wake();
  }

  /**
   * A message just sent: it flies, then circles until `settle`; or, given
   * `settleIn`, it's settled already, and lands (or fails, `how`) that long
   * after it gets there.
   */
  send(it: Item, settleIn: number | null = null, delay = 0, how: "land" | "fail" = "land") {
    const p = this.packet(it, performance.now() + delay);
    if (settleIn !== null) {
      p.final = how;
      p.settleAt = p.born + TRAVEL + settleIn;
    }
  }

  /** One already waiting when the view opened: circling its receiver from the start. */
  park(it: Item) {
    const p = this.packet(it, 0);
    p.phase = "park";
    p.ang = Math.random() * Math.PI * 2;
  }

  /** A waiting one arrived (`land`) or didn't (`fail`). One the graph never saw just rings its receiver. */
  settle(it: Item, how: "land" | "fail") {
    const p = this.packets.find((q) => q.uid === it.uid && !q.final);
    if (p) {
      p.final = how;
      p.settleAt = performance.now();
    } else this.ring(it.to, how);
    this.wake();
  }

  clearPackets() {
    for (const p of this.packets) p.el.remove();
    this.packets = [];
  }

  private packet(it: Item, born: number): Packet {
    const cls = it.from === YOU ? "tg-dot you" : it.from === HUB ? "tg-dot hub" : "tg-dot agent";
    const p: Packet = { uid: it.uid, from: it.from, to: it.to, cls, born, phase: "travel", final: null, settleAt: Infinity, ang: 0, x: -99, y: -99, sx: 0, sy: 0, t: 0, el: el("circle", { r: 5.5, class: cls, cx: -99, cy: -99 }, this.gPackets) };
    if (this.opts.reduce) p.born = Math.min(p.born, performance.now() - TRAVEL);
    this.packets.push(p);
    // A view left open on a busy hub: the oldest dots go, settled ones first.
    while (this.packets.length > MAX_PACKETS) {
      const i = this.packets.findIndex((q) => q.final);
      const [gone] = this.packets.splice(i >= 0 ? i : 0, 1);
      gone.el.remove();
    }
    this.wake();
    return p;
  }

  private ring(key: string, how: "land" | "fail") {
    if (this.opts.reduce) return;
    this.rings.push({ key, cls: how === "fail" ? "tg-ring-out fail" : "tg-ring-out", born: performance.now(), el: el("circle", { class: how === "fail" ? "tg-ring-out fail" : "tg-ring-out" }, this.gRings) });
    this.wake();
  }

  private radius(n: N) {
    return n.key === YOU ? (this.narrow ? 20 : 23) : this.narrow ? 15 : 17;
  }

  private build(n: N) {
    const r = this.radius(n);
    const g = el("g", { class: "tg-node", tabindex: 0, role: "button" }, this.gNodes);
    const you = n.key === YOU;
    const body = you ? el("circle", { r, class: "tg-body you" }, g) : el("rect", { x: -r, y: -r, width: r * 2, height: r * 2, rx: 7, class: "tg-body" }, g);
    const ring = el("circle", { r: r + 5, class: "tg-state", pathLength: 100 }, g);
    const letter = el("text", { class: "tg-letter", "text-anchor": "middle", y: you ? 4.5 : 5 }, g);
    const name = el("text", { class: "tg-name", "text-anchor": "middle", y: r + 19 }, g);
    const sub = el("text", { class: "tg-sub", "text-anchor": "middle", y: r + 34 }, g);
    const badge = el("g", { class: "tg-badge", transform: `translate(${r * 0.95},${-r * 0.95})` }, g);
    el("rect", { x: -11, y: -9, width: 22, height: 18, rx: 9 }, badge);
    const badgeText = el("text", { "text-anchor": "middle", y: 4 }, badge);
    const tip = el("title", {}, g);
    n.g = g;
    n.parts = { body, ring, letter, name, sub, badge, badgeText, tip };
    g.addEventListener("pointerdown", (e) => {
      e.stopPropagation();
      this.drag = n;
      n.moved = false;
      g.setPointerCapture(e.pointerId);
    });
    g.addEventListener("pointermove", (e) => {
      if (this.drag !== n) return;
      const b = this.svg.getBoundingClientRect();
      const x = ((e.clientX - b.left) / b.width) * this.W;
      const y = ((e.clientY - b.top) / b.height) * this.H;
      if (Math.hypot(x - n.x, y - n.y) > 3) n.moved = true;
      n.x = x;
      n.y = y;
      n.vx = n.vy = 0;
      this.alpha = Math.max(this.alpha, 0.3);
      this.wake();
    });
    g.addEventListener("pointerup", () => {
      if (this.drag === n && !n.moved) this.opts.onPick(n.key);
      this.drag = null;
    });
    // A phone's scroll or the system taking the touch: no pick, no stuck drag.
    g.addEventListener("pointercancel", () => {
      this.drag = null;
    });
    g.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        this.opts.onPick(n.key);
      }
    });
  }

  /** What changes only when the data does: names, states, badges. */
  private paintNodes() {
    for (const n of this.shown) {
      if (!n.g) this.build(n);
      const p = n.parts!;
      const app = n.key === YOU ? "you" : n.key === HUB ? "hub" : n.app || "agent";
      p.body.setAttribute("class", `tg-body ${app.replace(/[^a-z-]/g, "")}${n.state === null && n.key !== YOU && n.key !== HUB ? " gone" : ""}`);
      p.letter.textContent = letterOf(n);
      const cap = this.narrow ? 21 : 30;
      const name = n.key === YOU ? "" : n.name.length > cap ? `…${n.name.slice(1 - cap)}` : n.name;
      if (p.name.textContent !== name) p.name.textContent = name;
      p.sub.textContent = this.narrow ? "" : n.sub;
      n.hw = Math.max(this.radius(n) + 6, name.length * 3.7 + 8, this.narrow ? 0 : n.sub.length * 3.3 + 8);
      // No state: its pane is gone. You and Wheelhouse have none to show ("").
      const st = n.state === null ? "gone" : n.state.replace(/[^a-z]/g, "");
      p.ring.setAttribute("class", `tg-state ${st}${st === "working" && !this.opts.reduce ? " spin" : ""}`);
      const w = this.waiting.get(n.key) ?? 0;
      p.badge.style.display = w ? "" : "none";
      p.badgeText.textContent = w > 99 ? "99+" : String(w);
      p.tip.textContent = [n.name, n.note, w ? `${w} waiting for a gap between turns` : ""].filter(Boolean).join("\n");
    }
  }

  private sim() {
    const list = this.shown;
    const cx = this.W / 2;
    const cy = this.H / 2 + 10;
    const a = this.alpha;
    const flat = this.narrow ? 0.25 : 0.45;
    for (const n of list) {
      if (n.key === YOU || n === this.drag) continue;
      n.vx += (cx - n.x) * 0.0022 * a;
      n.vy += (cy - n.y) * 0.0032 * a;
    }
    for (let i = 0; i < list.length; i++)
      for (let j = i + 1; j < list.length; j++) {
        const p = list[i];
        const q = list[j];
        let dx = q.x - p.x;
        let dy = q.y - p.y;
        let d2 = dx * dx * flat + dy * dy;
        if (d2 < 1) {
          dx = Math.random() - 0.5;
          dy = Math.random() - 0.5;
          d2 = 1;
        }
        const d = Math.sqrt(d2);
        const f = Math.min(12, 13000 / d2) * a;
        p.vx -= (dx / d) * f;
        p.vy -= (dy / d) * f;
        q.vx += (dx / d) * f;
        q.vy += (dy / d) * f;
      }
    for (const e of this.edges) {
      const p = this.nodes.get(e.a)!;
      const q = this.nodes.get(e.b)!;
      const dx = q.x - p.x;
      const dy = q.y - p.y;
      const d = Math.hypot(dx, dy) || 1;
      const f = (d - (this.narrow ? 120 : 175)) * 0.012 * Math.min(3, 1 + Math.log(e.n)) * a;
      p.vx += (dx / d) * f;
      p.vy += (dy / d) * f;
      q.vx -= (dx / d) * f;
      q.vy -= (dy / d) * f;
    }
    const top = this.narrow ? 96 : 110;
    const bottom = this.H - (this.narrow ? 40 : 58);
    for (const n of list) {
      if (n.key === YOU) {
        n.x = this.W / 2;
        n.y = this.narrow ? 44 : 52;
        continue;
      }
      if (n === this.drag) continue;
      n.vx *= 0.8;
      n.vy *= 0.8;
      n.x = Math.max(n.hw, Math.min(this.W - n.hw, n.x + n.vx));
      n.y = Math.max(top, Math.min(bottom, n.y + n.vy));
    }
    this.alpha = Math.max(this.alpha * 0.992, COOL);
  }

  private frame = (now: number) => {
    this.raf = 0;
    // Hidden: look again in a second rather than every frame.
    if (document.hidden) {
      window.setTimeout(() => this.wake(), 1000);
      return;
    }
    this.sim();
    const f = this.focus;
    const near = (k: string) => !f || f.has(k);
    // Lines.
    const keep = new Set<string>();
    const fresh = Date.now() - 5 * 60_000;
    for (const e of this.edges) {
      keep.add(e.key);
      let l = this.edgeEls.get(e.key);
      if (!l) {
        l = el("line", { class: "tg-edge" }, this.gEdges);
        this.edgeEls.set(e.key, l);
      }
      const p = this.nodes.get(e.a)!;
      const q = this.nodes.get(e.b)!;
      l.setAttribute("x1", String(p.x));
      l.setAttribute("y1", String(p.y));
      l.setAttribute("x2", String(q.x));
      l.setAttribute("y2", String(q.y));
      l.setAttribute("stroke-width", String(1 + Math.log2(e.n) * 1.3));
      const hot = !!f && f.has(e.a) && f.has(e.b);
      l.setAttribute("class", `tg-edge${hot ? " hot" : f ? " dim" : e.last >= fresh ? " fresh" : ""}`);
    }
    for (const [k, l] of this.edgeEls)
      if (!keep.has(k)) {
        l.remove();
        this.edgeEls.delete(k);
      }
    // Nodes.
    for (const n of this.shown) {
      if (!n.g) continue;
      n.g.setAttribute("transform", `translate(${n.x.toFixed(1)},${n.y.toFixed(1)})`);
      n.g.classList.toggle("dim", !near(n.key));
    }
    // Dots: at most ORBIT circle a node.
    const orbiting = new Map<string, number>();
    for (const p of this.packets) {
      const a = this.nodes.get(p.from);
      const b = this.nodes.get(p.to);
      if (!a?.g || !b?.g || now < p.born) {
        p.el.setAttribute("cx", "-99");
        // Its end isn't drawn: once it's settled it has nowhere to land, so it goes.
        if (p.final && now >= p.settleAt) p.done = true;
        continue;
      }
      const r = this.radius(b) + 11;
      if (p.phase === "travel") {
        const dx = b.x - a.x;
        const dy = b.y - a.y;
        const len = Math.hypot(dx, dy) || 1;
        // A slight bend, so messages each way take their own lane.
        const bend = Math.min(40, len * 0.18);
        const cx = (a.x + b.x) / 2 - (dy / len) * bend;
        const cy = (a.y + b.y) / 2 + (dx / len) * bend;
        const end = Math.max(0.5, 1 - r / len);
        const k = Math.min(1, (now - p.born) / TRAVEL);
        const e = (k < 0.5 ? 2 * k * k : 1 - (-2 * k + 2) ** 2 / 2) * end;
        const u = 1 - e;
        p.x = u * u * a.x + 2 * u * e * cx + e * e * b.x;
        p.y = u * u * a.y + 2 * u * e * cy + e * e * b.y;
        if (k >= 1) {
          p.phase = "park";
          p.ang = Math.atan2(p.y - b.y, p.x - b.x);
        }
      }
      if (p.phase === "park") {
        p.ang += 0.012;
        p.x = b.x + Math.cos(p.ang) * r;
        p.y = b.y + Math.sin(p.ang) * r;
        if (p.final && now >= p.settleAt) {
          p.phase = p.final;
          p.t = now;
          p.sx = p.x;
          p.sy = p.y;
        } else {
          const k = (orbiting.get(p.to) ?? 0) + 1;
          orbiting.set(p.to, k);
          if (k > ORBIT) {
            p.el.setAttribute("cx", "-99");
            continue;
          }
        }
      }
      if (p.phase === "land" || p.phase === "fail") {
        const k = Math.min(1, (now - p.t) / LAND);
        p.x = p.sx + (b.x - p.sx) * k;
        p.y = p.sy + (b.y - p.sy) * k;
        p.el.setAttribute("r", String(5.5 * (1 - k * 0.7)));
        if (p.phase === "fail") p.el.setAttribute("class", `${p.cls} fail`);
        if (k >= 1) {
          p.done = true;
          this.ring(p.to, p.phase);
        }
      }
      p.el.setAttribute("cx", p.x.toFixed(1));
      p.el.setAttribute("cy", p.y.toFixed(1));
      p.el.classList.toggle("dim", !!f && !(f.has(p.from) && f.has(p.to)));
    }
    this.packets = this.packets.filter((p) => {
      if (p.done) p.el.remove();
      return !p.done;
    });
    for (const rg of this.rings) {
      const n = this.nodes.get(rg.key);
      const k = (now - rg.born) / RING;
      if (k >= 1 || !n?.g) {
        rg.el.remove();
        rg.born = -1;
        continue;
      }
      rg.el.setAttribute("cx", String(n.x));
      rg.el.setAttribute("cy", String(n.y));
      rg.el.setAttribute("r", String(this.radius(n) + 5 + k * 18));
      rg.el.setAttribute("opacity", String(1 - k));
    }
    this.rings = this.rings.filter((r) => r.born >= 0);
    // Keep drawing while anything moves: the layout settling, a drag, a dot, a ring.
    if (this.alpha > COOL || this.drag || this.packets.length || this.rings.length) this.wake();
  };
}
