import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  agentLabel,
  appName,
  liveAgents,
  post,
  quick,
  runtimeTitle,
  staleAnswerReason,
  staleReason,
  type Ask,
  type Attention,
  type Docket,
  type Live,
  type Msg,
  type ReviewPr,
  type RuntimeName,
  wordlessAsk,
} from "./api";
import { atName, composeToast, type ComposeResult } from "./compose";
import { AttentionIcon } from "./Verify";
import { attentionKey, attentionShown, fleetAttentionTarget, m4AttentionTarget } from "./evidence";
import {
  ReviewActions,
  RiskChip,
  VerdictChip,
  draftLine,
  schedulePostReview,
  waitsWhy,
} from "./Reviews";
import {
  FleetMessageCard,
  MessageCard,
  msgFrom,
  msgTitle,
  scheduleDiscardMessage,
} from "./Messages";
import {
  asleepBadge,
  macName,
  fleetMessageKey,
  fleetReviewKey,
  answerableThere,
  nodeOfDocket,
  waitingOn,
  type FleetItems,
  type FleetMessage,
  type FleetReview,
} from "./fleet";
import { DocketScreen } from "./Docket";
import {
  AppAvatar,
  IconActive,
  IconCheck,
  IconDisplay,
  IconExternal,
  IconInbox,
  IconPR,
  IconX,
  LiveIcon,
  TitleText,
} from "./icons";
import { isAnswerableKind, remotePromptKey } from "./keymap";
import { ago, go, lastList, store, useHub } from "./live";
import {
  InlineMd,
  Kbd,
  Sheet,
  useKeys,
  useMenu,
  usePhone,
  useToast,
  type MenuItem,
} from "./ui";
import { rowMenu, swipeEnd } from "./views";
import { DisplayMenu } from "./Display";
import { LargeTitle, SwipeRow, type SwipeAction } from "./mobile";
import { AwayMacs } from "./Away";
import { RunDetail } from "./RunViews";
import { EffectDetail } from "./EffectViews";
import { effectActionView } from "./effects";
import type { EffectAction } from "./runs";
import { PromptCard } from "./Remote";
import { promptOf, remotePromptFromAsk, type PromptAsk } from "./bindings";
import { docketFrom } from "./hubs";
import { quarantinedPlace, type Action } from "./runs";
import { NodeChip, StaleChip, usePane } from "./Pane";
import { QuestionPicker } from "./Picker";
import {
  UNDO_MS,
  cancelDelayedAction,
  filterInboxItems,
  formatSnoozeLeft,
  groupInboxByDocket,
  inboxFacets,
  isDiscardOption,
  isReviseOption,
  partitionSnoozed,
  scheduleDelayedAction,
  snoozeItem,
  snoozeUntil,
  tomorrowMorningMs,
  unsnoozeItem,
  usePendingActions,
  useSnoozes,
  type InboxFilter,
} from "./undo";

/** `live`: the agent an item is about, on a docket that may have several; `who` names it beside the others. */
export type Item = {
  d: Docket;
  kind: "blocked" | "error" | "done" | "message" | "review";
  line: string;
  at?: string | null;
  m?: Msg;
  p?: ReviewPr;
  /** An agent's message to you on another Mac. */
  fm?: FleetMessage;
  /** A review on another Mac that needs you: read only here. */
  fr?: FleetReview;
  /** A Fleet v2 remote binding's answerable permission prompt (`POST /api/v1/bindings/{b}/answer`). */
  rp?: PromptAsk;
  /** Raw remote prompt attention item when unanswerable/unreachable or on another hub. */
  rpAtt?: Attention;
  /** Worker label for a Fleet v2 remote item (`on mbp`). */
  worker?: string | null;
  key: string;
  live?: Live | null;
  who?: string;
};

const ATTENTION: Record<string, string> = {
  ready: "Ready to post",
  blocked: "Blocked",
  "start-failed": "Didn't start",
  stalled: "Stalled",
  "pane-closed": "Pane closed",
  error: "Failed",
};

const denyActionKey = (key: string) => `deny:${key}`;
const fileMessageActionKey = (id: number) => `file:m:${id}`;

/** What needs you, newest worry first: waiting on you, failed, then agents
 * that finished a turn and wait for your next word. */
const placeholder = (id: string, title: string, at: string): Docket =>
  ({
    id,
    title,
    title_source: "person",
    status: "in_progress",
    protocol: "none",
    prompts: 0,
    turns: 0,
    notes: 0,
    created_at: at,
    updated_at: at,
    entries: 0,
    head: "",
    short_head: "",
    live: null,
    quick: false,
  }) as Docket;

export function inboxItems(
  dockets: Docket[],
  messages: Msg[] = [],
  prs: ReviewPr[] = [],
  fleet?: FleetItems | null,
  attention: Attention[] = [],
  asks: Ask[] = [],
): Item[] {
  const items: Item[] = [];
  const byId = new Map(dockets.map((d) => [d.id, d]));
  const seenRemote = new Set<string>();
  // Fleet v2 remote prompts (from `attention` kind="prompt" and `asks` remote=true) live directly
  // in primary `orderedItems` alongside local asks so shortcuts, filters, grouping, and swipes match.
  const pushRemotePrompt = (
    key: string,
    docketId: string,
    title: string,
    worker: string,
    line: string,
    at: string | null | undefined,
    rp: PromptAsk | null,
    rpAtt: Attention | undefined,
    opts: { binding?: string | null; run?: string | null; alias?: string | null; generation?: number | null; kind?: string | null; unreachable?: boolean; app?: string | null },
  ) => {
    if (seenRemote.has(key)) return;
    seenRemote.add(key);
    const d = byId.get(docketId) || placeholder(docketId, title || docketId, at || "");
    const rl = opts.binding ? d.remote_agents?.find((r) => r.binding === opts.binding) : d.remote_live;
    const app = opts.app || rl?.app || d.agent?.app || "claude-code";
    const kind = opts.kind ?? rp?.prompt.kind ?? rl?.prompt?.kind ?? "permission";
    const unreachable = !!opts.unreachable || !!rl?.unreachable;
    const answerable = !!rp && !unreachable && !docketFrom(docketId);
    const pickable = !unreachable && !answerable && kind === "question" && !!(opts.binding || rl?.binding);
    const live: Item["live"] = {
      block: opts.binding || rl?.binding || "",
      runtime: "rex",
      host: `worker:${worker}`,
      record: rp?.prompt.record ?? rl?.prompt?.record ?? null,
      answerable,
      short: answerable && (rp?.prompt.words ? rp.prompt.words.split("\n").length <= 4 : true),
      pickable,
      stale: false,
      away: unreachable,
      app,
      state: "blocked",
      kind,
      msg: rp?.prompt.words ?? line,
      since: at ?? null,
      rex_session: worker,
      pane: opts.alias || rl?.alias || docketId,
      remote: true,
      worker,
      binding: opts.binding || rl?.binding,
      run: opts.run || rp?.run || rl?.run,
      alias: opts.alias || rp?.alias || rl?.alias,
      generation: opts.generation ?? rp?.generation ?? rl?.generation ?? 1,
      unreachable,
    };
    items.push({
      d,
      kind: "blocked",
      line,
      at: at ?? null,
      rp: answerable ? rp ?? undefined : undefined,
      rpAtt,
      worker,
      key,
      live,
      who: opts.alias ? `${opts.alias} on ${worker}` : `on ${worker}`,
    });
  };
  for (const a of attention) {
    if (a.kind !== "prompt") continue;
    const docketId = a.docket || a.alias?.split("/")[0] || a.title || "remote";
    const rp = docketFrom(docketId) ? null : promptOf(a);
    const worker = a.worker || rp?.worker || "worker";
    const line = rp?.prompt.words?.trim() || a.prompt?.words?.trim() || a.text || "Waiting on a prompt";
    pushRemotePrompt(remotePromptKey(a), docketId, a.title, worker, line, a.at ?? rp?.at, rp, a, {
      binding: a.binding ?? rp?.binding,
      run: a.run ?? rp?.run,
      alias: a.alias ?? rp?.alias,
      generation: a.generation ?? rp?.generation,
      kind: a.prompt?.kind ?? rp?.prompt.kind,
      unreachable: !!a.away || (Array.isArray(a.actions) && a.actions.length === 0 && !rp),
    });
  }
  for (const ask of asks) {
    if (!ask.remote || ask.what !== "blocked") continue;
    const d = byId.get(ask.docket);
    const rp = docketFrom(ask.docket) ? null : remotePromptFromAsk(ask, d);
    const worker = ask.worker || "worker";
    const line = ask.msg?.trim() || rp?.prompt.words?.trim() || `${appName(ask.app)} needs you`;
    pushRemotePrompt(remotePromptKey(ask), ask.docket, ask.title || ask.docket, worker, line, ask.updated_at ?? ask.since, rp, undefined, {
      binding: ask.binding,
      run: ask.run,
      alias: ask.alias,
      generation: ask.generation,
      kind: ask.kind,
      unreachable: !!ask.unreachable,
      app: ask.app,
    });
  }
  // The other Macs': read only (a review), or answered through their hub (a message).
  for (const r of fleet?.reviews ?? []) {
    const d =
      byId.get(r.docket) ||
      placeholder(
        r.docket,
        `Review ${r.key ?? r.docket}${r.title ? `: ${r.title}` : ""}`,
        r.updated_at || "",
      );
    const kind = r.attention.kind
      ? (ATTENTION[r.attention.kind] ?? "Needs you")
      : "Needs you";
    const round = r.attention.round ? ` (round ${r.attention.round})` : "";
    items.push({
      d,
      kind: "review",
      fr: r,
      line: `${kind}${round}: ${r.attention.text || r.title || ""} · answer on ${macName(r.node)}`,
      at: r.updated_at,
      key: fleetReviewKey(r),
    });
  }
  for (const m of fleet?.messages ?? []) {
    const d =
      byId.get(m.docket) ||
      placeholder(
        m.docket,
        m.title || m.subject || m.docket,
        m.created_at || "",
      );
    items.push({
      d,
      kind: "message",
      fm: m,
      line: `${m.from_app ? appName(m.from_app) : m.from} on ${macName(m.node)}: ${m.subject || firstLine(m.body)}`,
      at: m.created_at,
      key: fleetMessageKey(m),
    });
  }
  for (const p of prs) {
    if (!p.attention) continue;
    const d =
      (p.docket && byId.get(p.docket)) ||
      placeholder(
        p.key,
        `Review ${p.key}${p.title ? `: ${p.title}` : ""}`,
        p.updated_at || "",
      );
    const why = waitsWhy(p);
    const what =
      p.attention.kind === "ready"
        ? [draftLine(p) ?? p.attention.text, why && `waits for you: ${why}`]
            .filter(Boolean)
            .join(" · ")
        : p.attention.text;
    items.push({
      d,
      kind: "review",
      p,
      line: `${ATTENTION[p.attention.kind] ?? "Needs you"} (round ${p.attention.round}): ${what}`,
      at: p.updated_at,
      key: `rv:${p.full_key}`,
    });
  }
  for (const m of messages) {
    const d =
      (m.docket && byId.get(m.docket)) ||
      ({
        id: m.docket || `#${m.id}`,
        title: msgTitle(m),
        title_source: "person",
        status: "in_progress",
        protocol: "none",
        prompts: 0,
        turns: 0,
        notes: 0,
        created_at: m.created_at,
        updated_at: m.created_at,
        entries: 0,
        head: "",
        short_head: "",
        live: null,
        quick: false,
      } as Docket);
    items.push({
      d,
      kind: "message",
      m,
      line: `${msgFrom(m)}: ${msgTitle(m)}`,
      at: m.created_at,
      key: `m${m.id}`,
    });
  }
  for (const d of dockets) {
    const s = d.live?.state;
    // A turn finished, or a failure, on a docket you've closed isn't your
    // move; an agent waiting on a prompt still is.
    const open = d.status === "todo" || d.status === "in_progress";
    // Each agent that's asking or failed is its own item: on a docket with several, by name.
    const live = liveAgents(d);
    const several = live.length > 1;
    let asked = false;
    for (const a of live.length ? live : []) {
      const l = a.live!;
      const who = several ? agentLabel(a) : undefined;
      const key = several ? `${d.id}:${a.block}` : d.id;
      if (l.state === "blocked")
        items.push({
          d,
          kind: "blocked",
          line:
            l.msg?.trim() ||
            wordlessAsk(l, a.app) ||
            `${appName(a.app)} needs you`,
          at: l.since,
          key,
          live: l,
          who,
        });
      else if (l.state === "error" && open)
        items.push({
          d,
          kind: "error",
          line: l.msg || "Failed",
          at: l.since,
          key,
          live: l,
          who,
        });
      else continue;
      asked = true;
    }
    if (asked || (live.length && s !== "done")) continue;
    if (!live.length && s === "blocked")
      items.push({
        d,
        kind: "blocked",
        line: d.live?.msg || `${appName(d.agent?.app)} needs you`,
        at: d.live?.since,
        key: d.id,
      });
    else if (!live.length && s === "error" && open)
      items.push({
        d,
        kind: "error",
        line: d.live?.msg || "Failed",
        at: d.live?.since,
        key: d.id,
      });
    else if (s === "done" && open)
      items.push({
        d,
        kind: "done",
        line: firstLine(d.last_turn) || "Finished its turn",
        at: d.live?.since || d.updated_at,
        key: d.id,
      });
  }
  const rank = { blocked: 0, review: 1, message: 2, error: 3, done: 4 };
  return items.sort(
    (a, b) =>
      rank[a.kind] - rank[b.kind] || (b.at || "").localeCompare(a.at || ""),
  );
}

/** A quarantined run's three actions (as `wh attention` lists them): Inspect shows it as `wh run show` does. */
const QUARANTINED_ACTIONS: { label: string; action?: Action }[] = [
  { label: "Inspect" },
  { label: "Retry", action: "retry" },
  { label: "Mark lost", action: "mark_lost" },
];

/** An attention item's key in the list: quarantined runs, workers and fleet checks stay distinct. */
const attKey = (a: Pick<Attention, "docket" | "title" | "kind" | "run" | "worker" | "check" | "subject" | "text">) => `at:${attentionKey(a)}`;

function firstLine(s?: string) {
  return s
    ?.split("\n")
    .map((l) =>
      l
        .replace(/^[#>*\-\s]+/, "")
        .replace(/\*\*/g, "")
        .trim(),
    )
    .find(Boolean);
}

/** Handle used after `@` when quick-replying to a docket's lead agent. */
function leadHandleOf(d: Docket): string {
  const lead = liveAgents(d)[0];
  if (lead) return atName(lead);
  const a = d.agent;
  if (a)
    return (a.pane.trim() || (a.app === "claude-code" ? "claude" : a.app))
      .split(/\s+/)
      .join("-")
      .toLowerCase();
  return "claude";
}

/** Approve (immediate) and Deny (5-second undo) right inside an Inbox row. */
function InboxAnswerButtons({
  itemKey,
  d,
  live,
  onDeny,
}: {
  itemKey: string;
  d: Docket;
  live?: Live | null;
  onDeny: () => void;
}) {
  const hub = useHub();
  const pending = usePendingActions();
  const [busy, setBusy] = useState<"approve" | "deny" | null>(null);
  const l = live ?? d.live;
  if (!l?.answerable) return null;
  const reason = staleReason(hub.state, l);
  const denyKey = denyActionKey(itemKey);
  const denyPending = pending.has(denyKey);
  return (
    <span className="btn-pair answer">
      <button
        type="button"
        className="btn btn-small btn-approve"
        disabled={!!busy || !!reason || denyPending}
        title={reason ?? `Approve: ${l.msg ?? ""}`}
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
          if (busy || reason || denyPending) return;
          setBusy("approve");
          void hub.answer(d, true, l).finally(() => setBusy(null));
        }}
      >
        {busy === "approve" ? "Approving…" : "Approve"}
      </button>
      <button
        type="button"
        className={`btn btn-small${denyPending ? " btn-undo-pending" : ""}`}
        disabled={!denyPending && (!!busy || !!reason)}
        title={
          denyPending ? "Cancel deny" : (reason ?? "Deny prompt (5s undo)")
        }
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
          if (!denyPending && (busy || reason)) return;
          onDeny();
        }}
      >
        {denyPending ? "Denying… Undo" : busy === "deny" ? "Denying…" : "Deny"}
      </button>
    </span>
  );
}

/** Inline quick-reply box on a finished-turn (`done`) Inbox row. */
function QuickReply({
  d,
  open,
  focusSeq,
  onOpen,
  onClose,
}: {
  d: Docket;
  open: boolean;
  focusSeq: number;
  onOpen: () => void;
  onClose: () => void;
}) {
  const hub = useHub();
  const toast = useToast();
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const ref = useRef<HTMLTextAreaElement>(null);
  const lead = liveAgents(d)[0];
  const reason = staleReason(hub.state, lead?.live ?? d.live);
  const handle = leadHandleOf(d);
  const who = lead ? agentLabel(lead) : appName(d.agent?.app);

  useEffect(() => {
    if (open) window.setTimeout(() => ref.current?.focus(), 0);
  }, [open, focusSeq]);

  const send = () => {
    const trimmed = text.trim();
    if (!trimmed || busy || reason) return;
    const payload = /^@\S/.test(trimmed) ? trimmed : `@${handle} ${trimmed}`;
    setBusy(true);
    post<ComposeResult>(`/api/dockets/${encodeURIComponent(d.id)}/compose`, {
      text: payload,
    })
      .then((r) => {
        const said = composeToast(r);
        toast(
          said ? said.text : `Sent to ${who}`,
          said?.error ? "error" : undefined,
        );
        setText("");
        onClose();
        hub.reload();
      })
      .catch((e: Error) => toast(e.message, "error"))
      .finally(() => setBusy(false));
  };

  if (!open) {
    return (
      <span className="inbox-actions">
        <button
          type="button"
          className="btn btn-small"
          disabled={!!reason}
          title={reason ?? `Reply to ${who} (r)`}
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
            onOpen();
          }}
        >
          Reply
        </button>
      </span>
    );
  }

  return (
    <div
      className="inbox-quick-reply"
      onClick={(e) => {
        e.preventDefault();
        e.stopPropagation();
      }}
    >
      <textarea
        ref={ref}
        rows={2}
        value={text}
        disabled={busy || !!reason}
        placeholder={reason ?? `Reply to ${who} (@${handle})…`}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          e.stopPropagation();
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
            e.preventDefault();
            send();
          } else if (e.key === "Escape") {
            e.preventDefault();
            onClose();
          }
        }}
      />
      <div className="inbox-quick-reply-bar">
        <button
          type="button"
          className="btn btn-small btn-primary"
          disabled={!text.trim() || busy || !!reason}
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
            send();
          }}
        >
          {busy ? "Sending…" : "Send"} <Kbd>⌘↩</Kbd>
        </button>
        <button
          type="button"
          className="btn btn-small btn-ghost"
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
            onClose();
          }}
        >
          Cancel
        </button>
      </div>
    </div>
  );
}

/** Detail view for a docketless review (used in phone sheet and desktop split-detail). */
function DocketlessReviewDetail({ p }: { p: ReviewPr }) {
  const why = waitsWhy(p);
  return (
    <div className="inbox-sheet-review">
      <div className="inbox-sheet-review-head">
        <IconPR size={15} />
        <strong>{p.key}</strong>
        <span className="muted">round {p.round || 1}</span>
        {p.author && <span className="muted">· by {p.author}</span>}
        <span className="spacer" />
        {p.url && (
          <a
            className="btn btn-small btn-ghost"
            href={p.url}
            target="_blank"
            rel="noreferrer"
          >
            PR <IconExternal size={11} />
          </a>
        )}
      </div>
      {p.title && <div className="inbox-sheet-review-title">{p.title}</div>}
      <div className="inbox-sheet-review-meta">
        <VerdictChip v={p.state === "reviewing" ? null : p.verdict} />
        <RiskChip level={p.merge_risk ?? p.draft?.merge_risk} />
      </div>
      {p.attention && (
        <div className="inbox-sheet-review-box">
          <strong>{ATTENTION[p.attention.kind] ?? "Needs you"}</strong>
          {draftLine(p) && <div className="rv-draft-line">{draftLine(p)}</div>}
          {p.draft?.verdict && (
            <div className="rv-draft-verdict">{p.draft.verdict}</div>
          )}
          {why && <div className="rv-draft-why">Waits for you: {why}</div>}
          {!p.draft && p.attention.text && (
            <div className="muted">{p.attention.text}</div>
          )}
        </div>
      )}
      <div className="inbox-sheet-review-actions">
        <ReviewActions p={p} />
      </div>
    </div>
  );
}

export function InboxView() {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const menu = useMenu();
  const phone = usePhone();
  const snoozes = useSnoozes();
  const pending = usePendingActions();

  const allItems = useMemo(
    () =>
      inboxItems(
        hub.state?.dockets ?? [],
        hub.state?.messages ?? [],
        hub.state?.review?.prs ?? [],
        hub.state?.fleet_items,
        hub.state?.attention ?? [],
        hub.state?.asks ?? [],
      ),
    [hub.state],
  );
  const { visible: activeItems, snoozed: snoozedItems } = useMemo(
    () => partitionSnoozed(allItems, snoozes),
    [allItems, snoozes],
  );

  const [groupBy, setGroupBy] = useState<"priority" | "docket">(
    () => store<"priority" | "docket">("inbox-group", "priority")[0],
  );
  const [filter, setFilter] = useState<InboxFilter>({});
  const [showSnoozed, setShowSnoozed] = useState(false);
  const [sel, setSel] = useState<string | null>(null);
  const [expandedPrompts, setExpandedPrompts] = useState<Set<string>>(
    () => new Set(),
  );
  const [replyKey, setReplyKey] = useState<string | null>(null);
  const [replySeq, setReplySeq] = useState(0);
  const [reviseTrigger, setReviseTrigger] = useState<{
    id: number;
    choice: string;
    seq: number;
  } | null>(null);
  const [msgReplyTrigger, setMsgReplyTrigger] = useState<{
    id: number;
    seq: number;
  } | null>(null);
  const [sheetKey, setSheetKey] = useState<string | null>(null);
  // A quarantined run's Inspect, Retry or Mark lost: its detail, over the Inbox.
  const [runAsk, setRunAsk] = useState<{ id: string; action?: Action } | null>(null);
  // An M4 effect attention item's Inspect / Resolve / Look again / Retry / Authorize modal.
  const [effectAsk, setEffectAsk] = useState<{ id: string; action?: EffectAction } | null>(null);
  const [filterSheetOpen, setFilterSheetOpen] = useState(false);

  const changeGroupBy = (g: "priority" | "docket") => {
    setGroupBy(g);
    store<"priority" | "docket">("inbox-group", "priority")[1](g);
  };

  const facets = useMemo(() => inboxFacets(activeItems), [activeItems]);
  const activeFilterCount =
    (filter.repo ? 1 : 0) + (filter.session ? 1 : 0) + (filter.runtime ? 1 : 0);
  const hasFilter = activeFilterCount > 0;

  // Clear any stale filter value if no active items match it anymore.
  useEffect(() => {
    if (filter.repo && !facets.repos.includes(filter.repo))
      setFilter((f) => ({ ...f, repo: null }));
    if (filter.session && !facets.sessions.includes(filter.session))
      setFilter((f) => ({ ...f, session: null }));
    if (filter.runtime && !facets.runtimes.includes(filter.runtime))
      setFilter((f) => ({ ...f, runtime: null }));
  }, [facets, filter.repo, filter.session, filter.runtime]);

  const filteredItems = useMemo(
    () => filterInboxItems(activeItems, filter),
    [activeItems, filter],
  );
  const docketGroups = useMemo(
    () => (groupBy === "docket" ? groupInboxByDocket(filteredItems) : []),
    [groupBy, filteredItems],
  );
  const orderedItems = useMemo(
    () =>
      groupBy === "docket"
        ? docketGroups.flatMap((g) => g.items)
        : filteredItems,
    [groupBy, docketGroups, filteredItems],
  );

  // Not asks, but worth a look: held, failing, quiet, closed on your word.
  // Remote prompts (`kind === "prompt"`) now live directly in primary `orderedItems`.
  const att = useMemo(
    () =>
      attentionShown(
        hub.state?.attention,
        allItems.map((i) => ({ docket: i.d.id, kind: i.kind })),
      ).filter((a) => a.kind !== "prompt"),
    [hub.state, allItems],
  );

  const others = att;

  const selAtt = att.find((a) => attKey(a) === sel);
  const current = selAtt
    ? undefined
    : (orderedItems.find((i) => i.key === sel) ?? orderedItems[0]);
  const shownAtt = selAtt ?? (current ? undefined : att[0]);
  const currentKey = current?.key ?? (shownAtt ? attKey(shownAtt) : undefined);
  const currentId = current?.d.id ?? shownAtt?.docket ?? undefined;
  const keys = [...orderedItems.map((i) => i.key), ...att.map(attKey)];

  // Keep phone docketless sheet synced with live state.
  const sheetItem = useMemo(
    () =>
      sheetKey ? (allItems.find((i) => i.key === sheetKey) ?? null) : null,
    [sheetKey, allItems],
  );
  useEffect(() => {
    if (sheetKey && !sheetItem) setSheetKey(null);
  }, [sheetKey, sheetItem]);

  const scheduleDenyItem = useCallback(
    (it: Item) => {
      const l = it.live ?? it.d.live;
      if (!l?.answerable || l.stale) return;
      const key = denyActionKey(it.key);
      if (cancelDelayedAction(key)) {
        toast("Cancelled deny");
        return;
      }
      const handle = scheduleDelayedAction({
        key,
        delayMs: UNDO_MS,
        onCommit: () => {
          void hub.answer(it.d, false, it.live);
        },
      });
      toast("Denying prompt in 5s…", undefined, {
        label: "Undo",
        run: () => {
          if (handle.cancel()) toast("Cancelled deny");
        },
      });
    },
    [hub, toast],
  );

  const scheduleFileMessage = useCallback(
    (m: Msg) => {
      const key = fileMessageActionKey(m.id);
      if (cancelDelayedAction(key)) {
        toast("Cancelled filing message");
        return;
      }
      const handle = scheduleDelayedAction({
        key,
        delayMs: UNDO_MS,
        onCommit: () => {
          void hub.fileMessage(m.id);
        },
      });
      toast("Filing message in 5s…", undefined, {
        label: "Undo",
        run: () => {
          if (handle.cancel()) toast("Cancelled filing message");
        },
      });
    },
    [hub, toast],
  );

  const doSnooze = useCallback(
    (key: string, minutes = 30, label?: string) => {
      if (minutes === -1) {
        snoozeUntil(key, tomorrowMorningMs());
      } else {
        snoozeItem(key, minutes);
      }
      const desc =
        label ??
        (minutes === -1
          ? "until tomorrow morning"
          : minutes >= 60
            ? `for ${Math.round(minutes / 60)}h`
            : `for ${minutes}m`);
      toast(`Snoozed ${desc}`, undefined, {
        label: "Undo",
        run: () => {
          unsnoozeItem(key);
          toast("Snooze undone");
        },
      });
    },
    [toast],
  );

  const itemContextMenu = (it: Item): MenuItem[] => {
    const base: MenuItem[] = it.d.entries ? rowMenu(it.d, hub, pane) : [];
    const snoozeEntries: MenuItem[] = [
      {
        key: "snooze-30m",
        label: "Snooze 30m",
        hint: "S",
        onPick: () => doSnooze(it.key, 30),
      },
      {
        key: "snooze-2h",
        label: "Snooze 2h",
        onPick: () => doSnooze(it.key, 120, "for 2h"),
      },
      {
        key: "snooze-tmrw",
        label: "Snooze until tomorrow",
        onPick: () => doSnooze(it.key, -1, "until tomorrow morning"),
      },
    ];
    return [...base, ...snoozeEntries];
  };

  // On a phone each kind swipes to what it's waiting for: a message files,
  // a prompt approves or denies (5s undo on deny), a docket's turn or failure closes,
  // and every row can swipe left to snooze (or long-press for more snooze choices).
  const swipes = (
    it: Item,
  ): { leading: SwipeAction[]; trailing: SwipeAction[]; full: boolean } => {
    const snoozeAct: SwipeAction = {
      key: "snooze",
      label: "Snooze",
      icon: <IconActive size={18} />,
      tone: "status",
      run: () => doSnooze(it.key, 30),
    };
    if (it.kind === "message" && it.m) {
      const m = it.m;
      return {
        leading: [],
        trailing: [
          {
            key: "file",
            label: "File",
            icon: <IconCheck size={18} />,
            tone: "done",
            run: () => scheduleFileMessage(m),
          },
          snoozeAct,
        ],
        full: false,
      };
    }
    if (it.kind === "review" || it.fm)
      return { leading: [], trailing: [snoozeAct], full: false };
    const live = it.live ?? it.d.live;
    const leading: SwipeAction[] =
      it.kind === "blocked" && live?.answerable && !live.stale
        ? [
            {
              key: "approve",
              label: "Approve",
              icon: <IconCheck size={18} />,
              tone: "approve",
              run: () => void hub.answer(it.d, true, it.live),
            },
            {
              key: "deny",
              label: "Deny",
              icon: <IconX size={18} />,
              tone: "deny",
              run: () => scheduleDenyItem(it),
            },
          ]
        : [];
    const end = it.d.entries ? swipeEnd(it.d, hub).slice(0, 1) : [];
    return { leading, trailing: [...end, snoozeAct], full: false };
  };

  useEffect(() => {
    lastList.path = "/inbox";
    lastList.title = "Inbox";
    lastList.ids = [
      ...new Set([
        ...orderedItems.map((i) => i.d.id),
        ...att.flatMap((a) => (a.docket ? [a.docket] : [])),
      ]),
    ];
  }, [orderedItems, att]);

  const move = (delta: number) => {
    if (!keys.length) return;
    const i = Math.max(0, keys.indexOf(currentKey ?? ""));
    const next = keys[Math.max(0, Math.min(keys.length - 1, i + delta))];
    setSel(next);
    document
      .querySelector(`[data-inbox="${CSS.escape(next)}"]`)
      ?.scrollIntoView({ block: "nearest" });
  };

  useKeys({
    j: () => move(1),
    ArrowDown: () => move(1),
    k: () => move(-1),
    ArrowUp: () => move(-1),
    Enter: () => {
      if (current && !current.d.entries) setSheetKey(current.key);
      else if (currentId) go(`/d/${currentId}`);
    },
    o: () => {
      const l = current?.live ?? current?.d.live;
      if (!currentId || !current?.d.entries || l?.stale || l?.away) return;
      if (l && "remote" in l && l.remote) pane.view(currentId, l.binding || l.block);
      else pane.act(currentId, current?.live?.block);
    },
    e: () => {
      if (current?.kind === "message" && current.m) {
        scheduleFileMessage(current.m);
      } else if (current?.fm || current?.fr) {
        // The other Mac's: nothing to close from here.
      } else if (current && current.d.entries) {
        void hub.setStatus(current.d.id, "done", current.d.status);
      } else if (shownAtt?.docket) {
        const d = hub.byId.get(shownAtt.docket);
        void hub.setStatus(shownAtt.docket, "done", d?.status);
      }
    },
    a: () => {
      const l = current?.live ?? current?.d.live;
      if (
        current &&
        current.kind === "blocked" &&
        l?.answerable &&
        !l.stale &&
        !l.away
      )
        void hub.answer(current.d, true, current.live);
    },
    // `x` denies with 5-second undo (`d` MUST NEVER deny in Inbox).
    x: () => {
      const l = current?.live ?? current?.d.live;
      if (
        current &&
        current.kind === "blocked" &&
        l?.answerable &&
        !l.stale &&
        !l.away
      )
        scheduleDenyItem(current);
    },
    r: () => {
      if (current?.kind === "done") {
        setReplyKey(current.key);
        setReplySeq((n) => n + 1);
      } else if (current?.m) {
        const detailBox = document.querySelector<HTMLTextAreaElement>(
          ".split-detail .msg-reply textarea",
        );
        if (detailBox && detailBox.offsetParent !== null) detailBox.focus();
        else setMsgReplyTrigger({ id: current.m.id, seq: Date.now() });
      } else {
        const box = document.querySelector<HTMLTextAreaElement>(
          ".split-detail .chat-compose textarea, .split-detail .composer textarea, .split-detail .msg-reply textarea",
        );
        box?.focus();
      }
    },
    p: () => {
      const p = current?.p;
      if (p && p.state === "reviewing" && p.phase === "awaiting") {
        schedulePostReview(p, p.draft?.digest, hub, toast);
      }
    },
    s: () => {
      if (current) doSnooze(current.key, 30);
    },
    ...Object.fromEntries(
      [1, 2, 3, 4, 5, 6].map((n) => [
        String(n),
        () => {
          if (
            current?.fm &&
            answerableThere(current.fm) &&
            current.fm.options[n - 1] !== undefined
          ) {
            void hub.replyThere(current.fm, "", current.fm.options[n - 1]);
          } else if (current?.m && current.m.options[n - 1] !== undefined) {
            const choice = current.m.options[n - 1];
            if (isReviseOption(choice)) {
              setReviseTrigger({ id: current.m.id, choice, seq: Date.now() });
            } else if (isDiscardOption(choice)) {
              scheduleDiscardMessage(hub, toast, current.m, "", choice);
            } else {
              void hub.replyTo(current.m.id, "", choice);
            }
          } else if (
            current?.kind === "blocked" &&
            (current.live ?? current.d.live)?.pickable
          ) {
            window.dispatchEvent(
              new CustomEvent("wh:inbox-pick", {
                detail: { key: current.key, n },
              }),
            );
          }
        },
      ]),
    ),
  });

  // Single canonical count: answerable asks (permissions, questions, messages,
  // review gates, and Fleet v2 remote prompts) match the Inbox badge everywhere;
  // failures are shown separately.
  const counts = {
    waiting: activeItems.filter((i) => isAnswerableKind(i.kind)).length,
    error: activeItems.filter((i) => i.kind === "error").length,
  };

  const togglePromptExpanded = (key: string) => {
    setExpandedPrompts((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const renderItem = (it: Item) => {
    const l = it.live ?? it.d.live;
    const isPickable = it.kind === "blocked" && !!l?.pickable;
    const isLongPrompt =
      it.kind === "blocked" && !isPickable && !!l?.answerable && !quick(l);
    const isShortPrompt = it.kind === "blocked" && !isPickable && quick(l);
    const promptExpanded = expandedPrompts.has(it.key);
    const staleNote = phone ? staleAnswerReason(hub.state, l) : null;
    const filingPending = it.m
      ? pending.has(fileMessageActionKey(it.m.id))
      : false;

    const el = (
      <a
        key={it.key}
        data-inbox={it.key}
        className={`inbox-item${currentKey === it.key ? " sel" : ""} kind-${it.kind}`}
        href={it.d.entries ? `#/d/${it.d.id}` : "#/inbox"}
        onClick={(e) => {
          e.preventDefault();
          // A phone has no room for the detail beside the list: open the docket,
          // or for docketless messages/reviews open an in-app detail sheet (F4.4).
          if (window.matchMedia("(max-width: 760px)").matches) {
            if (it.d.entries) go(`/d/${it.d.id}`);
            else setSheetKey(it.key);
          } else {
            setSel(it.key);
          }
        }}
        onDoubleClick={() =>
          it.d.entries ? go(`/d/${it.d.id}`) : setSheetKey(it.key)
        }
        onContextMenu={(e) => {
          e.preventDefault();
          menu.open({ x: e.clientX, y: e.clientY }, itemContextMenu(it));
        }}
      >
        <span className="inbox-avatar">
          {it.p || it.fr ? (
            <span className="inbox-pr">
              <IconPR size={14} />
            </span>
          ) : (
            <AppAvatar app={it.live?.app ?? it.d.agent?.app} size={22} />
          )}
          <span className="inbox-badge">
            <LiveIcon
              state={
                it.kind === "message" || it.kind === "review"
                  ? "blocked"
                  : it.kind
              }
              size={11}
            />
          </span>
        </span>
        <span className="inbox-main">
          <span className="inbox-top">
            <span className="inbox-title">
              <TitleText d={it.d} />
            </span>
            <NodeChip
              node={
                it.fm?.node ??
                it.fr?.node ??
                (it.worker ? undefined : nodeOfDocket(it.d.id, hub.state?.presence))
              }
            />
            {it.worker && (
              <span className="node-chip" title={`Running on ${it.worker}`}>
                on {it.worker}
              </span>
            )}
            {(it.fm?.away || it.fr?.away) && (
              <span className="stale-chip">
                {asleepBadge(it.fm?.node ?? it.fr?.node)}
              </span>
            )}
            {/* Another Mac's message or review is about itself, not its docket's pane. */}
            {!it.fm && !it.fr && <StaleChip live={l} />}
            <span className="inbox-age">{ago(it.at)}</span>
            {!phone && (
              <button
                type="button"
                className="inbox-snooze-btn"
                title="Snooze 30m (s)"
                onClick={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  doSnooze(it.key, 30);
                }}
              >
                Snooze
              </button>
            )}
          </span>
          <span className="inbox-line">
            <span className="row-id">{it.d.id}</span>
            {it.who && <span className="inbox-who">{it.who} · </span>}
            {it.kind === "blocked"
              ? l?.kind
                ? `${l.kind}: `
                : "Needs you: "
              : it.kind === "error"
                ? "Failed: "
                : ""}
            <InlineMd text={it.line} links={false} />
          </span>
          {it.fm && (
            <span className="inbox-actions inbox-msg-wrap">
              <FleetMessageCard m={it.fm} compact />
            </span>
          )}
          {it.fr && (
            <span className="inbox-stale-note">
              Read only here: answer it on {macName(it.fr.node)}
              {it.fr.away ? `, ${waitingOn(it.fr.node)}` : ""}.
            </span>
          )}
          {it.p?.attention?.kind === "ready" && (
            <span className="inbox-actions">
              <ReviewActions p={it.p} small />
            </span>
          )}
          {it.m && (
            <span className="inbox-actions inbox-msg-wrap">
              <MessageCard
                m={it.m}
                compact
                reviseChoice={
                  reviseTrigger?.id === it.m.id ? reviseTrigger.choice : null
                }
                reviseSeq={
                  reviseTrigger?.id === it.m.id ? reviseTrigger.seq : undefined
                }
                replySeq={
                  msgReplyTrigger?.id === it.m.id
                    ? msgReplyTrigger.seq
                    : undefined
                }
                onReviseClose={() => setReviseTrigger(null)}
              />
              {it.m.options.length === 0 && (
                <span className="inbox-msg-inline-bar">
                  <button
                    type="button"
                    className="btn btn-small"
                    onClick={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      setMsgReplyTrigger({ id: it.m!.id, seq: Date.now() });
                    }}
                  >
                    Reply
                  </button>
                  {filingPending && (
                    <button
                      type="button"
                      className="btn btn-small btn-undo-pending"
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        scheduleFileMessage(it.m!);
                      }}
                    >
                      Filing… Undo
                    </button>
                  )}
                </span>
              )}
            </span>
          )}
          {it.rp ? (
            <PromptCard key={`${it.rp.binding}:${it.rp.generation}`} p={it.rp} row />
          ) : it.rpAtt && it.d.id && docketFrom(it.d.id) ? (
            <span className="inbox-stale-note att-run-there">
              It's on {macName(it.rpAtt.node ?? nodeOfDocket(it.d.id, hub.state?.presence) ?? "")}: answer it there.
            </span>
          ) : isPickable ? (
            <span className="inbox-actions inbox-picker-wrap">
              <QuestionPicker
                d={it.d}
                live={it.live}
                binding={it.live?.remote ? it.live.binding || it.live.block : undefined}
                compact
                itemKey={it.key}
                fallback={
                  l?.answerable ? (
                    <InboxAnswerButtons
                      itemKey={it.key}
                      d={it.d}
                      live={it.live}
                      onDeny={() => scheduleDenyItem(it)}
                    />
                  ) : null
                }
              />
            </span>
          ) : null}
          {!it.rp && isLongPrompt && (
            <div className="inbox-long-prompt">
              {l?.msg && (
                <>
                  <div
                    className={`inbox-prompt-preview${promptExpanded ? " expanded" : ""}`}
                  >
                    {l.msg}
                  </div>
                  <button
                    type="button"
                    className="inbox-prompt-toggle"
                    onClick={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      togglePromptExpanded(it.key);
                    }}
                  >
                    {promptExpanded ? "Show less" : "Show full"}
                  </button>
                </>
              )}
              <span className="inbox-actions">
                <InboxAnswerButtons
                  itemKey={it.key}
                  d={it.d}
                  live={it.live}
                  onDeny={() => scheduleDenyItem(it)}
                />
              </span>
              {staleNote && (
                <span className="inbox-stale-note">{staleNote}</span>
              )}
            </div>
          )}
          {it.kind === "blocked" &&
            !isPickable &&
            !l?.answerable &&
            l?.answer_on &&
            !l.away && (
              <span className="inbox-stale-note">
                Answer it on {macName(l.answer_on)}: there's nothing here to check its
                words against.
              </span>
            )}
          {!it.rp && isShortPrompt && (
            <>
              <span className="inbox-actions">
                <InboxAnswerButtons
                  itemKey={it.key}
                  d={it.d}
                  live={it.live}
                  onDeny={() => scheduleDenyItem(it)}
                />
              </span>
              {staleNote && (
                <span className="inbox-stale-note">{staleNote}</span>
              )}
            </>
          )}
          {it.kind === "done" && (
            <QuickReply
              d={it.d}
              open={replyKey === it.key}
              focusSeq={replySeq}
              onOpen={() => {
                setReplyKey(it.key);
                setReplySeq((n) => n + 1);
              }}
              onClose={() =>
                setReplyKey((cur) => (cur === it.key ? null : cur))
              }
            />
          )}
        </span>
      </a>
    );

    if (!phone) return el;
    const sw = swipes(it);
    return (
      <SwipeRow
        key={it.key}
        leading={sw.leading}
        trailing={sw.trailing}
        fullTrailing={sw.full}
        onLongPress={() =>
          menu.open(new DOMRect(), itemContextMenu(it), it.d.id)
        }
      >
        {el}
      </SwipeRow>
    );
  };

  const showToolbar = activeItems.length > 0 || snoozedItems.length > 0;
  // One attention item's row: its icon, its words, and what settles it here.
  const attRow = (a: Attention) => {
    const k = attKey(a);
    const d = a.docket ? hub.byId.get(a.docket) : undefined;
    const fleetTarget = fleetAttentionTarget(a);
    const m4Target = m4AttentionTarget(a);
    const fallbackHref = fleetTarget?.href ?? m4Target?.href ?? a.href ?? "/reviews";
    return (
      <a
        key={k}
        data-inbox={k}
        className={`inbox-item att-item att-kind-${a.kind}${currentKey === k ? " sel" : ""}`}
        href={a.docket ? `#/d/${a.docket}` : `#${fallbackHref}`}
        onClick={(e) => {
          e.preventDefault();
          if (!a.docket) return go(fallbackHref);
          if (
            window.matchMedia("(max-width: 760px)").matches ||
            !d
          )
            go(`/d/${a.docket}`);
          else setSel(k);
        }}
        onDoubleClick={() => a.docket && go(`/d/${a.docket}`)}
        onContextMenu={(e) => {
          if (!d) return;
          e.preventDefault();
          menu.open(
            { x: e.clientX, y: e.clientY },
            rowMenu(d, hub, pane),
          );
        }}
      >
        <span className="inbox-avatar att-avatar">
          <AttentionIcon kind={a.kind} size={14} />
        </span>
        <span className="inbox-main">
          <span className="inbox-top">
            <span className="inbox-title">
              {d ? <TitleText d={d} /> : a.title}
            </span>
            <NodeChip
              node={
                a.node ??
                nodeOfDocket(a.docket, hub.state?.presence)
              }
            />
            {a.away && (
              <span className="stale-chip">
                {asleepBadge(a.node)}
              </span>
            )}
            <span className="inbox-age">{ago(a.at)}</span>
          </span>
          <span className="inbox-line">
            {a.docket && (
              <span className="row-id">{a.docket}</span>
            )}
            <InlineMd text={a.text} links={false} />
          </span>
          {a.kind === "quarantined" &&
            a.run &&
            (() => {
              // Another Mac's run (fleet phase 8) isn't on this hub: say where it is.
              const place = quarantinedPlace(
                a,
                a.docket ? docketFrom(a.docket) : "",
                macName(a.node ?? nodeOfDocket(a.docket, hub.state?.presence) ?? ""),
              );
              if (!place.here)
                return (
                  <span className="inbox-stale-note att-run-there">
                    {place.words}
                  </span>
                );
              return (
                <span className="inbox-actions att-run-actions">
                  {QUARANTINED_ACTIONS.map((x) => (
                    <button
                      key={x.label}
                      type="button"
                      className={`btn btn-small${x.action === "retry" ? " btn-primary" : ""}`}
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        setRunAsk({ id: a.run!, action: x.action });
                      }}
                    >
                      {x.label}
                    </button>
                  ))}
                </span>
              );
            })()}
            {a.kind === "prompt" &&
              (() => {
                // Another Mac's docket (fleet phase 8): its binding isn't this hub's to answer.
                if (a.docket && docketFrom(a.docket))
                  return (
                    <span className="inbox-stale-note att-run-there">
                      It's on {macName(a.node ?? nodeOfDocket(a.docket, hub.state?.presence) ?? "")}: answer it there.
                    </span>
                  );
                if (Array.isArray(a.actions) && a.actions.length === 0) return null;
                const p = promptOf(a);
                if (!p) return <span className="inbox-stale-note att-run-there">Wheelhouse can't tell which prompt this is: answer it in Rex.</span>;
                return <PromptCard key={`${p.binding}:${p.generation}`} p={p} row />;
              })()}
            {fleetTarget && (
              <span className="inbox-actions att-run-actions">
                <button
                  type="button"
                  className="btn btn-small btn-primary"
                  onClick={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    go(fleetTarget.href);
                  }}
                >
                  {fleetTarget.primaryLabel}
                </button>
                {fleetTarget.workerHref && (
                  <button
                    type="button"
                    className="btn btn-small"
                    onClick={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      go(fleetTarget.workerHref!);
                    }}
                  >
                    Open worker
                  </button>
                )}
              </span>
            )}
            {a.kind === "effect" && a.effect && (
              <span className="inbox-actions att-run-actions">
                <button
                  type="button"
                  className="btn btn-small"
                  onClick={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    setEffectAsk({ id: a.effect! });
                  }}
                >
                  Look
                </button>
                {(a.permitted ?? [])
                  .filter((act): act is EffectAction => act === "lookup" || act === "resolve" || act === "retry" || act === "authorize" || act === "deny")
                  .slice(0, 3)
                  .map((act) => {
                    const v = effectActionView(
                      { kind: a.effect_kind ?? "effect", state: a.state ?? "unknown", target: a.target ?? a.title, sends: 0 },
                      act,
                    );
                    return (
                      <button
                        key={act}
                        type="button"
                        className={`btn btn-small${v.primary ? " btn-primary" : ""}`}
                        onClick={(e) => {
                          e.preventDefault();
                          e.stopPropagation();
                          setEffectAsk({ id: a.effect!, action: act });
                        }}
                      >
                        {v.label}
                      </button>
                    );
                  })}
              </span>
            )}
            {a.kind === "effect" && !a.effect && (
              <span className="inbox-actions att-run-actions">
                <button
                  type="button"
                  className="btn btn-small btn-primary"
                  onClick={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    go("/effects");
                  }}
                >
                  Open effects
                </button>
              </span>
            )}
            {a.kind === "lineage" && a.docket && (
              <span className="inbox-actions att-run-actions">
                <button
                  type="button"
                  className="btn btn-small btn-primary"
                  onClick={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    go(`/d/${a.docket}`);
                  }}
                >
                  Inspect lineage
                </button>
              </span>
            )}
        </span>
      </a>
    );
  };

  const completelyEmpty =
    activeItems.length === 0 && att.length === 0 && snoozedItems.length === 0;

  return (
    <div className="view inbox">
      <header className="view-head">
        <span className="view-title">
          <IconInbox size={15} /> Inbox{" "}
          <span className="view-count">{counts.waiting}</span>
        </span>
        <span className="spacer" />
        {counts.waiting > 0 && (
          <span className="inbox-sum blocked">
            {counts.waiting} waiting on you
          </span>
        )}
        {counts.error > 0 && (
          <span className="inbox-sum error">{counts.error} failed</span>
        )}
        {!phone && <DisplayMenu />}
      </header>
      <LargeTitle title="Inbox" count={counts.waiting} />
      <AwayMacs />
      {showToolbar &&
        (phone ? (
          <div
            className="inbox-toolbar inbox-toolbar-phone"
            role="toolbar"
            aria-label="Inbox triage"
          >
            <div
              className="seg seg-text inbox-group-seg"
              role="group"
              aria-label="Group by"
            >
              <button
                type="button"
                className={groupBy === "priority" ? "on" : ""}
                onClick={() => changeGroupBy("priority")}
              >
                Priority
              </button>
              <button
                type="button"
                className={groupBy === "docket" ? "on" : ""}
                onClick={() => changeGroupBy("docket")}
              >
                Docket
              </button>
            </div>
            <button
              type="button"
              className={`btn btn-small inbox-filter-trigger${hasFilter || showSnoozed ? " on" : ""}`}
              aria-haspopup="dialog"
              aria-expanded={filterSheetOpen}
              onClick={() => setFilterSheetOpen(true)}
            >
              <IconDisplay size={14} />
              <span>
                Filter{activeFilterCount > 0 ? ` (${activeFilterCount})` : ""}
              </span>
            </button>
          </div>
        ) : (
          <div
            className="inbox-toolbar"
            role="toolbar"
            aria-label="Inbox triage"
          >
            <div
              className="seg seg-text inbox-group-seg"
              role="group"
              aria-label="Group by"
            >
              <button
                type="button"
                className={groupBy === "priority" ? "on" : ""}
                onClick={() => changeGroupBy("priority")}
              >
                Priority
              </button>
              <button
                type="button"
                className={groupBy === "docket" ? "on" : ""}
                onClick={() => changeGroupBy("docket")}
              >
                Docket
              </button>
            </div>
            <div className="inbox-filters">
              <button
                type="button"
                className={`inbox-filter-pill${!hasFilter ? " on" : ""}`}
                onClick={() => setFilter({})}
              >
                All
              </button>
              {facets.repos.length > 0 && (
                <select
                  className={`inbox-filter-select${filter.repo ? " on" : ""}`}
                  aria-label="Filter by repo"
                  value={filter.repo ?? ""}
                  onChange={(e) =>
                    setFilter((f) => ({ ...f, repo: e.target.value || null }))
                  }
                >
                  <option value="">Repo</option>
                  {facets.repos.map((r) => (
                    <option key={r} value={r}>
                      {r}
                    </option>
                  ))}
                </select>
              )}
              {facets.sessions.length > 0 && (
                <select
                  className={`inbox-filter-select${filter.session ? " on" : ""}`}
                  aria-label="Filter by session"
                  value={filter.session ?? ""}
                  onChange={(e) =>
                    setFilter((f) => ({
                      ...f,
                      session: e.target.value || null,
                    }))
                  }
                >
                  <option value="">Session</option>
                  {facets.sessions.map((s) => (
                    <option key={s} value={s}>
                      {s}
                    </option>
                  ))}
                </select>
              )}
              {facets.runtimes.length > 0 &&
                facets.runtimes.map((rt: RuntimeName) => (
                  <button
                    type="button"
                    key={rt}
                    className={`inbox-filter-pill${filter.runtime === rt ? " on" : ""}`}
                    onClick={() =>
                      setFilter((f) => ({
                        ...f,
                        runtime: f.runtime === rt ? null : rt,
                      }))
                    }
                  >
                    {runtimeTitle(rt)}
                  </button>
                ))}
            </div>
            <span className="spacer" />
            {snoozedItems.length > 0 && (
              <button
                type="button"
                className={`inbox-snoozed-pill${showSnoozed ? " on" : ""}`}
                onClick={() => setShowSnoozed((s) => !s)}
              >
                {snoozedItems.length} snoozed
              </button>
            )}
          </div>
        ))}
      {completelyEmpty ? (
        <div className="view-empty inbox-zero">
          <IconInbox size={28} />
          <div className="inbox-zero-title">You're all caught up</div>
          <div className="muted">
            Nothing is waiting on you. Agents that block, fail, or finish a turn
            show up here.
          </div>
        </div>
      ) : (
        <div className="split">
          <div className="split-list">
            {orderedItems.length === 0 && (
              <div className="inbox-none muted small">
                {hasFilter
                  ? "No items match these filters."
                  : snoozedItems.length > 0
                    ? `All caught up · ${snoozedItems.length} snoozed.`
                    : "Nothing is waiting on your answer."}
              </div>
            )}
            {groupBy === "docket"
              ? docketGroups.map((g) => (
                  <div key={g.docketId} className="inbox-docket-group">
                    <div className="group-head static inbox-docket-head">
                      <span className="row-id">{g.docketId}</span>
                      <span className="group-label">
                        <TitleText d={g.docket} />
                      </span>
                      <span className="view-count">{g.items.length}</span>
                    </div>
                    {g.items.map(renderItem)}
                  </div>
                ))
              : orderedItems.map(renderItem)}
            {showSnoozed && snoozedItems.length > 0 && (
              <div className="inbox-snoozed-section">
                <div className="group-head static inbox-group">
                  <span className="group-label">Snoozed</span>
                  <span className="view-count">{snoozedItems.length}</span>
                  <span className="spacer" />
                  <button
                    type="button"
                    className="btn btn-small btn-ghost"
                    onClick={() => setShowSnoozed(false)}
                  >
                    Hide
                  </button>
                </div>
                {snoozedItems.map((it) => {
                  const until = snoozes[it.key];
                  return (
                    <div key={it.key} className="inbox-item inbox-item-snoozed">
                      <span className="inbox-main">
                        <span className="inbox-top">
                          <span className="inbox-title">
                            <TitleText d={it.d} />
                          </span>
                          {until && (
                            <span className="inbox-age">
                              {formatSnoozeLeft(until)} left
                            </span>
                          )}
                          <button
                            type="button"
                            className="btn btn-small"
                            onClick={() => {
                              unsnoozeItem(it.key);
                              toast("Unsnoozed");
                            }}
                          >
                            Unsnooze
                          </button>
                        </span>
                        <span className="inbox-line">
                          <span className="row-id">{it.d.id}</span>
                          <InlineMd text={it.line} links={false} />
                        </span>
                      </span>
                    </div>
                  );
                })}
              </div>
            )}
            {others.length > 0 && (
              <>
                <div className="group-head static inbox-group">
                  <span className="group-label">Attention</span>
                  <span className="view-count">{others.length}</span>
                  <span className="spacer" />
                  <span className="muted small">
                    Not asks, but worth a look
                  </span>
                </div>
                {others.map(attRow)}
              </>
            )}
          </div>
          <div className="split-detail">
            {shownAtt?.docket && hub.byId.get(shownAtt.docket) ? (
              <DocketScreen
                key={shownAtt.docket}
                id={shownAtt.docket}
                embedded
              />
            ) : current?.fm ? (
              <div className="docket embedded">
                <div className="docket-main">
                  <div className="docket-col">
                    <FleetMessageCard key={current.key} m={current.fm} />
                  </div>
                </div>
              </div>
            ) : current && current.d.entries > 0 ? (
              <DocketScreen key={current.d.id} id={current.d.id} embedded />
            ) : current?.m ? (
              <div className="docket embedded">
                <div className="docket-main">
                  <div className="docket-col">
                    <MessageCard m={current.m} />
                  </div>
                </div>
              </div>
            ) : current?.p ? (
              <div className="docket embedded">
                <div className="docket-main">
                  <div className="docket-col">
                    <DocketlessReviewDetail p={current.p} />
                  </div>
                </div>
              </div>
            ) : null}
          </div>
        </div>
      )}
      {runAsk && (
        <RunDetail
          key={`${runAsk.id}:${runAsk.action ?? ""}`}
          id={runAsk.id}
          action={runAsk.action}
          onClose={() => setRunAsk(null)}
        />
      )}
      {effectAsk && (
        <EffectDetail
          key={`${effectAsk.id}:${effectAsk.action ?? ""}`}
          id={effectAsk.id}
          initialAction={effectAsk.action}
          onClose={() => setEffectAsk(null)}
        />
      )}
      {sheetItem && (
        <Sheet
          tall
          onClose={() => setSheetKey(null)}
          title={
            sheetItem.m
              ? msgTitle(sheetItem.m)
              : sheetItem.fm
                ? sheetItem.fm.subject || `From ${sheetItem.fm.node}`
                : sheetItem.p
                  ? `Review ${sheetItem.p.key}`
                  : sheetItem.d.title
          }
          className="inbox-detail-sheet"
        >
          {sheetItem.m ? (
            <div className="inbox-sheet-msg">
              <MessageCard m={sheetItem.m} />
            </div>
          ) : sheetItem.fm ? (
            <div className="inbox-sheet-msg">
              <FleetMessageCard m={sheetItem.fm} />
            </div>
          ) : sheetItem.p ? (
            <DocketlessReviewDetail p={sheetItem.p} />
          ) : null}
          <div className="inbox-sheet-snooze">
            <button
              type="button"
              className="btn btn-small"
              onClick={() => {
                doSnooze(sheetItem.key, 30);
                setSheetKey(null);
              }}
            >
              Snooze 30m
            </button>
            <button
              type="button"
              className="btn btn-small"
              onClick={() => {
                doSnooze(sheetItem.key, 120, "for 2h");
                setSheetKey(null);
              }}
            >
              Snooze 2h
            </button>
            <button
              type="button"
              className="btn btn-small"
              onClick={() => {
                doSnooze(sheetItem.key, -1, "until tomorrow morning");
                setSheetKey(null);
              }}
            >
              Tomorrow
            </button>
          </div>
        </Sheet>
      )}
      {filterSheetOpen && (
        <Sheet
          onClose={() => setFilterSheetOpen(false)}
          title="Filter inbox"
          className="inbox-filter-sheet"
        >
          <div className="inbox-filter-sheet-body">
            {facets.repos.length > 0 && (
              <label className="inbox-filter-field">
                <span className="muted small">Repo</span>
                <select
                  className={`inbox-filter-select${filter.repo ? " on" : ""}`}
                  aria-label="Filter by repo"
                  value={filter.repo ?? ""}
                  onChange={(e) =>
                    setFilter((f) => ({ ...f, repo: e.target.value || null }))
                  }
                >
                  <option value="">All repos</option>
                  {facets.repos.map((r) => (
                    <option key={r} value={r}>
                      {r}
                    </option>
                  ))}
                </select>
              </label>
            )}
            {facets.sessions.length > 0 && (
              <label className="inbox-filter-field">
                <span className="muted small">Session</span>
                <select
                  className={`inbox-filter-select${filter.session ? " on" : ""}`}
                  aria-label="Filter by session"
                  value={filter.session ?? ""}
                  onChange={(e) =>
                    setFilter((f) => ({
                      ...f,
                      session: e.target.value || null,
                    }))
                  }
                >
                  <option value="">All sessions</option>
                  {facets.sessions.map((s) => (
                    <option key={s} value={s}>
                      {s}
                    </option>
                  ))}
                </select>
              </label>
            )}
            {facets.runtimes.length > 0 && (
              <div className="inbox-filter-field">
                <span className="muted small">Runtime</span>
                <div className="inbox-filter-chips">
                  {facets.runtimes.map((rt: RuntimeName) => (
                    <button
                      type="button"
                      key={rt}
                      className={`inbox-filter-pill${filter.runtime === rt ? " on" : ""}`}
                      onClick={() =>
                        setFilter((f) => ({
                          ...f,
                          runtime: f.runtime === rt ? null : rt,
                        }))
                      }
                    >
                      {runtimeTitle(rt)}
                    </button>
                  ))}
                </div>
              </div>
            )}
            {snoozedItems.length > 0 && (
              <div className="inbox-filter-field">
                <button
                  type="button"
                  className={`inbox-snoozed-pill${showSnoozed ? " on" : ""}`}
                  onClick={() => setShowSnoozed((s) => !s)}
                >
                  {showSnoozed ? "Hide" : "Show"} {snoozedItems.length} snoozed
                </button>
              </div>
            )}
            <div className="inbox-filter-sheet-foot">
              {hasFilter && (
                <button
                  type="button"
                  className="btn btn-small"
                  onClick={() => setFilter({})}
                >
                  Clear filters
                </button>
              )}
              <button
                type="button"
                className="btn btn-small btn-primary"
                onClick={() => setFilterSheetOpen(false)}
              >
                Done
              </button>
            </div>
          </div>
        </Sheet>
      )}
      {menu.node}
    </div>
  );
}
