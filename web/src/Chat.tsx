import { forwardRef, memo, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { agentLabel, agentOfEntry, appName, entryBlock, get, hasMultiOptions, liveAgents, paneRuntime, post, pressNonce, runtimeOf, runtimeTitle, staleAnswerReason, staleReason, type Docket, type DocketAgent, type EntryView, type Live } from "./api";
import { AppAvatar, IconDown, IconFile, IconSend, IconTerminal, LiveIcon, liveWord } from "./icons";
import { agoLong, stamp, useClock, useHub } from "./live";
import { MessageCard } from "./Messages";
import { commentPlace } from "./diffview";
import { AnswerButtons, StaleChip, usePane } from "./Pane";
import { QuestionPicker } from "./Picker";
import { Prose, isPhone, useToast } from "./ui";
import {
  bindingScreenPath,
  blockWords,
  canSteerRemote,
  isRemoteSuspended,
  isRemoteWaking,
  isUnreachable,
  remoteBlockOf,
  remoteLiveIcon,
  remoteNowWords,
  remoteOptionLabel,
  remotePromptAsk,
  resolveChatTarget,
  sendRemote,
  type RemoteAgent,
} from "./bindings";
import { DeliveryBlock, PromptCard, useRemoteAgentsWithReload, type Block } from "./Remote";
import { fetchV1 } from "./book";

/**
 * Talking to a docket's agent, as a conversation: what you asked, what it
 * answered (as it rendered), what it's doing now, and a box to send it the
 * next thing. While it works, what you send waits and goes in when the turn
 * ends; when it replies to something you sent from here, the reply comes to
 * your phone.
 */

type Item =
  | { t: "you"; seq: number; at: string; text: string; note?: boolean }
  | { t: "agent"; seq: number; at: string; text: string; app: string; who?: string }
  | { t: "ask"; seq: number; at: string; text: string; subject?: string; options: string[]; app: string; who?: string }
  | { t: "chose"; seq: number; at: string; text: string }
  | { t: "sys"; seq: number; at: string; text: string; tone?: string }
  | { t: "file"; seq: number; at: string; e: EntryView }
  | { t: "break"; seq: number; at: string; text: string };

function itemsOf(entries: EntryView[], dk: Docket): Item[] {
  const out: Item[] = [];
  // Each agent's session, by its pane: on a docket with several, one's new session isn't another's.
  const sessions = new Map<string, string>();
  const several = (dk.agents?.length ?? 0) > 1;
  for (const e of entries) {
    const d = e.data || {};
    const a = agentOfEntry(dk, e);
    const agentApp = e.actor.type === "agent" ? String(e.actor.id).split("@")[0] : a?.app || "agent";
    const who = several && a ? agentLabel(a) : undefined;
    switch (e.kind) {
      case "claim": {
        const s = String(d.session || "");
        const b = entryBlock(e) ?? "";
        const was = sessions.get(b);
        if (d.source === "join") out.push({ t: "break", seq: e.seq, at: e.at, text: `${appName(a?.app)}${who ? ` (${who})` : ""} joined` });
        else if (s && s !== was && was) out.push({ t: "break", seq: e.seq, at: e.at, text: `${who ? `${who}: ` : ""}${d.source === "resume" ? "Resumed an earlier session" : d.source === "clear" ? "A new session (/clear)" : "A new session"}` });
        if (s) sessions.set(b, s);
        break;
      }
      case "note":
        // Another Mac's words, or words that may be its: never yours.
        if (d.via === "prompt" && (d.from === "fleet" || d.from === "unsure"))
          out.push({
            t: "sys",
            seq: e.seq,
            at: e.at,
            text: `${d.from === "unsure" ? "Perhaps another Mac's words" : d.delivered ? `${d.node || "Another Mac"}'s message reached the agent` : `From ${d.node || "another Mac"}${d.maybe ? " (it may not have gone in)" : ""}`}:\n${e.body || ""}`,
            tone: "peer",
          });
        else if (d.via === "prompt") out.push({ t: "you", seq: e.seq, at: e.at, text: e.body || "" });
        else if (d.message && e.actor.type === "agent") out.push({ t: "agent", seq: e.seq, at: e.at, text: `${d.subject ? `**${d.subject}**\n\n` : ""}${e.body || ""}`, app: agentApp, who });
        else if (e.actor.type === "person" && d.via === "diff" && d.diff) out.push({ t: "you", seq: e.seq, at: e.at, text: `On \`${commentPlace(d.diff)}\`: ${e.body || ""}`, note: true });
        else if (e.actor.type === "person" && !d.message) out.push({ t: "you", seq: e.seq, at: e.at, text: e.body || "", note: true });
        break;
      case "question":
        out.push({ t: "ask", seq: e.seq, at: e.at, text: e.body || "", subject: d.subject, options: d.options || [], app: agentApp, who });
        break;
      case "decision":
        // One of yours from the composer has a subject, not a question it answers.
        if (d.via === "composer") out.push({ t: "chose", seq: e.seq, at: e.at, text: d.subject ? `${d.subject}: ${d.choice}` : String(d.choice || "") });
        else out.push({ t: "chose", seq: e.seq, at: e.at, text: e.body && e.body !== d.choice ? `${d.choice}: ${e.body}` : String(d.choice || "") });
        break;
      case "turn":
        if (e.body?.trim()) out.push({ t: "agent", seq: e.seq, at: e.at, text: e.body, app: a?.app || "agent", who });
        break;
      case "observed":
        if (d.what === "blocked") out.push({ t: "sys", seq: e.seq, at: e.at, text: `${who ? `${who} w` : "W"}aited on you${d.kind ? ` (${d.kind})` : ""}${e.body ? `: ${e.body}` : ""}`, tone: "blocked" });
        else if (d.what === "error") out.push({ t: "sys", seq: e.seq, at: e.at, text: `${who ? `${who} f` : "F"}ailed${e.body ? `: ${e.body}` : ""}`, tone: "error" });
        break;
      case "approval":
        if (!d.what && !d.kind) break;
        if (d.decision === "answer") {
          out.push({ t: "sys", seq: e.seq, at: e.at, text: `${d.from === "fleet" ? String(d.node || "Another Mac") : "You"} answered${e.body ? `: ${e.body}` : ""}` });
          break;
        }
        const optLabel = typeof d.option_label === "string" && d.option_label.trim() ? ` (${d.option_label.trim()})` : "";
        out.push({ t: "sys", seq: e.seq, at: e.at, text: `${d.from === "fleet" ? String(d.node || "Another Mac") : "You"} ${d.decision === "approve" ? "approved" : "denied"} ${d.kind || "a prompt"}${e.body ? `: ${e.body}` : ""}${optLabel}` });
        break;
      case "artifact":
        out.push({ t: "file", seq: e.seq, at: e.at, e });
        break;
      case "release":
        out.push({ t: "break", seq: e.seq, at: e.at, text: who ? `${who} left: ${d.reason || "released"}` : `The session ended: ${d.reason || "released"}` });
        break;
    }
  }
  return out;
}

/** A long conversation shows its latest this many, past `CHAT_ALL`. */
const CHAT_ALL = 200;
const CHAT_LATEST = 150;

/** Two of the conversation's items that show the same. Items are made again
 * from the entries each render; what they show is what's compared. */
function sameItem(a: { it: Item; onArtifact: (e: EntryView) => void }, b: { it: Item; onArtifact: (e: EntryView) => void }): boolean {
  if (a.onArtifact !== b.onArtifact) return false;
  const x = a.it as Record<string, unknown>;
  const y = b.it as Record<string, unknown>;
  const keys = Object.keys(y);
  if (keys.length !== Object.keys(x).length) return false;
  return keys.every((k) => x[k] === y[k] || (Array.isArray(y[k]) && Array.isArray(x[k]) && JSON.stringify(x[k]) === JSON.stringify(y[k])));
}

/** One item of the conversation: rendered again only when what it shows changed, or with the clock. */
const ChatLine = memo(function ChatLine({ it, onArtifact }: { it: Item; onArtifact: (e: EntryView) => void }) {
  useClock();
  if (it.t === "you")
    return (
      <div className={`chat-you${it.note ? " note" : ""}`} title={stamp(it.at)}>
        {it.note && <div className="chat-label">Your note on the record (not sent)</div>}
        <Fold>
          <Prose text={it.text} />
        </Fold>
      </div>
    );
  if (it.t === "agent" || it.t === "ask")
    return (
      <div className="chat-agent">
        <div className="chat-who">
          <AppAvatar app={it.app} size={18} />
          <strong>{appName(it.app)}</strong>
          {it.who && <span className="chat-role">{it.who}</span>}
          {it.t === "ask" && <span className="muted">asked you{it.subject ? ` · ${it.subject}` : ""}</span>}
          <span className="chat-at" title={stamp(it.at)}>
            {agoLong(it.at)}
          </span>
        </div>
        <Fold>
          <Prose text={it.t === "ask" && it.options.length ? `${it.text}\n\nOptions: ${it.options.join(" · ")}` : it.text} />
        </Fold>
      </div>
    );
  if (it.t === "chose") return <div className="chat-you chose">Chose “{it.text}”</div>;
  if (it.t === "file")
    return (
      <button className="chat-file" onClick={() => onArtifact(it.e)}>
        <IconFile size={15} />
        <span>
          {it.e.body || it.e.data?.name}
          <span className="muted"> · {it.e.data?.url ? "a link" : it.e.data?.name}</span>
        </span>
      </button>
    );
  if (it.t === "break")
    return (
      <div className="chat-break">
        <span>{it.text}</span>
      </div>
    );
  return <div className={`chat-sys tone-${it.tone ?? ""}`}>{it.text}</div>;
}, sameItem);

/** Long replies fold, so the conversation scrolls. */
function Fold({ children }: { children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const [long, setLong] = useState(false);
  const [open, setOpen] = useState(false);
  useLayoutEffect(() => {
    if (ref.current) setLong(ref.current.scrollHeight > 520);
  }, [children]);
  return (
    <div className={`chat-fold${long && !open ? " folded" : ""}`}>
      <div ref={ref}>{children}</div>
      {long && (
        <button className="link chat-more" onClick={() => setOpen((o) => !o)}>
          {open ? "Show less" : "Show all"}
        </button>
      )}
    </div>
  );
}

const elapsed = (since?: string | null) => {
  if (!since) return "";
  const s = Math.max(0, (Date.now() - Date.parse(since)) / 1000);
  return s < 60 ? `${Math.floor(s)}s` : s < 3600 ? `${Math.floor(s / 60)}m` : `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
};

/** What an agent is doing now, at the end of the conversation: one line per live agent. */
function NowLine({ d, a, several, onTerminal }: { d: Docket; a?: DocketAgent; several?: boolean; onTerminal: () => void }) {
  const hub = useHub();
  const app = several && a ? `${appName(a.app)} (${agentLabel(a)})` : appName(a?.app ?? d.agent?.app);
  const l = a ? (a.live ?? null) : d.live;
  const reason = staleReason(hub.state, l);
  const answerWhy = staleAnswerReason(hub.state, l);
  const q = a ? `?block=${encodeURIComponent(a.block)}` : "";
  const [peek, setPeek] = useState(false);
  const [tail, setTail] = useState<string>("");
  const [, tick] = useState(0);
  useEffect(() => {
    if (l?.state !== "working") return;
    const t = window.setInterval(() => tick((n) => n + 1), 1000);
    return () => window.clearInterval(t);
  }, [l?.state]);
  useEffect(() => {
    if (!peek || !l) return;
    let live = true;
    let timer: number | undefined;
    const load = () =>
      get<{ text: string; live: Live | null }>(`/api/dockets/${d.id}/screen${q}`)
        .then((s) => live && setTail(s.text.replace(/\s+$/, "").split("\n").slice(-14).join("\n")))
        .catch(() => {})
        .finally(() => {
          if (live) timer = window.setTimeout(load, 2000);
        });
    load();
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [peek, d.id, q, !!l]);
  if (!l)
    return (
      <div className="chat-now off">
        {d.released ? `The session ended (${d.released}).` : `${app} isn't running in ${paneRuntime(d)}.`} Start it again on the Mac to keep going.
      </div>
    );
  if (l.state === "blocked")
    return (
      <div className="chat-now blocked">
        <div className="chat-now-row">
          <LiveIcon state="blocked" size={16} />
          <div className="chat-now-text">
            <div className="callout-head-row">
              <strong>
                {app} is asking{l.kind ? ` (${l.kind})` : ""}
              </strong>
              <StaleChip live={l} />
            </div>
            <QuestionPicker d={d} live={l} fallback={l.msg && <div className="chat-now-msg">{l.msg}</div>} />
            {answerWhy && <div className="callout-stale-note">{answerWhy}</div>}
          </div>
        </div>
        {hasMultiOptions(l.options) && l.answerable ? (
          <div className="chat-now-opts">
            <AnswerButtons d={d} live={l} />
            <div className="chat-now-actions">
              <button className="btn" disabled={!!reason} title={reason ?? "See the agent's terminal"} onClick={() => !reason && onTerminal()}>
                <IconTerminal size={14} /> Terminal
              </button>
            </div>
          </div>
        ) : (
          <div className="chat-now-actions">
            <AnswerButtons d={d} live={l} />
            <button className="btn" disabled={!!reason} title={reason ?? "See the agent's terminal"} onClick={() => !reason && onTerminal()}>
              <IconTerminal size={14} /> Terminal
            </button>
          </div>
        )}
      </div>
    );
  if (l.state === "error")
    return (
      <div className="chat-now error">
        <LiveIcon state="error" size={16} /> {app} stopped with an error{l.msg ? `: ${l.msg}` : "."}
        <StaleChip live={l} />
        <button className="link" disabled={!!reason} title={reason ?? undefined} onClick={() => !reason && onTerminal()}>
          Look at the terminal
        </button>
      </div>
    );
  if (l.state === "working" || l.state === "starting")
    return (
      <div className="chat-now working">
        <div className="chat-now-row">
          <span className="chat-dots" aria-hidden="true">
            <span />
            <span />
            <span />
          </span>
          <span>
            {app} is {l.state === "starting" ? "starting" : "working"}
            {l.since ? ` · ${elapsed(l.since)}` : ""}
          </span>
          <StaleChip live={l} />
          <span className="spacer" />
          <button className="link" disabled={!!reason} title={reason ?? undefined} onClick={() => !reason && setPeek((p) => !p)}>
            {peek ? "Hide" : "Peek"}
          </button>
        </div>
        {peek && !reason && <pre className="chat-peek">{tail || "…"}</pre>}
      </div>
    );
  if (l.state === "done")
    return (
      <div className="chat-now done">
        <LiveIcon state="done" size={14} />
        <span>{app} finished its turn</span>
      </div>
    );
  return null;
}

/** Remote Fleet v2 agent status line with Peek (screen tail), Terminal, PromptCard, and QuestionPicker. */
function RemoteNowLine({ d, r, onTerminal }: { d: Docket; r: RemoteAgent; onTerminal: () => void }) {
  const unreachable = isUnreachable(r);
  const ask = remotePromptAsk(d.id, r);
  const working = !unreachable && r.ready && (r.liveState === "working" || r.liveState === "starting");
  const blocked = !unreachable && (!!ask || r.liveState === "blocked");
  const errored = !unreachable && r.liveState === "error";
  const idle = !unreachable && r.ready && (r.liveState === "idle" || r.liveState === "done");
  const [peek, setPeek] = useState(false);
  const [tail, setTail] = useState("");
  const [, tick] = useState(0);
  useEffect(() => {
    if (!working) return;
    const t = window.setInterval(() => tick((n) => n + 1), 1000);
    return () => window.clearInterval(t);
  }, [working]);
  useEffect(() => {
    if (!peek || unreachable) return;
    let alive = true;
    let timer: number | undefined;
    const load = () =>
      get<{ text: string }>(bindingScreenPath(r.binding, 120))
        .then((s) => alive && setTail(s.text.replace(/\s+$/, "").split("\n").slice(-14).join("\n")))
        .catch(() => {})
        .finally(() => {
          if (alive) timer = window.setTimeout(load, 2000);
        });
    load();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [peek, r.binding, unreachable]);

  if (blocked) {
    const isQuestion = !ask && (r.prompt?.kind === "question" || r.liveState === "blocked");
    return (
      <div className="chat-now blocked chat-remote">
        <div className="chat-now-row">
          <LiveIcon state="blocked" size={16} />
          <div className="chat-now-text">
            <span>{remoteNowWords(r)}</span>
            {ask && <PromptCard key={`${ask.binding}:${ask.generation}`} p={ask} />}
            {isQuestion && (
              <QuestionPicker
                d={d}
                binding={r.binding}
                fallback={r.prompt?.words && <div className="chat-now-msg">{r.prompt.words}</div>}
              />
            )}
          </div>
        </div>
        <div className="chat-now-actions">
          <button className="btn btn-small" disabled={unreachable} onClick={onTerminal}>
            <IconTerminal size={14} /> Terminal
          </button>
        </div>
      </div>
    );
  }
  if (errored) {
    return (
      <div className="chat-now error chat-remote">
        <LiveIcon state="error" size={16} /> {remoteNowWords(r)}{" "}
        <button className="link" onClick={onTerminal}>
          Look at the terminal
        </button>
      </div>
    );
  }
  if (working) {
    return (
      <div className="chat-now working chat-remote">
        <div className="chat-now-row">
          <span className="chat-dots" aria-hidden="true">
            <span />
            <span />
            <span />
          </span>
          <span>
            {remoteNowWords(r)}
            {r.stateSince ? ` · ${elapsed(r.stateSince)}` : ""}
          </span>
          <span className="spacer" />
          <button className="link" onClick={() => setPeek((p) => !p)}>
            {peek ? "Hide" : "Peek"}
          </button>
          <button className="link" onClick={onTerminal}>
            Terminal
          </button>
        </div>
        {peek && <pre className="chat-peek">{tail || "…"}</pre>}
      </div>
    );
  }
  return (
    <div className="chat-now chat-remote">
      <div className="chat-now-row">
        {(idle || isRemoteWaking(r) || isRemoteSuspended(r)) && <LiveIcon state={remoteLiveIcon(r)} size={14} />}
        <span>{remoteNowWords(r)}</span>
        <span className="spacer" />
        {!unreachable && (
          <button className="link" onClick={onTerminal}>
            Terminal
          </button>
        )}
      </div>
    </div>
  );
}

export const ChatView = forwardRef<
  { focus: () => void },
  {
    d: Docket;
    entries: EntryView[];
    queued: { id: number; body: string; at: string }[];
    reload: () => void;
    onArtifact: (e: EntryView) => void;
  }
>(function ChatView({ d, entries, queued, reload, onArtifact }, ref) {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const items = useMemo(() => itemsOf(entries, d), [entries, d]);
  // Who the box sends to: local agents and remote agents (on other Macs).
  // When more than one agent is live on the docket, the picker lets you choose.
  const live = liveAgents(d);
  const { remote, reload: reloadRemote } = useRemoteAgentsWithReload(d);
  const [toKey, setTo] = useState<string | null>(null);
  const [blocks, setBlocks] = useState<Record<string, Block>>({});
  const [remoteSent, setRemoteSent] = useState<{ id: string; text: string; to: string; state: "delivered" | "unclear" | "resolved" }[]>([]);
  useEffect(() => {
    setTo(null);
    setBlocks({});
    setRemoteSent([]);
  }, [d.id]);
  const resolved = resolveChatTarget(live, remote, toKey);
  const pickedGone = resolved.kind === "gone";
  const target = resolved.kind === "local" ? resolved.agent : undefined;
  const ra = resolved.kind === "remote" ? resolved.agent : undefined;
  const several = live.length + remote.length > 1 || (pickedGone && live.length + remote.length > 0);
  const app = live.length > 1 && target ? `${appName(target.app)} (${agentLabel(target)})` : appName(target?.app ?? d.agent?.app);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState<string[]>([]);
  const scroller = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [below, setBelow] = useState(false);
  const box = useRef<HTMLTextAreaElement>(null);
  useImperativeHandle(ref, () => ({ focus: () => box.current?.focus() }), []);
  const asks = (hub.state?.messages ?? []).filter((m) => m.docket === d.id);
  const tl = resolved.kind === "local" ? (target?.live ?? null) : resolved.kind === "none" ? d.live : null;
  const state = tl?.state;
  const reason = staleReason(hub.state, tl);
  // An agent another Mac's worker drives: typed to by its binding,
  // only when it's ready, never queued, and blocked while a message to it
  // may have gone in (T11).
  const block = ra ? (blocks[ra.binding] ?? remoteBlockOf(ra)) : null;
  const canSend = !pickedGone && ((!!tl && state !== "error" && !reason) || (!tl && !!ra?.ready && !block));
  const pickerValue = resolved.kind === "local" || resolved.kind === "remote" ? resolved.key : "";
  const willQueue = state === "working" || state === "starting" || state === "blocked";

  // What you sent shows at once, until the record has it.
  const pending = sent.filter((t) => !items.some((i) => i.t === "you" && i.text.trim() === t.trim()) && !queued.some((q) => q.body.trim() === t.trim()));

  // Open at the latest; follow new lines unless you've scrolled up.
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    if (stick.current) el.scrollTop = el.scrollHeight;
    else setBelow(true);
  }, [items.length, queued.length, pending.length, state, asks.length]);
  const toBottom = () => {
    const el = scroller.current;
    if (el) el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
    stick.current = true;
    setBelow(false);
  };

  // While it works: Enter queues it for the turn's end; Send now (⌘⇧↩)
  // steers the running turn, for an agent (local or remote) that reads it at its next step.
  const remoteSteerable = !tl && !!ra && canSteerRemote(ra) && !block;
  const showSteer = remoteSteerable || (willQueue && state !== "blocked" && !!tl?.steer);
  const canSteer = remoteSteerable || (showSteer && canSend);
  const send = (steer = false) => {
    const t = text.trim();
    if (!t || busy || !canSend || (steer && !canSteer)) return;
    setBusy(true);
    if (ra && !tl) {
      const to = `${ra.alias} on ${ra.worker}`;
      void sendRemote(fetchV1, d.id, ra, t, pressNonce(), steer).then((r) => {
        setBusy(false);
        stick.current = true;
        if (r.kind === "delivered") {
          setText("");
          setRemoteSent((s) => [...s, { id: r.delivery, text: t, to, state: "delivered" }]);
          toast(steer ? `Steered ${to}: reads it at its next step` : `Typed into ${to}`);
          reload();
        } else if (r.kind === "refused") toast(r.words, "error");
        else {
          // It may be in the pane: never typed again from the box.
          if (r.kind === "unclear") {
            setText("");
            setRemoteSent((s) => [...s, { id: r.delivery, text: t, to, state: "unclear" }]);
          }
          setBlocks((prev) => ({
            ...prev,
            [r.binding]: { binding: r.binding, delivery: r.delivery, alias: ra.alias, worker: ra.worker, words: blockWords(r) },
          }));
          reloadRemote();
        }
      });
      return;
    }
    post<{ ok: boolean; queued?: number; steered?: boolean }>(`/api/dockets/${d.id}/send`, { text: t, queue: true, steer, block: target?.block, nonce: pressNonce() }).then(
      (r) => {
        setBusy(false);
        setText("");
        setSent((s) => [...s, t]);
        stick.current = true;
        if (r.steered) toast(`Sent: ${app} reads it at its next step`);
        else if (r.queued) toast(queued.length ? `Queued with ${queued.length} more: they go in together when ${app}'s turn ends` : `Queued: it goes in when ${app}'s turn ends`);
        reload();
        hub.reload();
      },
      (e: Error) => {
        setBusy(false);
        toast(e.message, "error");
      },
    );
  };
  const unqueue = (id: number) =>
    post(`/api/dockets/${d.id}/queue/${id}/cancel`).then(
      () => (toast("Taken back"), reload()),
      (e: Error) => toast(e.message, "error"),
    );

  // A long conversation shows its latest; the rest are a tap away.
  const [earlier, setEarlier] = useState(false);
  const grew = useRef(0);
  const shown = earlier || items.length <= CHAT_ALL ? items : items.slice(-CHAT_LATEST);
  const showEarlier = () => {
    grew.current = scroller.current?.scrollHeight ?? 0;
    setEarlier(true);
  };
  // Where you were stays put as the earlier ones go in above it.
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!earlier || !el || !grew.current) return;
    el.scrollTop += el.scrollHeight - grew.current;
    grew.current = 0;
  }, [earlier]);
  let lastAt = 0;
  const rows: ReactNode[] = [];
  if (shown.length < items.length)
    rows.push(
      <button key="earlier" className="btn btn-small btn-ghost chat-earlier" onClick={showEarlier}>
        Show {items.length - shown.length} earlier
      </button>,
    );
  for (const it of shown) {
    const at = Date.parse(it.at);
    if (lastAt && at - lastAt > 25 * 60 * 1000) rows.push(<div key={`t${it.seq}`} className="chat-time">{stamp(it.at)}</div>);
    lastAt = at;
    rows.push(<ChatLine key={it.seq} it={it} onArtifact={onArtifact} />);
  }

  return (
    <div className="chat">
      <div
        ref={scroller}
        className="chat-scroll"
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 60;
          if (stick.current) setBelow(false);
        }}
      >
        {rows.length === 0 && <div className="chat-empty">Nothing said yet. Send {app} something to start.</div>}
        {rows}
        {asks.map((m) => (
          <div key={m.id} className="chat-ask-card">
            <MessageCard m={m} />
          </div>
        ))}
        {queued.map((q) => (
          <div key={`q${q.id}`} className="chat-you queued">
            <Prose text={q.body} />
            <div className="chat-queued">
              Queued · {queued.length > 1 ? "they go in together when the turn ends" : "goes in when the turn ends"} ·{" "}
              <button className="link" onClick={() => unqueue(q.id)}>
                Take back
              </button>
            </div>
          </div>
        ))}
        {pending.map((t, i) => (
          <div key={`p${i}`} className="chat-you sending">
            <Prose text={t} />
          </div>
        ))}
        {remoteSent
          .filter((x) => !items.some((i) => i.t === "you" && i.text.trim() === x.text.trim()))
          .map((x) => (
            <div key={`r${x.id}`} className={`chat-you${x.state === "unclear" ? " sending" : ""}`}>
              <Prose text={x.text} />
              <div className="chat-queued">{x.state === "delivered" ? `Typed into ${x.to}` : x.state === "resolved" ? `Resolved · ${x.to}` : `May have gone in · ${x.to}: look at its pane`}</div>
            </div>
          ))}
        {live.length > 0 || remote.length > 0 ? (
          <>
            {live.map((a) => (
              <NowLine key={a.block} d={d} a={a} several={several} onTerminal={() => pane.view(d.id, a.block)} />
            ))}
            {remote.map((r) => (
              <RemoteNowLine key={r.binding} d={d} r={r} onTerminal={() => pane.view(d.id, r.binding)} />
            ))}
          </>
        ) : (
          <NowLine d={d} onTerminal={() => pane.view(d.id)} />
        )}
      </div>
      {below && (
        <button className="chat-jump" onClick={toBottom} aria-label="Go to the latest">
          <IconDown size={16} />
        </button>
      )}
      {reason && <div className="chat-stale-bar">{reason}</div>}
      {pickedGone && (
        <div className="chat-stale-bar" role="status">
          The agent you picked left. {live.length + remote.length > 0 ? "Pick another agent below to keep going." : "No other agent is running on this docket."}
        </div>
      )}
      {block && (
        <DeliveryBlock
          key={`${block.binding}:${block.delivery ?? "unnamed"}`}
          b={block}
          onClear={(words) => {
            toast(words);
            setRemoteSent((s) => s.map((x) => (x.id === block.delivery ? { ...x, state: "resolved" } : x)));
            setBlocks((prev) => {
              const next = { ...prev };
              delete next[block.binding];
              return next;
            });
            reloadRemote();
          }}
        />
      )}
      <div className={`chat-compose${several || showSteer ? " has-bar" : ""}`}>
        {(several || showSteer) && (
          <div className="chat-compose-bar">
            {several && (
              <select className="chat-to" value={pickerValue} onChange={(e) => setTo(e.target.value)} aria-label="Send to" title="Which agent this goes to">
                {pickedGone && (
                  <option value="" disabled>
                    That agent left: pick who to message
                  </option>
                )}
                {live.map((a) => (
                  <option key={`local:${a.block}`} value={`local:${a.block}`}>
                    {agentLabel(a)} · {appName(a.app)} · {runtimeTitle(runtimeOf(a.block))}
                  </option>
                ))}
                {remote.map((r) => (
                  <option key={`remote:${r.binding}`} value={`remote:${r.binding}`}>
                    {remoteOptionLabel(r)}
                  </option>
                ))}
              </select>
            )}
            {showSteer && (
              <>
                <span className="muted small">{remoteSteerable ? "Send now steers it mid-turn" : "Enter queues"}</span>
                <span className="spacer" />
                <button
                  className="chat-steer"
                  disabled={!text.trim() || busy || !canSteer}
                  onClick={() => send(true)}
                  title={reason ?? `Send now: ${ra ? ra.alias : app} reads it at its next step, without waiting for the turn to end (⌘⇧↩)`}
                >
                  Send now
                </button>
              </>
            )}
          </div>
        )}
        <div className="chat-compose-row">
          <textarea
            ref={box}
            value={text}
            rows={1}
            placeholder={
              pickedGone
                ? "Pick an agent above to send…"
                : !tl
                  ? ra
                    ? block
                      ? "Resolve the message above to type more"
                      : ra.ready
                        ? isRemoteSuspended(ra)
                          ? `Message ${ra.alias} to wake sandbox on ${ra.worker}…`
                          : isRemoteWaking(ra)
                            ? `Message ${ra.alias} (delivers when sandbox wakes)…`
                            : several
                              ? `Message ${ra.alias} on ${ra.worker}…`
                              : `Message the agent on ${ra.worker}…`
                        : (ra.why ?? `${app} isn't running`)
                    : `${app} isn't running`
                  : state === "error"
                    ? `${app} stopped with an error`
                    : willQueue
                      ? `Queue for ${app}…`
                      : state === "done"
                        ? `Reply to ${app}…`
                        : `Message ${app}…`
            }
            disabled={!canSend}
            onChange={(e) => {
              setText(e.target.value);
              const el = e.target;
              el.style.height = "auto";
              el.style.height = `${Math.min(el.scrollHeight, 160)}px`;
            }}
            onKeyDown={(e) => {
              // A keyboard: Enter sends (queues, while it works), Shift+Enter is a
              // new line, ⌘⇧↩ sends now (steers). A phone: the buttons send.
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && e.shiftKey) {
                e.preventDefault();
                send(true);
              } else if (e.key === "Enter" && ((e.metaKey || e.ctrlKey) || (!e.shiftKey && !isPhone() && !e.nativeEvent.isComposing))) {
                e.preventDefault();
                send();
              }
            }}
          />
          <button className="chat-send" disabled={!text.trim() || busy || !canSend} onClick={() => send()} aria-label={willQueue ? "Queue it" : "Send"} title={reason ?? (willQueue ? `Queue it: it goes in when ${app}'s turn ends (↩)` : `Send to ${app}`)}>
            <IconSend size={18} />
          </button>
        </div>
      </div>
      {state && <span className="chat-state-sr">{liveWord(state)}</span>}
    </div>
  );
});
