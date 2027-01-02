import {
  forwardRef,
  memo,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Person, PersonDot } from "./Team";
import {
  agentLabel,
  leftWords,
  agentOfEntry,
  agentsOn,
  appName,
  effectiveLive,
  formatActiveDuration,
  formatCompactTokens,
  hasMultiOptions,
  wordlessAsk,
  entryBlock,
  liveAgents,
  mateOf,
  paneRuntime,
  pressNonce,
  runtimeOf,
  runtimeTitle,
  setDocketBudgetOverride,
  spawnRuntime,
  staleAnswerReason,
  staleReason,
  summarizeDocketUsage,
  type ApiError,
  type CheckRun,
  type Docket,
  type DocketAgent,
  type DocketPage,
  type DocketUsage,
  type EntryView,
} from "./api";
import { money } from "./cost";
import {
  AppAvatar,
  HubAvatar,
  IconChevron,
  IconDown,
  IconDownload,
  IconShield,
  IconUp,
  LiveIcon,
  PersonAvatar,
  SessionIcon,
  StatusIcon,
  TitleText,
  liveWord,
  shortPath,
} from "./icons";
import {
  ago,
  agoLong,
  go,
  lastList,
  stamp,
  useClock,
  useData,
  useHub,
} from "./live";
import { liveKey } from "./follow";
import { Kbd, Prose, Sheet, useKeys, useMenu, usePhone } from "./ui";
import { nav } from "./mobile";
import { IconBack, IconBuild, IconInfo } from "./icons";
import {
  AnswerButtons,
  PaneButton,
  StaleChip,
  focusHere,
  usePane,
} from "./Pane";
import { DocketTerminalView } from "./Terminal";
import { QuestionPicker } from "./Picker";
import { DecisionsSection, IntentSection } from "./Intent";
import { MemoryGiven } from "./Memory";
import { CallsSection } from "./Call";
import { NewCallModal, callable } from "./Palette";
import { IconCall } from "./icons";
import { ArtifactViewer, ArtifactsSection, RecordViewer } from "./Artifacts";
import { ChatView } from "./Chat";
import { IconTerminal } from "./icons";
import { markdownKeys } from "./Editor";
import { MessageCard } from "./Messages";
import { ReviewPanel } from "./Reviews";
import { BuildIt, BuildPanel } from "./Builds";
import { IconExternal } from "./icons";
import { LinearChip, LinearModal } from "./Linear";
import { get, post } from "./api";
import { QUIET_PAGE } from "./patience";
import { penSaid } from "./fleet";
import { IconIssue, IconPR } from "./icons";
import { useToast } from "./ui";
import { STATUSES, canStartAgent, startLabel, statusItems } from "./views";
import { CheckOutput, VerifySection } from "./Verify";
import { checkState, checkWord, independence, shortSha } from "./evidence";
import { canWakeRun, runAliases, runLine, wakeRun, type RunState } from "./runs";
import { docketCrumb } from "./effects";
import {
  blockWords,
  canSteerRemote,
  isUnreachable,
  mostUrgentRemoteAgent,
  remoteBlockOf,
  remoteForAgent,
  remoteInspectorWords,
  remoteLiveIcon,
  remotePromptAsk,
  sendRemote,
  type RemoteAgent,
} from "./bindings";
import { DeliveryBlock, PromptCard, useRemoteAgentsWithReload, type Block } from "./Remote";
import { fetchV1, runBook, useDocketRuns } from "./book";
import { IconAgents, IconPause, IconPlay } from "./icons";
import { RunsPanel } from "./RunViews";
import { DocketEffectsPanel } from "./EffectViews";
import { DocketLineagesPanel } from "./LineageViews";
import { SubagentsSection } from "./Subagents";
import { clockOf, marked, NO_FILTER, previewOf, type FeedFilter } from "./feed";
import { PhoneAgents, PhoneFeed, useSectionPlaces, useTuck, type FeedLook } from "./PhoneFeed";
import { IconCode, IconDisplay } from "./icons";
import {
  ALL_DOCKET_TABS,
  DEFAULT_DESKTOP_PREFS,
  useUiPrefs,
  type DocketTabId,
} from "./uiPrefs";
import { commentPlace, diffPath, fenceFor, type DiffView } from "./diffview";
import {
  atName,
  composeButton,
  composeHint,
  composeKind,
  composeToast,
  composeWarning,
  imagesHint,
  suggestions,
  type ComposeResult,
  type Suggestion,
} from "./compose";
import {
  addFiles,
  imageFiles,
  refsOf,
  release,
  takeHanded,
  trayState,
  type TrayItem,
} from "./images";
import { ImageTray } from "./ImageTray";
import { RowPic, Thumbs } from "./Compare";
import { carriedBy, entryImages, imagesOf, splitImageBlock } from "./images";
import { IconFile, IconImage, IconLink, IconPaperclip } from "./icons";
import "./docket-tabs.css";

// ---- Phase 4 pure helpers (exported for unit tests) ----

/** Default view for a docket: agent dockets open on Chat on desktop, phone, and Inbox detail. */
export function defaultDocketView(
  d: { protocol?: string; agent?: unknown } | null | undefined,
): "chat" | "docket" {
  return d?.protocol === "agent" && !!d.agent ? "chat" : "docket";
}

export type DocketTabKey =
  "activity" | "intent" | "calls" | "decisions" | "verify" | "artifacts";

export type DocketTabCounts = {
  activity: number;
  intent: boolean;
  calls: number;
  decisions: number;
  verify: number;
  verifyStatus: "pass" | "fail" | "running" | "pending" | "none";
  artifacts: number;
};

/** Badge counts and Verify status for the Docket tabbed workspace. */
export function docketTabCounts(
  page:
    | Partial<
        Pick<
          DocketPage,
          "docket" | "entries" | "calls" | "decisions" | "evidence" | "verify"
        >
      >
    | null
    | undefined,
): DocketTabCounts {
  const entries = page?.entries ?? [];
  const calls = page?.calls ?? [];
  const decisions = page?.decisions ?? [];
  const ev = page?.evidence;
  const intent = !!page?.docket?.intent?.body?.trim();
  const artifacts = entries.filter((e) => e.kind === "artifact").length;
  const checks = ev?.checks ?? [];
  const verifiedChecks = checks.filter((c) => c.mark !== "said");
  const verdicts = ev?.verdicts ?? [];
  const evidence = ev?.evidence ?? [];
  const verified = evidence.filter(
    (e) => e.how === "witnessed" || e.how === "checkable",
  );
  const verify = verifiedChecks.length + verdicts.length || verified.length;
  let verifyStatus: DocketTabCounts["verifyStatus"] = "none";
  if (page?.verify && page.verify.ok === false) verifyStatus = "fail";
  else if (ev?.running) verifyStatus = "running";
  else if (
    verifiedChecks.some((c) => c.required && !c.ok) ||
    verdicts.some((v) => v.verdict === "fail")
  )
    verifyStatus = "fail";
  else if (
    (verifiedChecks.length > 0 && verifiedChecks.every((c) => !c.required || c.ok)) ||
    verified.length > 0 ||
    (!!ev?.closed_on && page?.docket?.status === "done")
  )
    verifyStatus = "pass";
  else if (ev?.needs || ev?.hold) verifyStatus = "pending";
  return {
    activity: entries.length,
    intent,
    calls: calls.length,
    decisions: decisions.length,
    verify,
    verifyStatus,
    artifacts,
  };
}

export type ComposeMode = "agent" | "note";

/** Shape the text sent to `/api/dockets/{id}/compose`: in `"agent"` mode plain text targets `@<leadHandle>`,
 * in `"note"` mode plain text stays a note, and explicit `@` or `/` commands are always preserved. */
export function prepareComposePayload(
  text: string,
  mode: ComposeMode,
  leadHandle?: string | null,
): string {
  const trimmed = text.trim();
  if (!trimmed) return "";
  if (trimmed.startsWith("@") || trimmed.startsWith("/")) return trimmed;
  const handle = leadHandle?.trim().replace(/^@+/, "");
  if (mode === "agent" && handle) return `@${handle} ${trimmed}`;
  return trimmed;
}

function IconInspector({ size = 14 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      aria-hidden
      className="glyph"
    >
      <rect
        x="2"
        y="3"
        width="12"
        height="10"
        rx="1.6"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
      />
      <path d="M10 3v10" stroke="currentColor" strokeWidth="1.4" />
    </svg>
  );
}

export function DocketScreen({
  id,
  embedded,
}: {
  id: string;
  embedded?: boolean;
}) {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const [linking, setLinking] = useState<string | false>(false);
  // Its own events, not every docket's; after the first read, only the entries past those it holds. A `live` event that doesn't say
  // whose is followed through the hub's state instead: when the state's
  // live view of this docket differs from the page's, the page is behind.
  const { data, error, reload } = useData<DocketPage>(
    `/api/dockets/${id}`,
    { docket: id, live: false },
    { paged: true, quiet: QUIET_PAGE },
  );
  const { remote, reload: reloadRemote } = useRemoteAgentsWithReload({ id });
  const { runs: docketRuns } = useDocketRuns(id);
  const primaryRemote = mostUrgentRemoteAgent(remote);
  const [wakingRunId, setWakingRunId] = useState<string | null>(null);
  const wakeableRun: RunState | undefined =
    (primaryRemote ? docketRuns?.find((r) => r.run === primaryRemote.run && (canWakeRun(r) || r.status === "waking")) : undefined) ??
    docketRuns?.find((r) => canWakeRun(r) || r.status === "waking");
  const wakeDocketRun = async (r: RunState) => {
    if (wakingRunId === r.run || r.status === "waking") return;
    setWakingRunId(r.run);
    const out = await wakeRun(fetchV1, r);
    setWakingRunId((cur) => (cur === r.run ? null : cur));
    if (out.kind === "done") {
      runBook.put(out.run);
      hub.reload();
      reloadRemote();
      toast(`Waking ${out.run.alias}…`);
      return;
    }
    if (out.kind === "stale" && out.run) {
      runBook.put(out.run, null);
    }
    toast(out.message, "error");
  };
  const stateLive = liveKey(hub.byId.get(id));
  const pageLive = liveKey(data?.docket);
  useEffect(() => {
    if (stateLive && pageLive && stateLive !== pageLive) reload();
  }, [stateLive, pageLive, reload]);
  const menu = useMenu();
  const statusRef = useRef<HTMLButtonElement>(null);
  const titleRef = useRef<{ edit: () => void }>(null);
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const chatRef = useRef<{ focus: () => void }>(null);
  const phone = usePhone();
  const { prefs, saveDesktop } = useUiPrefs();
  const [details, setDetails] = useState(false);
  const [tabsMenuOpen, setTabsMenuOpen] = useState(false);
  const tabsMenuRef = useRef<HTMLDivElement>(null);
  const inspector = prefs.desktop.inspector_open;
  const [viewing, setViewing] = useState<EntryView | null>(null);
  const [record, setRecord] = useState(false);
  const [checkOut, setCheckOut] = useState<CheckRun | null>(null);
  const [addingCall, setAddingCall] = useState(false);
  const [usageOverride, setUsageOverride] = useState<DocketUsage | null>(null);
  // Agent dockets open on Chat by default on desktop, phone, and Inbox detail; Terminal and Docket are one click away.
  const [tab, setTab] = useState<"chat" | "terminal" | "docket" | null>(null);
  const [sectionTab, setSectionTab] = useState<DocketTabKey>("activity");
  // A long record shows its latest entries first; the rest are a tap away.
  const [earlier, setEarlier] = useState(false);
  // On a docket with several agents: only one agent's entries, by its pane.
  // A phone narrows to a kind, or by words, too.
  const [feed, setFeed] = useState<FeedFilter>(NO_FILTER);
  const only = feed.block;
  const setOnly = (block: string | null) => setFeed((f) => ({ ...f, block }));
  // On a phone, what scrolls, and its Agents section (not one of the desktop's tabs).
  const [body, setBody] = useState<HTMLDivElement | null>(null);
  const [onAgents, setOnAgents] = useState(false);
  useTuck(body, phone);
  const places = useSectionPlaces(body, phone, onAgents ? "agents" : sectionTab);
  const goSection = (t: DocketTabKey | "agents") => {
    places.leave();
    setOnAgents(t === "agents");
    if (t !== "agents") setSectionTab(t);
  };

  useEffect(() => {
    setTab(null);
    setSectionTab("activity");
    setOnAgents(false);
    setFeed(NO_FILTER);
    setUsageOverride(null);
  }, [id]);

  // Clear local usage override once the server docket page refreshes with matching data.
  useEffect(() => {
    setUsageOverride(null);
  }, [data?.docket.usage, data?.usage]);

  // Keep active section tab visible when docket tab visibility changes via preferences.
  useEffect(() => {
    const hidden = new Set(prefs.desktop.docket_hidden_tabs);
    if (!hidden.has(sectionTab)) return;
    const known = ALL_DOCKET_TABS.map((t) => t.id);
    const ordered: DocketTabId[] = [
      ...prefs.desktop.docket_tabs.filter((t): t is DocketTabId =>
        known.includes(t),
      ),
      ...known.filter((t) => !prefs.desktop.docket_tabs.includes(t)),
    ];
    const fallback = ordered.find((t) => !hidden.has(t)) ?? "activity";
    setSectionTab(fallback);
  }, [prefs.desktop.docket_tabs, prefs.desktop.docket_hidden_tabs, sectionTab]);

  useEffect(() => {
    if (!tabsMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (
        tabsMenuRef.current &&
        !tabsMenuRef.current.contains(e.target as Node)
      )
        setTabsMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setTabsMenuOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [tabsMenuOpen]);

  const saveUi = (patch: Parameters<typeof saveDesktop>[0]) => {
    void saveDesktop(patch).catch((e: Error) =>
      toast(e.message || "Couldn't save docket display preference", "error"),
    );
  };

  const toggleInspector = () => {
    saveUi({ inspector_open: !inspector });
  };

  const ids = lastList.ids;
  const pos = ids.indexOf(id);
  const step = (delta: number) => {
    const next = ids[pos + delta];
    if (pos >= 0 && next) go(`/d/${next}`);
  };
  const d = data?.docket;
  const building =
    !!d && !!hub.state?.build?.tasks.some((t) => t.docket === d.id);
  const openStatus = () => {
    if (!d) return;
    const anchor =
      statusRef.current ??
      new DOMRect(
        typeof window !== "undefined"
          ? Math.max(16, window.innerWidth / 2 - 90)
          : 120,
        56,
        0,
        0,
      );
    menu.open(
      anchor,
      statusItems(d, (s) => hub.setStatus(d.id, s).then(reload)),
      "Change status",
    );
  };
  const markDone = () => {
    if (!d || d.status === "done") return;
    const prev = d.status;
    post(`/api/dockets/${d.id}/set`, { status: "done" }).then(
      () => {
        toast(`${d.id} marked done`, undefined, {
          label: "Undo",
          run: () =>
            void post(`/api/dockets/${d.id}/set`, { status: prev }).then(
              () => {
                toast(`${d.id} restored`);
                reload();
                hub.reload();
              },
              (e: Error) => toast(e.message, "error"),
            ),
        });
        reload();
        hub.reload();
      },
      (e: ApiError) => {
        if (e.status === 409)
          return hub.setDialog({
            kind: "refused",
            id: d.id,
            message: e.message,
          });
        toast(e.message, "error");
      },
    );
  };

  const talksNow = !!d && d.protocol === "agent" && (!!d.agent || remote.length > 0 || !!d.remote_live);
  const viewNow = tab ?? defaultDocketView(d);
  const chattingNow = talksNow && viewNow === "chat";

  useKeys(
    {
      j: () => step(1),
      k: () => step(-1),
      Escape: () => go(lastList.path),
      s: openStatus,
      o: () => {
        if (d?.live && !d.live.stale) pane.act(d.id);
        else if (d && primaryRemote && !isUnreachable(primaryRemote)) pane.view(d.id, primaryRemote.binding);
      },
      t: () => {
        if (talksNow || d?.live || remote.length > 0 || d?.remote_live) {
          setTab((cur) => {
            const next = cur === "terminal" ? "chat" : "terminal";
            if (next === "terminal") pane.close();
            return next;
          });
        }
      },
      r: () => {
        if (chattingNow) {
          chatRef.current?.focus();
        } else {
          setSectionTab("activity");
          window.setTimeout(() => composerRef.current?.focus(), 0);
        }
      },
      R: () => {
        if (chattingNow) setTab("docket");
        window.setTimeout(() => titleRef.current?.edit(), 0);
      },
      i: () => {
        if (!phone) toggleInspector();
      },
      e: markDone,
      d: () => go(`/d/${id}/changes`),
    },
    !embedded,
  );

  if (error && !data) {
    return <div className="view-empty">{error}</div>;
  }
  // Said only when it takes a moment, so a quick one doesn't flash.
  if (!data || !d) return <div className="view-empty late">Opening {id}…</div>;
  const { entries, verify } = data;
  const ev = data.evidence;
  const open = d.status === "todo" || d.status === "in_progress";
  const talks = d.protocol === "agent" && (!!d.agent || remote.length > 0 || !!d.remote_live);
  const hasTerminal = talks || !!d.live || remote.length > 0 || !!d.remote_live;
  const view = tab ?? defaultDocketView(d);
  const chatting = talks && view === "chat";
  const terminalNow = hasTerminal && view === "terminal";
  const counts = docketTabCounts(data);
  const agentsHere = (d.agents?.length ?? 0) > 0 || !!d.agent || entries.some((e) => e.kind === "subagents");
  const agentsNow = phone && onAgents && agentsHere;
  const seg = hasTerminal && (
    <span className="seg seg-text docket-seg" role="tablist">
      {talks && (
        <button
          className={chatting ? "on" : ""}
          onClick={() => setTab("chat")}
          role="tab"
          aria-selected={chatting}
        >
          Chat
        </button>
      )}
      <button
        className={terminalNow ? "on" : ""}
        onClick={() => {
          pane.close();
          setTab("terminal");
        }}
        role="tab"
        aria-selected={terminalNow}
        title="Terminal (T)"
      >
        Terminal
      </button>
      <button
        className={!chatting && !terminalNow ? "on" : ""}
        onClick={() => setTab("docket")}
        role="tab"
        aria-selected={!chatting && !terminalNow}
      >
        Docket
      </button>
    </span>
  );
  const inspectorBtn = !chatting && !terminalNow && !phone && (
    <button
      className={`btn btn-small btn-ghost inspector-toggle${inspector ? " on" : ""}`}
      onClick={toggleInspector}
      aria-pressed={inspector}
      title={inspector ? "Hide inspector (I)" : "Show inspector (I)"}
    >
      <IconInspector size={14} />
      <span>{inspector ? "Hide inspector" : "Inspector"}</span>
    </button>
  );
  const hasBuildTask = !!hub.state?.build?.tasks.some((t) => t.docket === d.id);
  const foldLinks =
    d.protocol === "agent" && !hasBuildTask && !d.linear && !data.calls?.length;
  const buildProp = d.protocol !== "review" && d.protocol !== "call" && (
    <Prop label="Build">
      {hasBuildTask ? (
        <span className="prop-val">
          {(() => {
            const t = hub.state!.build!.tasks.find((x) => x.docket === d.id)!;
            return `${t.repo} · ${t.state === "active" ? t.phase?.replace("_", " ") : t.state}`;
          })()}
        </span>
      ) : d.intent?.body?.trim() ? (
        <BuildIt d={d} />
      ) : (
        <span
          className="prop-val muted"
          title="Write the intent first: what this is for, and how you'll know it's done"
        >
          Needs an intent
        </span>
      )}
    </Prop>
  );
  const linearProp = (
    <Prop label="Linear">
      {d.linear ? (
        <span className="prop-issues">
          <LinearChip l={d.linear} />
          {(d.linear_also ?? []).map((l) => (
            <a
              key={l.key}
              className="prop-btn"
              href={l.url || "#"}
              target="_blank"
              rel="noreferrer"
              title={`${l.key}${l.title ? `: ${l.title}` : ""} (open in Linear)`}
            >
              <IconIssue size={14} />
              <span className="prop-text">
                {l.key}
                <IconExternal size={11} />
              </span>
            </a>
          ))}
        </span>
      ) : (
        <button
          className="prop-btn muted"
          onClick={() => setLinking("")}
          title="Link a Linear issue to this docket"
        >
          <IconIssue size={14} /> Link issue
        </button>
      )}
    </Prop>
  );
  const callsProp = callable(d) && !data.calls?.length && (
    <Prop label="Calls">
      <button
        className="prop-btn muted"
        onClick={() => setAddingCall(true)}
        title="Paste or drop a call's transcript: the Listener reads it against this docket and proposes what it settled"
      >
        <IconCall size={14} /> Add a call…
      </button>
    </Prop>
  );
  const aside = (
    <aside className="props">
      <Prop label="Status">
        <button
          ref={statusRef}
          className="prop-btn"
          onClick={openStatus}
          title="Change status (S)"
        >
          <StatusIcon status={d.status} />
          {STATUSES.find((s) => s.key === d.status)?.label}
        </button>
      </Prop>
      {(open || d.hold) && (
        <Prop label="Hold">
          {d.hold ? (
            <button
              className="prop-btn held"
              onClick={() => void hub.resume(d.id).catch(() => {})}
              title={`On hold: ${d.hold}\nClick to resume: Build and Review take steps again`}
            >
              <IconPause size={14} />
              <span className="prop-text">On hold</span>
            </button>
          ) : (
            <button
              className="prop-btn muted"
              onClick={() => hub.setDialog({ kind: "hold", id: d.id })}
              title="Hold it: Build and Review take no steps on it until you resume"
            >
              <IconPause size={14} /> Hold…
            </button>
          )}
        </Prop>
      )}
      {d.review && (
        <Prop label="Review">
          <a
            className="prop-btn"
            href={d.review.url || "#"}
            target="_blank"
            rel="noreferrer"
            title={d.review.title ?? ""}
          >
            <span className="prop-text">
              {d.review.key}
              <span className="muted">
                {d.review.round ? ` · round ${d.review.round}` : ""}
                {d.review.verdict
                  ? ` · ${d.review.verdict.replace("_", " ").toLowerCase()}`
                  : d.review.phase
                    ? ` · ${d.review.phase}`
                    : ""}
                {d.review.merge_risk ? ` · risk ${d.review.merge_risk}` : ""}
              </span>
              <IconExternal size={11} />
            </span>
          </a>
        </Prop>
      )}
      <ChangesProp d={d} />
      {foldLinks ? (
        <details className="props-link-fold">
          <summary className="props-link-summary">Link…</summary>
          <div className="props-link-body">
            {buildProp}
            {linearProp}
            {callsProp}
          </div>
        </details>
      ) : (
        <>
          {buildProp}
          {linearProp}
          {callsProp}
        </>
      )}
      {!d.agent && !building && canStartAgent(d) && (
        <Prop label="Agent">
          <button
            className="prop-btn muted"
            onClick={() => hub.setDialog({ kind: "agent", id: d.id })}
            title={`Start Claude Code, Codex, Antigravity or Pi on this docket, in a new ${spawnRuntime(hub.state)} pane`}
          >
            <IconAgents size={14} /> Start an agent…
          </button>
        </Prop>
      )}
      {agentsOn(d).length > 1 && d.protocol !== "review" && !building && (
        <AgentsProp d={d} remote={remote} />
      )}
      {d.agent &&
        agentsOn(d).length <= 1 &&
        d.protocol !== "review" &&
        !building && (
          <>
            <Prop label="Agent">
              <span className="prop-val">
                <AppAvatar app={d.agent.app} size={16} />
                {appName(d.agent.app)}
              </span>
            </Prop>
            <Prop label="Now">
              {!d.live && primaryRemote ? (
                <span className={`prop-val live-${remoteLiveIcon(primaryRemote)}`}>
                  <LiveIcon state={remoteLiveIcon(primaryRemote)} />
                  <span>{remoteInspectorWords(primaryRemote)}</span>
                  {wakeableRun && (
                    <button
                      type="button"
                      className="btn btn-small btn-primary docket-wake-btn"
                      disabled={wakingRunId === wakeableRun.run || wakeableRun.status === "waking"}
                      onClick={() => void wakeDocketRun(wakeableRun)}
                    >
                      {wakingRunId === wakeableRun.run || wakeableRun.status === "waking" ? "Waking…" : "Wake"}
                    </button>
                  )}
                </span>
              ) : !d.live && canStartAgent(d) ? (
                <button
                  className="prop-btn muted"
                  onClick={() => hub.setDialog({ kind: "agent", id: d.id })}
                  title={`${d.released ? `Ended: ${d.released}. ` : ""}Start an agent on this docket again, in a new ${spawnRuntime(hub.state)} pane`}
                >
                  <LiveIcon state="idle" />
                  <span className="prop-text">Not running · Start one…</span>
                </button>
              ) : (
                <span className={`prop-val live-${d.live?.state || "gone"}`}>
                  <LiveIcon state={d.live?.state ?? "idle"} />
                  {d.live
                    ? `${liveWord(d.live.state)}${d.live.since ? ` · ${ago(d.live.since)}` : ""}`
                    : d.released
                      ? `Ended · ${d.released}`
                      : "Not running"}
                </span>
              )}
            </Prop>
            <Prop label={primaryRemote && !d.live ? "Worker" : paneRuntime(d)}>
              {d.live ? (
                <button
                  className="prop-btn"
                  disabled={!!d.live.stale}
                  onClick={() => !d.live?.stale && pane.act(d.id)}
                  title={
                    staleReason(hub.state, d.live) ??
                    (focusHere()
                      ? `Open ${d.agent.rex_session} / ${d.agent.pane} in ${paneRuntime(d)} (O)`
                      : "View the pane (O)")
                  }
                >
                  <SessionIcon name={d.agent.rex_session} size={14} />
                  <span className="prop-text">
                    {d.live?.rex_session || d.agent.rex_session}{" "}
                    <span className="muted">
                      / {d.live?.pane || d.agent.pane || "pane"}
                      {d.live.stale ? " · lost" : ""}
                    </span>
                  </span>
                </button>
              ) : primaryRemote ? (
                <button
                  className="prop-btn"
                  disabled={isUnreachable(primaryRemote)}
                  onClick={() => !isUnreachable(primaryRemote) && pane.view(d.id, primaryRemote.binding)}
                  title={isUnreachable(primaryRemote) ? (primaryRemote.why ?? undefined) : `View ${primaryRemote.alias} on ${primaryRemote.worker} (O)`}
                >
                  <IconTerminal size={14} />
                  <span className="prop-text">
                    on {primaryRemote.worker}{" "}
                    <span className="muted">/ {primaryRemote.alias}</span>
                  </span>
                </button>
              ) : (
                <span className="prop-val">
                  <SessionIcon name={d.agent.rex_session} size={14} />
                  <span className="prop-text muted">
                    {d.agent.rex_session} / {d.agent.pane || "pane"}
                  </span>
                </span>
              )}
            </Prop>
            {d.agent.cwd && (
              <Prop label="Folder">
                <button
                  className="prop-btn"
                  title={`${d.agent.cwd}\nClick to copy`}
                  onClick={() => navigator.clipboard?.writeText(d.agent!.cwd!)}
                >
                  <span className="prop-text">{shortPath(d.agent.cwd)}</span>
                </button>
              </Prop>
            )}
            {d.session && (
              <Prop label="Session">
                <button
                  className="prop-btn mono-s"
                  title="Copy the agent's session id"
                  onClick={() => navigator.clipboard?.writeText(d.session!)}
                >
                  {d.session.slice(0, 8)}
                </button>
              </Prop>
            )}
            {d.live && canStartAgent(d) && (
              <Prop label="">
                <button
                  className="prop-btn muted"
                  onClick={() => hub.setDialog({ kind: "agent", id: d.id })}
                  title={`Start another agent on this docket, beside this one, in a new ${spawnRuntime(hub.state)} pane`}
                >
                  <IconAgents size={14} /> Add an agent…
                </button>
              </Prop>
            )}
          </>
        )}
      <Prop label="Protocol">
        <span className="prop-val">
          {building
            ? "Build"
            : d.protocol === "agent"
              ? "Agent"
              : d.protocol === "review"
                ? "Review"
                : d.protocol === "call"
                  ? "Call"
                  : "By hand"}
        </span>
      </Prop>
      {d.protocol !== "review" && d.protocol !== "call" && !building && (
        <Prop label="Work">
          <span className="prop-val">
            {d.prompts} prompt{d.prompts === 1 ? "" : "s"} · {d.turns} turn
            {d.turns === 1 ? "" : "s"}
          </span>
        </Prop>
      )}
      <Prop label="Created">
        <span className="prop-val" title={d.created_at}>
          {stamp(d.created_at)}
        </span>
      </Prop>
      <Prop label="Updated">
        <span className="prop-val" title={d.updated_at}>
          {agoLong(d.updated_at)}
        </span>
      </Prop>
      <SharedProps d={d} />
      <MemoryGiven docket={d.id} />

      <div className="props-section">Record</div>
      {ev &&
        ev.configured.length > 0 &&
        ev.checks.length === 0 &&
        !ev.running &&
        open && (
          <Prop label="Checks">
            <button
              className="prop-btn"
              onClick={() => void hub.runChecks(d.id).catch(() => {})}
              title={`Run ${ev.repo}'s checks now: Wheelhouse runs them itself and writes down what it saw`}
            >
              <IconPlay size={14} />
              <span className="prop-text">
                Run {ev.configured.map((c) => c.name).join(", ")}
              </span>
            </button>
          </Prop>
        )}
      <Prop label="Check">
        <button
          className={`prop-btn ${verify.ok ? "ok" : "bad"}`}
          onClick={() => setRecord(true)}
          title="Open the record: every signed entry, and what the check means"
        >
          <IconShield size={14} />
          <span className="prop-text">
            {verify.ok
              ? `Intact · ${verify.entries} signed`
              : verify.problems[0]}
          </span>
        </button>
      </Prop>
      <Prop label="Head">
        <button
          className="prop-btn mono-s"
          title={`Copy: Docket: ${d.id} @ ${d.short_head}`}
          onClick={() =>
            navigator.clipboard?.writeText(`Docket: ${d.id} @ ${d.short_head}`)
          }
        >
          {d.short_head}
        </button>
      </Prop>
      <Prop label="Record">
        <span className="prop-pair">
          <button
            className="prop-btn"
            onClick={() => setRecord(true)}
            title="Read the record here"
          >
            Open
          </button>
          <a
            className="prop-btn"
            href={`/api/dockets/${d.id}/export`}
            download={`${d.id}.jsonl`}
            title="Download it: it checks without the hub (wh verify --file)"
          >
            <IconDownload size={14} /> {d.id}.jsonl
          </a>
        </span>
      </Prop>
    </aside>
  );

  return (
    <div className={`view docket${embedded ? " embedded" : ""}`}>
      {!embedded && phone && (
        <header className="view-head m-nav">
          <button
            className="m-back"
            onClick={() => nav.back()}
            aria-label={`Back to ${lastList.title}`}
          >
            <IconBack size={20} />
            <span>{lastList.title}</span>
          </button>
          {seg || (
            <button
              type="button"
              className="m-nav-title"
              aria-label={`${d.id}: to the top`}
              onClick={() => body?.scrollTo({ top: 0, behavior: body.scrollTop < body.clientHeight * 4 ? "smooth" : "auto" })}
            >
              <span>{d.id}</span>
              <span className="m-nav-name" aria-hidden="true">
                {d.title}
              </span>
            </button>
          )}
          <span className="m-nav-end">
            {d.live && (
              <button
                className="icon-btn m-icon"
                disabled={!!d.live.stale}
                title={staleReason(hub.state, d.live) ?? "Terminal"}
                onClick={() => !d.live?.stale && pane.view(d.id)}
                aria-label="Terminal"
              >
                <IconTerminal size={20} />
              </button>
            )}
            <button
              className="icon-btn m-icon"
              onClick={() => setDetails(true)}
              aria-label="Details"
            >
              <IconInfo size={20} />
            </button>
          </span>
        </header>
      )}
      {!embedded && !phone && (() => {
        const crumb = docketCrumb(d, lastList);
        return (
        <header className="view-head">
          <a className="crumb" href={`#${crumb.path}`}>
            {crumb.title}
          </a>
          <IconChevron size={12} />
          <span className="crumb-here">{d.id}</span>
          {pos >= 0 && (
            <span className="pager">
              <button
                className="icon-btn"
                title="Previous (K)"
                disabled={pos <= 0}
                onClick={() => step(-1)}
              >
                <IconUp size={14} />
              </button>
              <button
                className="icon-btn"
                title="Next (J)"
                disabled={pos >= ids.length - 1}
                onClick={() => step(1)}
              >
                <IconDown size={14} />
              </button>
              <span className="muted small">
                {pos + 1} / {ids.length}
              </span>
            </span>
          )}
          {seg}
          <span className="spacer" />
          <StaleChip live={d.live ?? effectiveLive(d)} />
          {inspectorBtn}
          {(d.live || primaryRemote || d.remote_live) && (
            <PaneButton
              id={d.id}
              block={d.live ? undefined : primaryRemote?.binding ?? d.remote_live?.binding}
              live={d.live ?? effectiveLive(d)}
            />
          )}
        </header>
        );
      })()}
      {embedded && (
        <div className="embedded-head">
          <a className="row-id" href={`#/d/${d.id}`}>
            {d.id}
          </a>
          {seg}
          <StaleChip live={d.live ?? effectiveLive(d)} />
          <span className="spacer" />
          {inspectorBtn}
          {(d.live || primaryRemote || d.remote_live) && (
            <PaneButton
              id={d.id}
              block={d.live ? undefined : primaryRemote?.binding ?? d.remote_live?.binding}
              live={d.live ?? effectiveLive(d)}
              small
            />
          )}
          <a className="btn btn-small" href={`#/d/${d.id}`}>
            Open docket
          </a>
        </div>
      )}

      {chatting ? (
        <ChatView
          ref={chatRef}
          d={d}
          entries={entries}
          queued={data.queued ?? []}
          reload={reload}
          onArtifact={setViewing}
        />
      ) : terminalNow ? (
        <DocketTerminalView d={d} remote={remote} />
      ) : (
        <div className="docket-body" ref={setBody}>
          <div className="docket-main">
            <div className="docket-col">
              <Title
                ref={titleRef}
                d={d}
                onSave={(t) => hub.rename(d.id, t).then(reload)}
              />
              {!phone && (
                <div className="docket-status-bar">
                  <button
                    className="docket-status-pill"
                    onClick={openStatus}
                    title="Change status (S)"
                  >
                    <StatusIcon status={d.status} size={12} />
                    {STATUSES.find((s) => s.key === d.status)?.label}
                  </button>
                  {d.live ? (
                    <span className={`docket-status-pill live-${d.live.state}`}>
                      <LiveIcon state={d.live.state} size={12} />
                      {liveWord(d.live.state)}
                      {d.live.since ? ` · ${ago(d.live.since)}` : ""}
                    </span>
                  ) : (
                    primaryRemote && (
                      <span className={`docket-status-pill live-${remoteLiveIcon(primaryRemote)}`}>
                        <LiveIcon state={remoteLiveIcon(primaryRemote)} size={12} />
                        {remoteInspectorWords(primaryRemote)}
                      </span>
                    )
                  )}
                  {wakeableRun && (
                    <button
                      type="button"
                      className="btn btn-small btn-primary docket-wake-btn"
                      disabled={wakingRunId === wakeableRun.run || wakeableRun.status === "waking"}
                      onClick={() => void wakeDocketRun(wakeableRun)}
                    >
                      {wakingRunId === wakeableRun.run || wakeableRun.status === "waking" ? "Waking…" : "Wake"}
                    </button>
                  )}
                  {d.hold && (
                    <button
                      className="docket-status-pill held"
                      onClick={() => setSectionTab("verify")}
                    >
                      <IconPause size={12} /> On hold
                    </button>
                  )}
                  {building && (
                    <span className="docket-status-pill">
                      <IconBuild size={12} /> Building
                    </span>
                  )}
                </div>
              )}
              {phone && (
                <div className="m-chips">
                  <button
                    className="m-chip"
                    onClick={() =>
                      menu.open(
                        new DOMRect(),
                        statusItems(d, (s) =>
                          hub.setStatus(d.id, s).then(reload),
                        ),
                        "Change status",
                      )
                    }
                  >
                    <StatusIcon status={d.status} />
                    {STATUSES.find((s) => s.key === d.status)?.label}
                  </button>
                  {d.live ? (
                    <span className={`m-chip live-${d.live.state}`}>
                      <LiveIcon state={d.live.state} />
                      {liveWord(d.live.state)}
                    </span>
                  ) : (
                    primaryRemote && (
                      <span className={`m-chip live-${remoteLiveIcon(primaryRemote)}`}>
                        <LiveIcon state={remoteLiveIcon(primaryRemote)} />
                        {remoteInspectorWords(primaryRemote)}
                      </span>
                    )
                  )}
                  {wakeableRun && (
                    <button
                      type="button"
                      className="btn btn-small btn-primary docket-wake-btn"
                      disabled={wakingRunId === wakeableRun.run || wakeableRun.status === "waking"}
                      onClick={() => void wakeDocketRun(wakeableRun)}
                    >
                      {wakingRunId === wakeableRun.run || wakeableRun.status === "waking" ? "Waking…" : "Wake"}
                    </button>
                  )}
                  <StaleChip live={d.live} />
                  {d.review && (
                    <a
                      className="m-chip"
                      href={d.review.url || "#"}
                      target="_blank"
                      rel="noreferrer"
                    >
                      <IconPR size={14} />
                      {d.review.key}
                      {d.review.verdict ? (
                        <span className="muted">
                          {" "}
                          · {d.review.verdict.replace("_", " ").toLowerCase()}
                        </span>
                      ) : null}
                    </a>
                  )}
                  {[
                    ...(d.linear ? [d.linear] : []),
                    ...(d.linear_also ?? []),
                  ].map((l) => (
                    <a
                      key={l.key}
                      className="m-chip"
                      href={l.url || "#"}
                      target="_blank"
                      rel="noreferrer"
                    >
                      <IconIssue size={14} />
                      {l.key}
                    </a>
                  ))}
                  {d.hold && (
                    <button
                      className="m-chip held"
                      onClick={() => goSection("verify")}
                    >
                      <IconPause size={14} />
                      On hold
                    </button>
                  )}
                  {building && (
                    <span className="m-chip">
                      <IconBuild size={14} />
                      Building
                    </span>
                  )}
                </div>
              )}
              {/* Each agent that's asking, or failed: on a docket with several, by name. */}
              {liveAgents(d)
                .filter(
                  (a) =>
                    a.live?.state === "blocked" || a.live?.state === "error",
                )
                .map((a) => {
                  const l = a.live!;
                  const who =
                    agentsOn(d).length > 1
                      ? `${appName(a.app)} (${agentLabel(a)})`
                      : appName(a.app);
                  const rt = runtimeTitle(runtimeOf(a.block));
                  const answerWhy = staleAnswerReason(hub.state, l);
                  const multiOpts = l.answerable && hasMultiOptions(l.options);
                  return l.state === "blocked" ? (
                    <div key={a.block} className={`callout callout-blocked${multiOpts ? " callout-stacked" : ""}`}>
                      <LiveIcon state="blocked" />
                      <div className="callout-body">
                        <div className="callout-head-row">
                          <strong>
                            {who} is waiting on you
                            {l.kind ? ` · ${l.kind}` : ""}
                          </strong>
                          {agentsOn(d).length > 1 && <StaleChip live={l} />}
                          {multiOpts && (
                            <>
                              <span className="spacer" />
                              <PaneButton
                                id={d.id}
                                block={a.block}
                                live={l}
                                small
                              />
                            </>
                          )}
                        </div>
                        <QuestionPicker
                          d={d}
                          live={l}
                          fallback={
                            l.msg?.trim() ? (
                              <div className="callout-msg">{l.msg}</div>
                            ) : (
                              wordlessAsk(l, a.app) && (
                                <div className="callout-msg callout-wordless">
                                  {wordlessAsk(l, a.app)}
                                </div>
                              )
                            )
                          }
                        />
                        {answerWhy && (
                          <div className="callout-stale-note">{answerWhy}</div>
                        )}
                        {multiOpts && (
                          <div className="callout-opts">
                            <AnswerButtons d={d} live={l} small />
                          </div>
                        )}
                      </div>
                      {!multiOpts && (
                        <>
                          <span className="spacer" />
                          {l.answerable ? (
                            <span className="callout-actions">
                              <AnswerButtons d={d} live={l} small />
                              <PaneButton
                                id={d.id}
                                block={a.block}
                                live={l}
                                small
                              />
                            </span>
                          ) : (
                            <PaneButton
                              id={d.id}
                              block={a.block}
                              live={l}
                              small
                              label={focusHere() ? `Answer in ${rt}` : "View pane"}
                            />
                          )}
                        </>
                      )}
                    </div>
                  ) : (
                    <div key={a.block} className="callout callout-error">
                      <LiveIcon state="error" />
                      <div>
                        <div className="callout-head-row">
                          <strong>{who} failed</strong>
                          {agentsOn(d).length > 1 && <StaleChip live={l} />}
                        </div>
                        {l.msg && <div className="callout-msg">{l.msg}</div>}
                      </div>
                    </div>
                  );
                })}
              {/* Remote Fleet v2 agents that are blocked on a prompt/question or stopped with an error. */}
              {remote
                .filter((r) => !isUnreachable(r) && (!!r.prompt || r.liveState === "blocked" || r.liveState === "error"))
                .map((r) => {
                  const ask = remotePromptAsk(d.id, r);
                  const rLive = {
                    block: r.binding,
                    runtime: "rex" as const,
                    host: `worker:${r.worker}`,
                    app: r.app ?? d.agent?.app ?? "claude-code",
                    state: r.liveState ?? "blocked",
                    rex_session: r.worker,
                    pane: r.alias,
                    remote: true,
                    worker: r.worker,
                    binding: r.binding,
                    unreachable: isUnreachable(r),
                  };
                  if (r.liveState === "error" && !ask) {
                    return (
                      <div key={r.binding} className="callout callout-error">
                        <LiveIcon state="error" />
                        <div>
                          <div className="callout-head-row">
                            <strong>
                              {r.alias} on {r.worker} failed
                            </strong>
                          </div>
                        </div>
                        <span className="spacer" />
                        <PaneButton id={d.id} block={r.binding} live={rLive} small />
                      </div>
                    );
                  }
                  const isQuestion = !ask && (r.prompt?.kind === "question" || r.liveState === "blocked");
                  return (
                    <div key={r.binding} className="callout callout-blocked">
                      <LiveIcon state="blocked" />
                      <div>
                        <div className="callout-head-row">
                          <strong>
                            {r.alias} on {r.worker} is waiting on you
                            {r.prompt?.kind ? ` · ${r.prompt.kind}` : ""}
                          </strong>
                        </div>
                        {ask && <PromptCard key={`${ask.binding}:${ask.generation}`} p={ask} />}
                        {isQuestion && (
                          <QuestionPicker
                            d={d}
                            binding={r.binding}
                            fallback={r.prompt?.words && <div className="callout-msg">{r.prompt.words}</div>}
                          />
                        )}
                      </div>
                      <span className="spacer" />
                      <PaneButton id={d.id} block={r.binding} live={rLive} small />
                    </div>
                  );
                })}

              {(hub.state?.messages ?? [])
                .filter((m) => m.docket === d.id)
                .map((m) => (
                  <MessageCard key={m.id} m={m} />
                ))}
              <DocketUsageBar
                docketId={d.id}
                usage={usageOverride ?? d.usage ?? data.usage ?? null}
                onUpdated={(next) => {
                  setUsageOverride(next);
                  reload();
                }}
              />
              <ReviewPanel d={d} />
              <BuildPanel d={d} />
              <DocketLineagesPanel d={d} />
              <RunsPanel d={d} />
              <DocketEffectsPanel d={d} />
              {!phone && <SubagentsSection d={d} />}
              {phone && <div className="m-dock-mark" />}

              {(() => {
                const knownIds = ALL_DOCKET_TABS.map((t) => t.id);
                const orderedIds: DocketTabId[] = [
                  ...prefs.desktop.docket_tabs.filter((t): t is DocketTabId =>
                    knownIds.includes(t),
                  ),
                  ...knownIds.filter(
                    (t) => !prefs.desktop.docket_tabs.includes(t),
                  ),
                ];
                const hiddenSet = new Set(prefs.desktop.docket_hidden_tabs);
                const eligible = orderedIds.filter((t) =>
                  d.protocol === "call" ? t !== "intent" : true,
                );
                const visibleIds = eligible.filter((t) => !hiddenSet.has(t));
                const shownIds: DocketTabId[] =
                  visibleIds.length > 0 ? visibleIds : ["activity"];
                const activeTab: DocketTabKey = shownIds.includes(sectionTab)
                  ? sectionTab
                  : shownIds[0];

                const moveTab = (tabId: DocketTabId, delta: -1 | 1) => {
                  const idx = orderedIds.indexOf(tabId);
                  const nextIdx = idx + delta;
                  if (idx < 0 || nextIdx < 0 || nextIdx >= orderedIds.length)
                    return;
                  const next = [...orderedIds];
                  [next[idx], next[nextIdx]] = [next[nextIdx], next[idx]];
                  saveUi({ docket_tabs: next });
                };

                const toggleHidden = (tabId: DocketTabId) => {
                  const nextHidden = new Set(hiddenSet);
                  if (nextHidden.has(tabId)) {
                    nextHidden.delete(tabId);
                  } else {
                    const remaining = orderedIds.filter(
                      (t) => !nextHidden.has(t) && t !== tabId,
                    );
                    if (remaining.length === 0) return;
                    nextHidden.add(tabId);
                  }
                  saveUi({ docket_hidden_tabs: [...nextHidden] });
                };

                const renderTabButton = (tabId: DocketTabId) => {
                  const label =
                    ALL_DOCKET_TABS.find((t) => t.id === tabId)?.label ?? tabId;
                  return (
                    <button
                      key={tabId}
                      role="tab"
                      aria-selected={!agentsNow && activeTab === tabId}
                      className={`docket-tab${!agentsNow && activeTab === tabId ? " on" : ""}`}
                      onClick={() => goSection(tabId)}
                    >
                      <span>{label}</span>
                      {tabId === "activity" && counts.activity > 0 && (
                        <span className="docket-tab-badge">
                          {counts.activity}
                        </span>
                      )}
                      {tabId === "intent" && counts.intent && (
                        <span
                          className="docket-tab-dot"
                          aria-label="Has intent"
                        />
                      )}
                      {tabId === "calls" && counts.calls > 0 && (
                        <span className="docket-tab-badge">{counts.calls}</span>
                      )}
                      {tabId === "decisions" && counts.decisions > 0 && (
                        <span className="docket-tab-badge">
                          {counts.decisions}
                        </span>
                      )}
                      {tabId === "verify" && counts.verifyStatus !== "none" && (
                        <span
                          className={`docket-tab-dot st-${counts.verifyStatus}`}
                          aria-label={counts.verifyStatus}
                        />
                      )}
                      {tabId === "verify" && counts.verify > 0 && (
                        <span className="docket-tab-badge">
                          {counts.verify}
                        </span>
                      )}
                      {tabId === "artifacts" && counts.artifacts > 0 && (
                        <span className="docket-tab-badge">
                          {counts.artifacts}
                        </span>
                      )}
                    </button>
                  );
                };

                return (
                  <div className="docket-tabs-bar" ref={tabsMenuRef}>
                    <div
                      className="docket-tabs"
                      role="tablist"
                      aria-label="Docket sections"
                    >
                      {shownIds.flatMap((t, i) => {
                        const button = renderTabButton(t);
                        // A phone's own section, second: in sight without scrolling the tabs.
                        if (i > 0 || !phone || !agentsHere) return [button];
                        return [
                          button,
                          <button
                            key="agents"
                            role="tab"
                            aria-selected={agentsNow}
                            className={`docket-tab${agentsNow ? " on" : ""}`}
                            onClick={() => goSection("agents")}
                          >
                            <span>Agents</span>
                            {(d.agents?.length ?? 0) > 1 && <span className="docket-tab-badge">{d.agents!.length}</span>}
                          </button>,
                        ];
                      })}
                    </div>
                    {!phone && (
                      <div className="docket-tabs-custom">
                        <button
                          type="button"
                          className={`btn btn-small btn-ghost docket-tabs-custom-btn${tabsMenuOpen ? " on" : ""}`}
                          aria-haspopup="dialog"
                          aria-expanded={tabsMenuOpen}
                          title="Customize docket tabs"
                          onClick={() => setTabsMenuOpen((o) => !o)}
                        >
                          <IconDisplay size={13} />
                        </button>
                        {tabsMenuOpen && (
                          <div
                            className="docket-tabs-pop"
                            role="dialog"
                            aria-label="Customize docket tabs"
                          >
                            <div className="docket-tabs-pop-head">
                              <span>Docket tabs</span>
                              <button
                                type="button"
                                className="link-btn"
                                onClick={() =>
                                  saveUi({
                                    docket_tabs: [
                                      ...DEFAULT_DESKTOP_PREFS.docket_tabs,
                                    ],
                                    docket_hidden_tabs: [],
                                  })
                                }
                              >
                                Reset
                              </button>
                            </div>
                            <div className="docket-tabs-pop-list">
                              {orderedIds.map((tabId, idx) => {
                                const label =
                                  ALL_DOCKET_TABS.find((t) => t.id === tabId)
                                    ?.label ?? tabId;
                                const isVisible = !hiddenSet.has(tabId);
                                const isLastVisible =
                                  isVisible &&
                                  orderedIds.filter((t) => !hiddenSet.has(t))
                                    .length <= 1;
                                return (
                                  <div
                                    key={tabId}
                                    className="docket-tabs-pop-row"
                                  >
                                    <label className="docket-tabs-pop-check">
                                      <input
                                        type="checkbox"
                                        checked={isVisible}
                                        disabled={isLastVisible}
                                        onChange={() => toggleHidden(tabId)}
                                      />
                                      <span>{label}</span>
                                    </label>
                                    <span className="docket-tabs-pop-move">
                                      <button
                                        type="button"
                                        className="icon-btn"
                                        aria-label={`Move ${label} up`}
                                        disabled={idx === 0}
                                        onClick={() => moveTab(tabId, -1)}
                                      >
                                        <IconUp size={12} />
                                      </button>
                                      <button
                                        type="button"
                                        className="icon-btn"
                                        aria-label={`Move ${label} down`}
                                        disabled={idx === orderedIds.length - 1}
                                        onClick={() => moveTab(tabId, 1)}
                                      >
                                        <IconDown size={12} />
                                      </button>
                                    </span>
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                );
              })()}

              <div className="docket-tab-panel" role="tabpanel">
                {agentsNow && (
                  <>
                    <PhoneAgents
                      d={d}
                      entries={entries}
                      onPick={(block) => {
                        // That agent's activity, from its newest.
                        places.forget("activity");
                        setFeed({ ...NO_FILTER, block });
                        goSection("activity");
                      }}
                    />
                    <SubagentsSection d={d} fold />
                  </>
                )}
                {!agentsNow && sectionTab === "activity" && phone && (
                  <PhoneFeed
                    d={d}
                    entries={entries}
                    body={body}
                    filter={feed}
                    setFilter={setFeed}
                    reader={`${hub.state?.owner ?? ""} ${hub.state?.team?.workspace?.you ?? ""}`}
                    line={(e, look, onRead, find) => (
                      <Activity
                        e={e}
                        d={d}
                        entries={entries}
                        owner={hub.state?.owner || "you"}
                        me={hub.state?.team?.workspace?.you}
                        onOpen={setViewing}
                        onCheck={setCheckOut}
                        look={look}
                        onRead={onRead}
                        find={find}
                      />
                    )}
                  >
                    <Composer ref={composerRef} d={d} onDone={reload} />
                  </PhoneFeed>
                )}
                {sectionTab === "activity" && !phone && (
                  <>
                    <div className="activity-head">
                      <span>Activity</span>
                      {(d.agents?.length ?? 0) > 1 && (
                        <span
                          className="act-agents"
                          role="group"
                          aria-label="Show one agent's activity"
                        >
                          <button
                            className={`act-agent-chip${only ? "" : " on"}`}
                            onClick={() => setOnly(null)}
                          >
                            All
                          </button>
                          {d.agents!.map((a) => (
                            <button
                              key={a.block}
                              className={`act-agent-chip${only === a.block ? " on" : ""}`}
                              onClick={() =>
                                setOnly(only === a.block ? null : a.block)
                              }
                              title={`${appName(a.app)} in ${runtimeTitle(runtimeOf(a.block))}${a.on ? "" : `, left${a.left ? `: ${a.left}` : ""}`}`}
                            >
                              <AppAvatar app={a.app} size={13} />{" "}
                              {agentLabel(a)}
                            </button>
                          ))}
                        </span>
                      )}
                      <span className="spacer" />
                      <button
                        className={`verify-chip ${verify.ok ? "ok" : "bad"}`}
                        onClick={() => setRecord(true)}
                        title={
                          verify.ok
                            ? `Every entry's id, chain link and signature checks. Head ${verify.head}. Open the record.`
                            : verify.problems.join("\n")
                        }
                      >
                        <IconShield size={13} />{" "}
                        {verify.ok
                          ? `Verified · ${verify.entries} signed`
                          : "Record doesn't check"}
                      </button>
                    </div>
                    <div className="activity">
                      {!earlier && entries.length > 200 && (
                        <button
                          className="btn btn-small btn-ghost act-earlier"
                          onClick={() => setEarlier(true)}
                        >
                          Show {entries.length - 150} earlier entries
                        </button>
                      )}
                      {(earlier || entries.length <= 200
                        ? entries
                        : entries.slice(-150)
                      )
                        .filter((e) => !only || entryBlock(e) === only)
                        .map((e) => (
                          <Activity
                            key={e.seq}
                            e={e}
                            d={d}
                            entries={entries}
                            owner={hub.state?.owner || "you"}
                            me={hub.state?.team?.workspace?.you}
                            onOpen={setViewing}
                            onCheck={setCheckOut}
                          />
                        ))}
                    </div>
                    <Composer ref={composerRef} d={d} remote={remote} onReloadRemote={reloadRemote} onDone={reload} />
                  </>
                )}
                {!agentsNow && sectionTab === "intent" && d.protocol !== "call" && (
                  <IntentSection d={d} entries={entries} onSaved={reload} />
                )}
                {!agentsNow && sectionTab === "calls" && (
                  <CallsSection
                    d={d}
                    calls={data.calls ?? []}
                    entries={entries}
                    reload={reload}
                    onAdd={callable(d) ? () => setAddingCall(true) : undefined}
                  />
                )}
                {!agentsNow && sectionTab === "decisions" && (
                  <DecisionsSection
                    decisions={data.decisions ?? []}
                    docket={d.id}
                    repo={ev?.repo ?? null}
                    showEmpty
                  />
                )}
                {!agentsNow && sectionTab === "verify" && (
                  <VerifySection
                    d={d}
                    ev={ev}
                    verify={verify}
                    onCheck={setCheckOut}
                    onOpenRecord={() => setRecord(true)}
                  />
                )}
                {!agentsNow && sectionTab === "artifacts" &&
                  (counts.artifacts > 0 ? (
                    <ArtifactsSection entries={entries} onOpen={setViewing} />
                  ) : (
                    <section className="artifacts">
                      <div className="empty-inline">
                        <span className="empty-inline-text">
                          No artifacts yet
                        </span>
                      </div>
                    </section>
                  ))}
              </div>
            </div>
          </div>

          {phone
            ? details && (
                <Sheet
                  title={`${d.id} · Details`}
                  onClose={() => setDetails(false)}
                  className="details-sheet"
                >
                  {aside}
                </Sheet>
              )
            : inspector && aside}
        </div>
      )}
      {menu.node}
      {addingCall && d && (
        <NewCallModal
          docket={d.id}
          onClose={() => setAddingCall(false)}
          onAdded={reload}
        />
      )}
      {viewing && (
        <ArtifactViewer
          key={viewing.seq}
          e={viewing}
          docket={d.id}
          entries={data?.entries ?? []}
          onOpen={setViewing}
          onClose={() => setViewing(null)}
        />
      )}
      {checkOut && (
        <CheckOutput c={checkOut} onClose={() => setCheckOut(null)} />
      )}
      {record && <RecordViewer d={d} onClose={() => setRecord(false)} />}
      {linking !== false && (
        <LinearModal
          title={`Link a Linear issue to ${d.id}`}
          busy={linking || null}
          onClose={() => setLinking(false)}
          onPick={(i) => {
            setLinking(i.identifier);
            post(`/api/dockets/${d.id}/linear`, { key: i.identifier }).then(
              () => {
                setLinking(false);
                toast(
                  `${d.id} linked to ${i.identifier}${d.intent ? "" : ": its description is the intent"}`,
                );
                reload();
              },
              (e: Error) => (setLinking(false), toast(e.message, "error")),
            );
          }}
        />
      )}
    </div>
  );
}

/** A docket's agents, when it has several: each on its own line, to open, with the ones that left folded away. */
function AgentsProp({ d, remote = [] }: { d: Docket; remote?: RemoteAgent[] }) {
  const hub = useHub();
  const pane = usePane();
  // A shared docket's teammates' agents are on their Macs: the Team section lists them.
  const me = hub.state?.team?.workspace?.you;
  const mine = (a: DocketAgent) => !a.member || a.member === me;
  const on = liveAgents(d)
    .concat(agentsOn(d).filter((a) => !a.live))
    .filter(mine);
  const left = (d.agents ?? []).filter((a) => !a.on && mine(a));
  const [earlier, setEarlier] = useState(false);
  const row = (a: DocketAgent) => {
    const ra = remoteForAgent(a, remote);
    const state = a.live?.state ?? (ra ? remoteLiveIcon(ra) : undefined);
    const rt = runtimeTitle(runtimeOf(a.block));
    const reason = staleReason(hub.state, a.live);
    return (
      <button
        key={a.block}
        className="prop-btn da-row"
        disabled={!a.live || !!reason}
        onClick={() => !reason && pane.act(d.id, a.block)}
        title={
          reason ??
          (a.live
            ? `${focusHere() ? `Open ${a.rex_session} / ${a.pane} in ${rt}` : "View the pane"}${a.addr ? `\nMessage it: wh send --to ${a.addr}` : ""}`
            : ra
              ? remoteInspectorWords(ra)
              : `Not running${a.left ? `: ${a.left}` : ""}`)
        }
      >
        <AppAvatar app={a.app} size={16} />
        <span className="prop-text">
          {agentLabel(a)}
          <span className="muted">
            {" "}
            · {appName(a.app)} · {ra ? ra.worker : rt}
          </span>
          <span className={`da-state live-${state || "gone"}`}>
            <LiveIcon state={state ?? "idle"} size={11} />{" "}
            {a.live
              ? `${liveWord(a.live.state)}${a.live.since ? ` · ${ago(a.live.since)}` : ""}`
              : ra
                ? remoteInspectorWords(ra)
                : a.left
                  ? `Left · ${a.left}`
                  : "Not running"}
            <StaleChip live={a.live} />
          </span>
        </span>
      </button>
    );
  };
  return (
    <>
      <Prop label="Agents">
        <span className="agent-list">
          {on.map(row)}
          {canStartAgent(d) && (
            <button
              className="prop-btn muted"
              onClick={() => hub.setDialog({ kind: "agent", id: d.id })}
              title={`Start another agent on this docket, in a new ${spawnRuntime(hub.state)} pane`}
            >
              <IconAgents size={14} /> {startLabel(d)}
            </button>
          )}
          {left.length > 0 && (
            <button
              className="prop-btn muted small"
              onClick={() => setEarlier((e) => !e)}
              aria-expanded={earlier}
            >
              {earlier ? "Hide" : "Earlier"} · {left.length} left
            </button>
          )}
          {earlier && left.map(row)}
        </span>
      </Prop>
    </>
  );
}

const DIFF_EVERY = 15_000;

/** The docket's code changes, counted: a click opens them (Changes.tsx). Only
 * on a docket whose code is on this Mac: a Build's or Review's worktree, or
 * the folder its agent works in. */
function ChangesProp({ d }: { d: Docket }) {
  const [v, setV] = useState<DiffView | null>(null);
  const [gone, setGone] = useState(false);
  const local = !d.shared_from;
  // Read again as the docket moves on, but at most every 15 seconds: each
  // read is a git diff on the hub, and a busy agent's docket moves often.
  const last = useRef<{ id: string; at: number }>({ id: "", at: 0 });
  // A read lands while this is the docket shown, even if it moved on meanwhile.
  const shown = useRef<string | null>(d.id);
  useEffect(() => {
    shown.current = d.id;
    return () => void (shown.current = null);
  }, [d.id]);
  useEffect(() => {
    if (!local) return;
    const id = d.id;
    const read = () => {
      last.current = { id, at: Date.now() };
      get<DiffView>(diffPath(id, { stat: true })).then(
        (x) => shown.current === id && (setV(x), setGone(false)),
        () => shown.current === id && setGone(true),
      );
    };
    const wait =
      last.current.id === id ? last.current.at + DIFF_EVERY - Date.now() : 0;
    if (wait <= 0) return void read();
    const t = window.setTimeout(read, wait);
    return () => window.clearTimeout(t);
  }, [d.id, d.updated_at, local]);
  if (!local || gone || !v) return null;
  const n = v.files.length;
  return (
    <Prop label="Changes">
      <a
        className="prop-btn"
        href={`#/d/${d.id}/changes`}
        title={`${v.from.label} → ${v.to.label} (D)`}
      >
        <IconCode size={14} />
        <span className="prop-text">
          {n ? (
            <>
              <span className="ch-add">+{v.added}</span>{" "}
              <span className="ch-del">−{v.removed}</span>
              <span className="muted">
                {" "}
                · {n} file{n === 1 ? "" : "s"}
              </span>
            </>
          ) : (
            <span className="muted">No changes</span>
          )}
        </span>
      </a>
    </Prop>
  );
}

function Prop({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="prop">
      <span className="prop-label">{label}</span>
      <span className="prop-value">{children}</span>
    </div>
  );
}

// ---- the activity feed ----

type ActivityProps = {
  e: EntryView;
  d: Docket;
  entries: EntryView[];
  owner: string;
  me?: string;
  onOpen: (e: EntryView) => void;
  onCheck: (c: CheckRun) => void;
  /** On a phone (src/PhoneFeed.tsx): a short row that opens with `onRead`, or whole. */
  look?: FeedLook;
  onRead?: (e: EntryView) => void;
  /** The words looked for, marked in a row. */
  find?: string;
};

/** What of a docket an entry's line reads: its id, and who its agents are (not their live state, which moves all the time). */
const agentsKeys = new WeakMap<Docket, string>();
function agentsKey(d: Docket): string {
  let k = agentsKeys.get(d);
  if (k === undefined) {
    k = JSON.stringify([
      d.id,
      d.agent ?? null,
      (d.agents ?? []).map((a) => [
        a.block,
        a.app,
        a.role ?? null,
        a.pane ?? null,
        a.cwd ?? null,
      ]),
    ]);
    agentsKeys.set(d, k);
  }
  return k;
}

/** An entry's line renders again only when something it shows changed: the
 * entry, who the docket's agents are, or, for one that shows other entries
 * (an image it carries, one it's compared with), the entries. Ages move on
 * with the clock. */
function sameActivity(a: ActivityProps, b: ActivityProps): boolean {
  if (
    a.e !== b.e ||
    a.owner !== b.owner ||
    a.me !== b.me ||
    a.onOpen !== b.onOpen ||
    a.onCheck !== b.onCheck ||
    a.look !== b.look ||
    a.onRead !== b.onRead ||
    a.find !== b.find
  )
    return false;
  if (a.d !== b.d && agentsKey(a.d) !== agentsKey(b.d)) return false;
  const reads = b.e.kind === "artifact" || Array.isArray(b.e.data?.images);
  return !reads || a.entries === b.entries;
}

const Activity = memo(ActivityLine, sameActivity);

function ActivityLine({
  e,
  d,
  entries,
  owner,
  me,
  onOpen,
  onCheck,
  look,
  onRead,
  find = "",
}: ActivityProps) {
  useClock();
  // On a shared docket, whose it is: a teammate's (`sam`, `hub@sam`,
  // `codex@sam`) is named for them, never "You".
  const mate = mateOf(e.actor, d.id, me);
  const youName = mate && e.actor.type === "person" ? mate : "You";
  // A row names an agent by what it's there for: on a docket with thirty, "Claude Code" says nothing.
  const row = look === "row";
  const rowAgent = row && (d.agents?.length ?? 0) > 1 ? agentOfEntry(d, e) : undefined;
  const actorApp =
    (mate ? `${mate}'s ` : "") +
    (rowAgent && e.actor.type === "agent" ? agentLabel(rowAgent) : appName(String(e.actor.id).split("@")[0]));
  // The entry's own agent, on a docket that's had several; named by its role or pane.
  const who = agentOfEntry(d, e);
  const several = (d.agents?.length ?? 0) > 1;
  const agent =
    (mate ? `${mate}'s ` : "") +
    (several && who
      ? row
        ? agentLabel(who)
        : `${appName(who.app)} (${agentLabel(who)})`
      : appName(who?.app));
  const time = (
    <span
      className="act-time"
      title={`${stamp(e.at)}\n#${e.seq} · ${e.mark}, by ${e.actor?.id || "?"}\n${e.id}`}
    >
      {row ? clockOf(e.at) : agoLong(e.at)}
    </span>
  );
  const mark = <span className={`act-mark mark-${e.mark}`}>{e.mark}</span>;
  const sys = (avatar: ReactNode, text: ReactNode, tone = "") => (
    <div className={`act act-sys${tone ? ` tone-${tone}` : ""}`}>
      <span className="act-avatar">{avatar}</span>
      <span className="act-text">
        {text}
        {!row && (
          <>
            {" "}
            <span className="act-dot">·</span> {time}
          </>
        )}
      </span>
      {/* A row is one line: its time stays, whatever the words take. */}
      {row ? time : mark}
    </div>
  );
  // The images an entry carries (src/images.rs), shown under what it says.
  const carried = entryImages(e, entries);
  const comment = (
    avatar: ReactNode,
    name: ReactNode,
    verb: string,
    body: string,
    tone = "",
    images = true,
  ) => row ? (
    <button type="button" className={`fd-row${tone ? ` tone-${tone}` : ""}`} onClick={() => onRead?.(e)}>
      <span className="fd-avatar">{avatar}</span>
      <span className="fd-main">
        <span className="fd-head">
          <strong>{name}</strong>
          {/* Most of a long record is turns: their words say it. */}
          {e.kind !== "turn" && <span className="fd-verb">{verb}</span>}
          <span className="spacer" />
          {time}
        </span>
        <span className="fd-text">
          {marked(previewOf(body, find), find).map((r, i) => (r.hit ? <mark key={i}>{r.text}</mark> : r.text))}
        </span>
      </span>
      <RowPic items={carried} />
    </button>
  ) : (
    <div className={`act act-comment${tone ? ` tone-${tone}` : ""}`}>
      <div className="act-card">
        <div className="act-card-head">
          {avatar}
          <strong>{name}</strong>
          <span className="muted">{verb}</span>
          <span className="act-dot">·</span>
          {time}
          <span className="spacer" />
          {mark}
        </div>
        {look === "full" ? (
          <Prose text={body} images={images} />
        ) : (
          <Clamp>
            <Prose text={body} images={images} />
          </Clamp>
        )}
        <Thumbs items={carried} onOpen={onOpen} />
      </div>
    </div>
  );
  const you =
    mate && e.actor.type === "person" ? (
      <PersonDot handle={mate} />
    ) : (
      <PersonAvatar name={owner} size={18} />
    );
  const hubA = <HubAvatar size={18} />;
  const app = <AppAvatar app={who?.app} size={18} />;
  const data = e.data || {};

  switch (e.kind) {
    case "share":
      return sys(
        you,
        <>
          <b>{youName}</b> shared this docket with the team
          {data.local ? (
            <>
              {" "}
              from <span className="mono-s">{data.local}</span>
            </>
          ) : null}
        </>,
      );
    case "people": {
      const h = data.handle as string | undefined;
      const self = h && h === e.actor.id;
      const them = h === me ? "you" : h;
      const text = !h ? (
        <>
          let {data.answer === "members" ? "anyone on it" : "only owners"}{" "}
          answer its agents' questions
        </>
      ) : data.action === "remove" ? (
        self ? (
          <>left this docket</>
        ) : (
          <>took {them} off this docket</>
        )
      ) : self ? (
        <>joined as {data.role === "owner" ? "an owner" : "a member"}</>
      ) : (
        <>
          made {them} {data.role === "owner" ? "an owner" : "a member"}
        </>
      );
      return sys(
        you,
        <>
          <b>{youName}</b> {text}
        </>,
      );
    }
    case "trust": {
      const t =
        data.teammate === me
          ? "your"
          : data.teammate
            ? `${data.teammate}'s`
            : null;
      const parts: ReactNode[] = [];
      if (t)
        parts.push(
          <span key="t">
            {data.on === false ? (
              <>asks before letting {t} agents' messages in</>
            ) : (
              <>lets {t} agents' messages in</>
            )}
          </span>,
        );
      if (typeof data.private_prompts === "boolean")
        parts.push(
          <span key="p">
            {data.private_prompts
              ? "keeps their prompts here private"
              : "shares their prompts here"}
          </span>,
        );
      return sys(
        you,
        <>
          <b>{youName}</b>{" "}
          {parts.reduce<ReactNode[]>(
            (a, p, i) => (i ? [...a, " and ", p] : [p]),
            [],
          )}
        </>,
      );
    }
    case "open":
      if (data.protocol === "review")
        return sys(
          <IconPR size={16} />,
          <>
            <b>Wheelhouse</b> opened this Review docket
            {data.review?.key ? <> for {data.review.key}</> : null}
          </>,
        );
      return data.protocol === "agent"
        ? sys(
            hubA,
            <>
              <b>Wheelhouse</b> picked up {agent}
              {who?.cwd ? (
                <>
                  {" "}
                  in{" "}
                  <span className="act-path" title={who.cwd}>
                    {shortPath(who.cwd)}
                  </span>
                </>
              ) : null}
            </>,
          )
        : e.actor.type === "person"
          ? sys(
              you,
              <>
                <b>{youName}</b> opened this docket
              </>,
            )
          : sys(
              hubA,
              <>
                <b>Wheelhouse</b> opened this docket
              </>,
            );
    case "claim": {
      if (data.source === "rex-reviewer")
        return sys(
          hubA,
          <>
            <b>rex-reviewer</b> started its {data.role}
            {data.round ? ` for round ${data.round}` : ""}
          </>,
        );
      if (data.source === "wheelhouse" && data.role)
        return sys(
          hubA,
          <>
            <b>Wheelhouse</b> {data.round ? "started" : "found"} the {data.role}
            {data.round ? ` for round ${data.round}` : ""}
          </>,
        );
      if (data.source === "wheelhouse")
        return sys(
          hubA,
          <>
            <b>Wheelhouse</b> started {agent} in{" "}
            {runtimeTitle(
              runtimeOf((data.agent as { block?: string } | undefined)?.block),
            )}
            's wheelhouse session
          </>,
        );
      if (data.source === "join")
        return sys(
          app,
          <>
            <b>{agent}</b> joined this docket
            {data.role ? <> as {data.role}</> : null}, from{" "}
            {runtimeTitle(
              runtimeOf((data.agent as { block?: string } | undefined)?.block),
            )}
          </>,
        );
      if (data.source === "leave") return null;
      const s = (
        <span className="mono-s">{String(data.session || "").slice(0, 8)}</span>
      );
      const src = data.source;
      return sys(
        hubA,
        src === "resume" ? (
          <>
            <b>{agent}</b> resumed session {s}
          </>
        ) : src === "clear" ? (
          <>
            <b>{agent}</b> cleared into session {s}
          </>
        ) : (
          <>
            <b>{agent}</b> started session {s}
          </>
        ),
      );
    }
    case "question":
      return comment(
        e.actor.type === "agent" ? (
          <AppAvatar app={String(e.actor.id).split("@")[0]} size={18} />
        ) : (
          you
        ),
        e.actor.type === "agent" ? actorApp : youName,
        `asked ${data.to === "me" ? "you" : data.to}${data.subject ? ` · ${data.subject}` : ""} (#${data.message})`,
        `${e.body || ""}\n\nOptions: ${(data.options || []).join(" · ")}`,
        "ask",
      );
    case "proposal":
      return comment(
        <AppAvatar app="claude-code" size={18} />,
        "Listener",
        `proposed #${data.n}`,
        `${e.body || ""}\n\n> ${String(data.quote || "").replace(/\n/g, " ")}`,
        "",
        false,
      );
    case "decision":
      if (data.proposal != null)
        return sys(
          you,
          <>
            <b>{youName}</b> {data.choice === "Apply" ? "applied" : "ignored"} #
            {data.proposal}
            {data.applied?.docket ? (
              <>
                {" "}
                to{" "}
                <a className="act-link" href={`#/d/${data.applied.docket}`}>
                  {data.applied.docket}
                </a>
              </>
            ) : null}
            {data.edited ? ", edited" : ""}
          </>,
        );
      if (data.via === "composer")
        return comment(
          you,
          youName,
          `decided${data.subject ? ` · ${data.subject}` : ""}`,
          `**${data.choice}**`,
          "you",
        );
      return comment(
        e.actor.type === "person" ? (
          you
        ) : (
          <AppAvatar app={String(e.actor.id).split("@")[0]} size={18} />
        ),
        e.actor.type === "person" ? youName : actorApp,
        `chose “${data.choice}” (#${data.replies_to})`,
        e.body && e.body !== data.choice ? e.body : `**${data.choice}**`,
        e.actor.type === "person" ? "you" : "",
      );
    case "note":
      if (data.message) {
        const writer = e.actor.type === "agent" ? actorApp : youName;
        const verb = data.replies_to
          ? `replied to #${data.replies_to}`
          : data.to === "me"
            ? `wrote to you${data.subject ? ` · ${data.subject}` : ""}`
            : `wrote to ${data.to}`;
        return comment(
          e.actor.type === "agent" ? (
            <AppAvatar app={String(e.actor.id).split("@")[0]} size={18} />
          ) : (
            you
          ),
          writer,
          verb,
          e.body || "",
          e.actor.type === "person" ? "you" : "",
        );
      }
      // Another Mac's words: its sending, its delivery as the agent took it,
      // or words that may be its. Never yours.
      if (
        data.via === "prompt" &&
        (data.from === "fleet" || data.from === "unsure")
      ) {
        const node = String(data.node || "Another Mac");
        if (data.from === "unsure")
          return comment(
            hubA,
            "Wheelhouse",
            `asked ${agent}, perhaps in another Mac's words`,
            e.body || "",
          );
        return data.delivered
          ? comment(hubA, `${node}'s message`, `reached ${agent}`, e.body || "")
          : comment(hubA, node, `asked ${agent}`, e.body || "");
      }
      if (data.via === "prompt") {
        // The images' paths are for the agent; the thumbnails are just above, where they were kept.
        const p = splitImageBlock(e.body || "");
        return comment(
          you,
          youName,
          `asked ${agent}${p.images ? ` · with ${p.images === 1 ? "an image" : `${p.images} images`}` : ""}`,
          p.text,
          "you",
        );
      }
      // A comment on a diff's lines (src/comments.rs): where, then what it says, and the code it's on.
      if (data.via === "diff" && data.diff) {
        const place = commentPlace(data.diff);
        const ex = data.diff.excerpt ? String(data.diff.excerpt) : "";
        const fence = fenceFor(ex);
        const code = ex ? `\n\n${fence}\n${ex}\n${fence}` : "";
        return comment(
          e.actor.type === "agent" ? app : you,
          e.actor.type === "agent" ? agent : youName,
          `commented on ${place}`,
          `${e.body || ""}${code}`,
          e.actor.type === "person" ? "you" : "",
        );
      }
      if (data.via === "message")
        return comment(hubA, "rex-inbox", "delivered a message", e.body || "");
      if (e.actor.type === "agent")
        return comment(app, agent, "noted", e.body || "");
      // Where a docket's work went, which the hub wrote down itself: never yours.
      // (A note relayed from another Mac carries `by`, and stays whoever wrote it.)
      if (e.actor.type === "hub" && data.via === "pen") return comment(hubA, "Wheelhouse", "noted", e.body || "");
      return comment(you, youName, "noted", e.body || "", "you");
    case "turn":
      if (!e.body)
        return sys(
          app,
          <>
            <b>{agent}</b> finished a turn
            {data.state && data.state !== "done" ? ` (${data.state})` : ""}
          </>,
        );
      return comment(app, agent, "finished a turn", e.body, "agent");
    case "intent": {
      // The agent that wrote it, which may not be the docket's own.
      const writer = String(e.actor.id).split("@")[0];
      const by =
        data.source === "linear" ? (
          <>
            <b>Linear</b> set the intent from {data.key}'s description
            {data.taken_by ? " (taken by you)" : ""}
          </>
        ) : data.source === "review" ? (
          <>
            <b>Wheelhouse</b> wrote the intent from the PR
            {data.linear?.length ? <> and {data.linear.join(", ")}</> : null}
          </>
        ) : (
          <>
            <b>
              {e.actor.type === "person"
                ? youName
                : e.actor.type === "agent"
                  ? appName(writer)
                  : "Wheelhouse"}
            </b>{" "}
            {e.actor.type === "person" ? "updated" : "proposed"} the intent
          </>
        );
      return sys(
        data.source === "linear" ? (
          <IconIssue size={16} />
        ) : e.actor.type === "person" ? (
          you
        ) : data.source === "review" ? (
          hubA
        ) : (
          <AppAvatar app={writer} size={18} />
        ),
        by,
        "intent",
      );
    }
    case "link":
      if (data.kind === "linear" && e.actor.type !== "person") {
        const how: Record<string, string> = {
          linkback: "Linear links it to the PR",
          closes: "the PR closes it",
          refs: "the PR is part of it",
          branch: "named in the branch",
          title: "named in the PR's title",
        };
        return sys(
          <IconIssue size={16} />,
          <>
            <b>Wheelhouse</b> linked{" "}
            {data.url ? (
              <a
                className="act-link"
                href={data.url}
                target="_blank"
                rel="noreferrer"
              >
                {data.key}
              </a>
            ) : (
              data.key
            )}
            {data.title ? <> · {data.title}</> : null}
            {how[data.how] ? (
              <span className="muted">: {how[data.how]}</span>
            ) : null}
          </>,
        );
      }
      if (data.kind === "linear")
        return sys(
          you,
          <>
            <b>{youName}</b> linked{" "}
            <a
              className="act-link"
              href={data.url}
              target="_blank"
              rel="noreferrer"
            >
              {data.key}
            </a>{" "}
            {data.title ? <>· {data.title}</> : null}
          </>,
        );
      if (data.kind === "github-pr")
        return sys(
          <IconPR size={16} />,
          <>
            Following{" "}
            <a
              className="act-link"
              href={data.url}
              target="_blank"
              rel="noreferrer"
            >
              {data.key}
            </a>{" "}
            on GitHub
          </>,
        );
      if (data.kind === "github-review")
        return sys(
          <IconPR size={16} />,
          <>
            Round {data.round}'s review is{" "}
            <a
              className="act-link"
              href={data.url}
              target="_blank"
              rel="noreferrer"
            >
              on GitHub
            </a>
          </>,
          "approved",
        );
      return sys(hubA, <>Linked {e.body}</>);
    case "observed":
      if (data.what === "run") {
        const line = runLine(data, runAliases(entries).get(data.run));
        return line ? sys(hubA, <>{line}</>) : null;
      }
      if (data.what === "listen")
        return sys(
          hubA,
          <>{e.body}</>,
          data.state === "failed" ? "error" : undefined,
        );
      if (data.what === "review" && data.source === "wheelhouse") return null;
      if (data.what === "review-event") {
        const tone =
          data.event === "posted"
            ? "approved"
            : data.event === "dismissed" || data.event === "post-refused"
              ? "denied"
              : data.event === "merged"
                ? "approved"
                : undefined;
        return sys(<IconPR size={16} />, <>{e.body}</>, tone);
      }
      if (data.what === "review-attention")
        return sys(
          <LiveIcon
            state={
              data.kind === "ready" || data.kind === "blocked"
                ? "blocked"
                : "error"
            }
            size={16}
          />,
          <>{e.body}</>,
          data.kind === "ready" || data.kind === "blocked"
            ? "blocked"
            : "error",
        );
      if (data.what === "review") {
        const r = data.review || {};
        const bits = [
          r.round && `round ${r.round}`,
          r.phase && r.state === "reviewing" ? r.phase : r.state,
          r.verdict && r.verdict.replace("_", " ").toLowerCase(),
          r.merge_risk && `risk ${r.merge_risk}`,
        ].filter(Boolean);
        return sys(
          hubA,
          <>
            <b>rex-reviewer</b> · {r.key}: {bits.join(" · ")}
            {r.review_url ? (
              <>
                {" "}
                ·{" "}
                <a
                  className="act-link"
                  href={r.review_url}
                  target="_blank"
                  rel="noreferrer"
                >
                  the review
                </a>
              </>
            ) : null}
          </>,
        );
      }
      if (data.what === "linear-comment")
        return comment(
          <IconIssue size={18} />,
          data.author || "Someone",
          "commented in Linear",
          e.body || "",
          "linear",
        );
      if (data.what === "linear") {
        const i = data.issue || {};
        const changed: string[] = data.changed || [];
        if (!changed.length)
          return sys(
            <IconIssue size={16} />,
            <>
              <b>Linear</b>: {i.key} is {i.state ?? "open"}
              {i.assignee ? `, assigned to ${i.assignee}` : ""}
            </>,
          );
        const parts = changed.map((c) =>
          c === "state"
            ? `${data.from?.state ?? "?"} → ${i.state}`
            : c === "title"
              ? `title “${i.title}”`
              : c === "assignee"
                ? `assigned to ${i.assignee ?? "no one"}`
                : c === "priority"
                  ? `priority ${i.priority ?? "none"}`
                  : "description changed",
        );
        return sys(
          <IconIssue size={16} />,
          <>
            <b>Linear</b> · {i.key}: {parts.join(" · ")}
          </>,
        );
      }
      return data.what === "error"
        ? sys(
            <LiveIcon state="error" size={16} />,
            <>
              <b>{agent}</b> failed{e.body ? <>: {e.body}</> : null}
            </>,
            "error",
          )
        : sys(
            <LiveIcon state="blocked" size={16} />,
            <>
              <b>{agent}</b> waited on you{data.kind ? ` (${data.kind})` : ""}
              {e.body ? <>: {e.body}</> : null}
            </>,
            "blocked",
          );
    case "set": {
      const who = e.actor.type === "person" ? youName : "Wheelhouse";
      const parts: ReactNode[] = [];
      if (data.title)
        parts.push(
          data.title_source === "prompt" ? (
            <span key="t">named it from your prompt</span>
          ) : (
            <span key="t">renamed it to “{data.title}”</span>
          ),
        );
      if (data.status) {
        const st = STATUSES.find((s) => s.key === data.status);
        parts.push(
          <span key="s">
            moved it to <StatusIcon status={data.status} size={12} />{" "}
            {st?.label ?? data.status}
            {data.on === "word" ? (
              <>
                {" "}
                on your word
                {data.reason || e.body ? (
                  <>: “{data.reason || e.body}”</>
                ) : null}
              </>
            ) : null}
          </span>,
        );
      }
      if ("hold" in data)
        parts.push(
          <span key="h">
            {data.hold ? <>put it on hold: “{data.hold}”</> : "resumed it"}
          </span>,
        );
      return sys(
        e.actor.type === "person" ? you : hubA,
        <>
          <b>{who}</b>{" "}
          {parts.reduce<ReactNode[]>(
            (a, p, i) => (i ? [...a, " and ", p] : [p]),
            [],
          )}
        </>,
      );
    }
    case "approval": {
      if (data.what === "post-review")
        return sys(
          you,
          <>
            <b>{youName}</b> approved posting round {data.round}'s review
          </>,
          "approved",
        );
      if (data.kind === "review")
        return sys(
          you,
          <>
            <b>{youName}</b> {data.decision === "post" ? "posted" : "dismissed"}{" "}
            the review{e.body ? <>: {e.body}</> : null}
            {data.url ? (
              <>
                {" "}
                ·{" "}
                <a
                  className="act-link"
                  href={data.url}
                  target="_blank"
                  rel="noreferrer"
                >
                  on GitHub
                </a>
              </>
            ) : null}
          </>,
          data.decision === "post" ? "approved" : "denied",
        );
      // From another Mac: its name, never yours.
      const fromMac =
        data.from === "fleet" ? String(data.node || "Another Mac") : null;
      if (data.decision === "answer")
        return sys(
          fromMac ? hubA : you,
          <>
            <b>{fromMac ?? youName}</b> answered {agent}'s question
            {e.body ? <>: {e.body}</> : null}
          </>,
          "approved",
        );
      const ok = data.decision === "approve";
      const optLabel = typeof data.option_label === "string" && data.option_label.trim() ? data.option_label.trim() : null;
      return sys(
        fromMac ? hubA : you,
        <>
          <b>{fromMac ?? youName}</b> {ok ? "approved" : "denied"} {agent}'s{" "}
          {data.kind || "prompt"}
          {e.body ? (
            <>
              : <span className="act-path">{e.body}</span>
            </>
          ) : null}
          {optLabel ? <> · <span className="muted">{optLabel}</span></> : null}
        </>,
        ok ? "approved" : "denied",
      );
    }
    case "artifact": {
      const by =
        e.actor.type === "person" ? (
          you
        ) : e.actor.type === "agent" ? (
          <AppAvatar app={String(e.actor.id).split("@")[0]} size={18} />
        ) : (
          hubA
        );
      const name =
        e.actor.type === "person"
          ? youName
          : e.actor.type === "agent"
            ? actorApp
            : "Wheelhouse";
      // Shown already, under the message it went with.
      if (carriedBy(e, entries)) return null;
      const against =
        data.against != null
          ? entries.find((x) => x.seq === data.against)
          : undefined;
      // An image: shown, not only named. An original before markup stays a line.
      if (!row && imagesOf([e]).length && data.image !== "original") {
        return (
          <div className="act act-sys act-image">
            <span className="act-avatar">{by}</span>
            <span className="act-text">
              <b>{name}</b>{" "}
              {data.image === "attached" && against
                ? "attached a screenshot to compare with"
                : data.image === "intent"
                  ? "put an image in the intent"
                  : "shared an image"}
              {against ? (
                <>
                  {" "}
                  <button
                    className="act-link link-btn"
                    onClick={() => onOpen(e)}
                  >
                    #{against.seq} {against.data?.caption || against.body}
                  </button>
                </>
              ) : null}{" "}
              <span className="act-dot">·</span> {time}
              <Thumbs items={[e]} onOpen={onOpen} />
              {data.caption ? (
                <span className="act-caption">{data.caption}</span>
              ) : null}
            </span>
            {mark}
          </div>
        );
      }
      if (row) {
        const pics = imagesOf([e]);
        const did = data.url
          ? "linked"
          : !pics.length || data.image === "original"
            ? "kept"
            : data.image === "attached" && against
              ? `compared with #${against.seq}`
              : data.image === "intent"
                ? "put in the intent"
                : "shared";
        return (
          <button type="button" className="fd-row fd-file" onClick={() => onOpen(e)}>
            <span className="fd-avatar">{by}</span>
            <span className="fd-main">
              <span className="fd-head">
                <strong>{name}</strong>
                <span className="fd-verb">{did}</span>
                <span className="spacer" />
                {time}
              </span>
              <span className="fd-text">
                {data.url ? <IconLink size={14} /> : pics.length ? <IconImage size={14} /> : <IconFile size={14} />}
                <span>{marked(String(data.caption || e.body || data.name || ""), find).map((r, i) => (r.hit ? <mark key={i}>{r.text}</mark> : r.text))}</span>
              </span>
            </span>
            <RowPic items={pics} />
          </button>
        );
      }
      return sys(
        by,
        <>
          <b>{name}</b> {data.url ? "linked" : "kept"}{" "}
          <button className="act-link link-btn" onClick={() => onOpen(e)}>
            {e.body || data.name}
          </button>
          {data.group ? <span className="muted"> · {data.group}</span> : null}
        </>,
        "artifact",
      );
    }
    case "release":
      if (several)
        return sys(
          app,
          <>
            <b>{agent}</b> {leftWords(data.reason)}
          </>,
        );
      // Left with no reason given (wh leave): it left, its session goes on.
      if (data.reason === "left")
        return sys(
          app,
          <>
            <b>{agent}</b> left
          </>,
        );
      return sys(
        hubA,
        <>
          <b>Wheelhouse</b> saw the session end: {data.reason}
        </>,
      );
    case "check": {
      const st = checkState(data);
      const c: CheckRun = { ...data, seq: e.seq, at: e.at };
      return sys(
        hubA,
        <>
          <b>Wheelhouse</b> ran <span className="act-path">{data.name}</span>
          {data.required === false ? (
            <span className="muted"> (optional)</span>
          ) : null}
          : {checkWord(data)} at{" "}
          <span className="mono-s">{shortSha(data.head)}</span>
          {data.output ? (
            <>
              {" "}
              <span className="act-dot">·</span>{" "}
              <button className="act-link link-btn" onClick={() => onCheck(c)}>
                output
              </button>
            </>
          ) : null}
        </>,
        st === "pass" ? "approved" : st === "inform" ? "" : "error",
      );
    }
    case "verdict": {
      const who = String(e.actor.id).split("@")[0];
      const ind = independence(data);
      const line = `judged ${data.n ? `check ${data.n}` : "the work"}: ${String(data.verdict ?? "no verdict").replace(/_/g, " ")}${typeof data.findings === "number" ? ` · ${data.findings} finding${data.findings === 1 ? "" : "s"}` : ""}${ind ? ` · ${ind}` : ""}`;
      if (e.body)
        return comment(
          <AppAvatar app={who} size={18} />,
          appName(who),
          line,
          e.body,
          data.verdict === "pass" ? "" : "ask",
        );
      return sys(
        <AppAvatar app={who} size={18} />,
        <>
          <b>{appName(who)}</b> {line}
        </>,
        data.verdict === "pass" ? "approved" : "error",
      );
    }
    case "pen": {
      // Who writes the docket from here on (docs/record.md, `pen`).
      const said = penSaid(data);
      return said.hub
        ? sys(hubA, <><b>Wheelhouse</b> {said.text}</>)
        : sys(you, <><b>{youName}</b> {said.text}</>);
    }
    case "subagents": {
      const lbl = (typeof data.label === "string" && data.label.trim()) || agent;
      const appRaw = typeof data.app === "string" ? (data.app === "claude" ? "claude-code" : data.app) : undefined;
      const av = appRaw ? <AppAvatar app={appRaw} size={16} /> : app;
      const worker = typeof data.reported_by?.label === "string" && data.reported_by.label ? ` on ${data.reported_by.label}` : "";
      const count = Array.isArray(data.subagents) ? data.subagents.length : 0;
      const text = e.body || `${count} subagent${count === 1 ? "" : "s"} finished`;
      return sys(
        av,
        <>
          <b>{lbl}</b>
          {worker}: {text}
        </>,
      );
    }
    default:
      return sys(
        hubA,
        <>
          {e.kind}
          {e.body ? `: ${e.body}` : ""}
        </>,
      );
  }
}

function Clamp({ children }: { children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const [long, setLong] = useState(false);
  const [open, setOpen] = useState(false);
  // Measured when its size changes, not on every render.
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => setLong(el.scrollHeight > 260);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return (
    <div className={`clamp${long && !open ? " clamped" : ""}`}>
      <div ref={ref} className="clamp-body">
        {children}
      </div>
      {long && (
        <button className="link" onClick={() => setOpen((o) => !o)}>
          {open ? "Show less" : "Show more"}
        </button>
      )}
    </div>
  );
}

// ---- title and composer ----

const Title = forwardRef<
  { edit: () => void },
  { d: Docket; onSave: (t: string) => Promise<unknown> }
>(function Title({ d, onSave }, ref) {
  const [editing, setEditing] = useState(false);
  const [value, setValue] = useState(d.title);
  useImperativeHandle(
    ref,
    () => ({ edit: () => (setValue(d.title), setEditing(true)) }),
    [d.title],
  );
  const save = () => {
    const t = value.trim();
    setEditing(false);
    if (t && t !== d.title) onSave(t);
  };
  if (editing)
    return (
      <textarea
        className="title-input"
        autoFocus
        rows={1}
        value={value}
        onChange={(e) => setValue(e.target.value.replace(/\n/g, ""))}
        onBlur={save}
        onFocus={(e) => e.currentTarget.select()}
        onKeyDown={(e) => {
          if (e.key === "Enter") (e.preventDefault(), save());
          if (e.key === "Escape")
            (e.preventDefault(), e.stopPropagation(), setEditing(false));
        }}
      />
    );
  return (
    <h1
      className="title"
      onClick={() => (setValue(d.title), setEditing(true))}
      title="Rename (⇧R)"
    >
      <TitleText d={d} />
    </h1>
  );
});

/** The note box, and more (src/compose.rs): defaults to messaging the attached agent (local or remote) when one is present, or leaving an explicit note on the record. */
const Composer = forwardRef<
  HTMLTextAreaElement,
  { d: Docket; remote?: RemoteAgent[]; onReloadRemote?: () => void; onDone: () => void }
>(function Composer({ d, remote = [], onReloadRemote, onDone }, ref) {
  const hub = useHub();
  const toast = useToast();
  const active = liveAgents(d);
  const attached = agentsOn(d);
  const primaryRemote = mostUrgentRemoteAgent(remote);
  const remoteDirect = active.length === 0 && !!primaryRemote;
  const hasAgent =
    active.length > 0 || remote.length > 0 || !!d.agent || (d.agents?.length ?? 0) > 0;
  const leadAgent = active[0] ?? attached[0] ?? d.agents?.[0] ?? null;
  const leadHandle = leadAgent
    ? atName(leadAgent)
    : d.agent
      ? (
          d.agent.pane?.trim() ||
          (d.agent.app === "claude-code" ? "claude" : d.agent.app)
        )
          .split(/\s+/)
          .join("-")
          .toLowerCase()
      : null;
  const targetName = remoteDirect && primaryRemote
    ? `${primaryRemote.alias} on ${primaryRemote.worker}`
    : active.length > 1 && leadAgent
      ? agentLabel(leadAgent)
      : appName(leadAgent?.app ?? d.agent?.app);
  const [mode, setMode] = useState<ComposeMode>(() =>
    hasAgent ? "agent" : "note",
  );
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [t11Block, setT11Block] = useState<Block | null>(null);
  const [tray, setTray] = useState<TrayItem[]>([]);
  const [dragging, setDragging] = useState(false);
  // On a phone it's one line until you tap it, and again once you leave it empty.
  const root = useRef<HTMLDivElement>(null);
  const [awake, setAwake] = useState(false);
  useEffect(() => {
    if (!awake) return;
    const away = (e: PointerEvent) => root.current?.contains(e.target as Node) || setAwake(false);
    document.addEventListener("pointerdown", away);
    return () => document.removeEventListener("pointerdown", away);
  }, [awake]);
  const picker = useRef<HTMLInputElement>(null);
  const trayOk = trayState(tray);
  useEffect(() => {
    setMode(hasAgent ? "agent" : "note");
  }, [d.id, hasAgent]);
  useEffect(() => {
    setT11Block(null);
  }, [d.id]);
  // The tray as it is now, for handlers made on an earlier render.
  const trayNow = useRef(tray);
  trayNow.current = tray;
  const add = (files: File[]) => {
    // While sending: the tray goes with the send, so nothing's added to it.
    if (busy) return toast("Sending: add images after it's gone", "error");
    const said = addFiles(files, setTray, trayNow.current.length);
    if (said) toast(said, "error");
  };
  // Images from the Share page (#/share): handed on before this page opened, or while it's open.
  useEffect(() => {
    const take = () => {
      const h = takeHanded(d.id);
      if (!h) return;
      add(h.files);
    };
    take();
    window.addEventListener("wh-share-images", take);
    return () => window.removeEventListener("wh-share-images", take);
  }, [d.id]);
  const [pick, setPick] = useState(0);
  const effectiveMode: ComposeMode = hasAgent ? mode : "note";
  const isDirectRemote = remoteDirect && !!primaryRemote && effectiveMode === "agent" && !text.trim().startsWith("@") && !text.trim().startsWith("/") && tray.length === 0;
  const remoteBlock = primaryRemote ? t11Block ?? remoteBlockOf(primaryRemote) : null;
  const remoteCanSteer = isDirectRemote && !!primaryRemote && !remoteBlock && canSteerRemote(primaryRemote);
  const payload = prepareComposePayload(text, effectiveMode, leadHandle);
  const kind = text.trim()
    ? composeKind(payload)
    : effectiveMode === "agent"
      ? "instruct"
      : "note";
  const sugg = suggestions(text, d);
  const staleWhy = staleReason(hub.state, d.live);
  const warn =
    (isDirectRemote && primaryRemote
      ? remoteBlock
        ? { text: "Resolve the message above to type more.", blocked: true }
        : !primaryRemote.ready
          ? { text: primaryRemote.why ?? `${targetName} isn't ready right now.`, blocked: true }
          : null
      : null) ??
    (text.trim() && !isDirectRemote
      ? composeWarning(payload, d, (a) => staleReason(hub.state, a.live))
      : null);
  useEffect(() => {
    const done = (e: Event) =>
      (e as CustomEvent<string>).detail === d.id &&
      setText((t) => (composeKind(t) === "task" ? "" : t));
    window.addEventListener("wh-task-started", done);
    return () => window.removeEventListener("wh-task-started", done);
  }, [d.id]);
  const complete = (s: Suggestion) => (setText(s.insert), setPick(0));
  const send = (steer = false) => {
    if (isDirectRemote && primaryRemote) {
      const raw = text.trim();
      if (!raw || busy || remoteBlock || !primaryRemote.ready || (steer && !remoteCanSteer)) return;
      setBusy(true);
      void sendRemote(fetchV1, d.id, primaryRemote, raw, pressNonce(), steer).then((r) => {
        setBusy(false);
        if (r.kind === "delivered") {
          setText("");
          toast(steer ? `Steered ${targetName}: reads it at its next step` : `Typed into ${targetName}`);
          onDone();
        } else if (r.kind === "refused") {
          toast(r.words, "error");
        } else {
          if (r.kind === "unclear") setText("");
          setT11Block({ binding: r.binding, delivery: r.delivery, alias: primaryRemote.alias, worker: primaryRemote.worker, words: blockWords(r) });
          onReloadRemote?.();
        }
      });
      return;
    }
    const t = prepareComposePayload(text, effectiveMode, leadHandle);
    if ((!t && !tray.length) || busy || !trayOk.ok) return;
    setBusy(true);
    const sending = tray;
    post<ComposeResult>(`/api/dockets/${encodeURIComponent(d.id)}/compose`, {
      text: t,
      images: refsOf(sending),
    }).then(
      (r) => {
        setBusy(false);
        // Kept on the docket now: the images that went leave the tray, whatever the command was.
        const went = new Set(sending.map((x) => x.id));
        release(sending);
        setTray((now) => now.filter((x) => !went.has(x.id)));
        // A task's text stays until its dialog starts the agent: cancelling it loses nothing.
        if (r.did === "task")
          hub.setDialog({ kind: "agent", id: d.id, prompt: r.prompt });
        else setText("");
        const said = composeToast(r);
        if (said) toast(said.text, said.error ? "error" : undefined);
        onDone();
      },
      (e: Error) => (setBusy(false), toast(e.message, "error")),
    );
  };
  return (
    <div
      ref={root}
      className={`composer${dragging ? " dropping" : ""}${awake || text || tray.length ? "" : " idle"}`}
      onFocus={() => setAwake(true)}
      onDragOver={(e) => {
        if (Array.from(e.dataTransfer.items).some((i) => i.kind === "file"))
          (e.preventDefault(), setDragging(true));
      }}
      onDragLeave={(e) =>
        e.currentTarget.contains(e.relatedTarget as Node) || setDragging(false)
      }
      onDrop={(e) => {
        const files = imageFiles(e.dataTransfer);
        setDragging(false);
        if (!files.length) return;
        e.preventDefault();
        add(files);
      }}
    >
      {remoteBlock && (
        <DeliveryBlock
          key={`${remoteBlock.binding}:${remoteBlock.delivery ?? "unnamed"}`}
          b={remoteBlock}
          onClear={(words) => {
            toast(words);
            setT11Block(null);
            onReloadRemote?.();
          }}
        />
      )}
      {hasAgent && (
        <div className="composer-mode">
          <span
            className="composer-mode-seg"
            role="tablist"
            aria-label="Composer target"
          >
            <button
              type="button"
              role="tab"
              aria-selected={effectiveMode === "agent"}
              className={`mode-agent${effectiveMode === "agent" ? " on" : ""}`}
              onClick={() => setMode("agent")}
            >
              Message {targetName}
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={effectiveMode === "note"}
              className={effectiveMode === "note" ? " on" : ""}
              onClick={() => setMode("note")}
            >
              Note on record
            </button>
          </span>
        </div>
      )}
      {sugg.length > 0 && (
        <div
          className="compose-sugg"
          role="listbox"
          aria-label="Commands and agents"
        >
          {sugg.map((s, i) => (
            <button
              key={s.label}
              role="option"
              aria-selected={i === pick % sugg.length}
              className={i === pick % sugg.length ? "on" : ""}
              onMouseDown={(e) => (e.preventDefault(), complete(s))}
            >
              <span className="mono-s">{s.label}</span>
              <span className="muted small">{s.sub}</span>
            </button>
          ))}
        </div>
      )}
      <textarea
        ref={ref}
        placeholder={
          effectiveMode === "agent"
            ? `Message ${targetName}… · /ask, /decide, /task`
            : "Note on record… (Markdown) · @agent, /ask, /decide, /task"
        }
        value={text}
        rows={text.split("\n").length > 2 ? 5 : 2}
        onChange={(e) => (setText(e.target.value), setPick(0))}
        onPaste={(e) => {
          const files = imageFiles(e.clipboardData);
          if (!files.length) return;
          e.preventDefault();
          add(files);
        }}
        onKeyDown={(e) => {
          if (
            sugg.length &&
            (e.key === "Tab" ||
              (e.key === "Enter" && !e.metaKey && !e.ctrlKey && !e.shiftKey))
          )
            return (e.preventDefault(), complete(sugg[pick % sugg.length]));
          if (sugg.length && (e.key === "ArrowDown" || e.key === "ArrowUp"))
            return (
              e.preventDefault(),
              setPick(
                (p) =>
                  (p + (e.key === "ArrowDown" ? 1 : sugg.length - 1)) %
                  sugg.length,
              )
            );
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && e.shiftKey && remoteCanSteer)
            return (e.preventDefault(), send(true));
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
            return (e.preventDefault(), send(false));
          if (e.key === "Escape")
            return (e.currentTarget.blur(), e.stopPropagation());
          markdownKeys(e);
        }}
      />
      <ImageTray tray={tray} set={setTray} disabled={busy} />
      {staleWhy && !warn && (
        <div className="stale-note composer-stale">{staleWhy}</div>
      )}
      <div className="composer-bar">
        <button
          className="icon-btn"
          title="Add images: or paste or drop them here"
          aria-label="Add images"
          disabled={busy}
          onClick={() => picker.current?.click()}
        >
          <IconPaperclip size={15} />
        </button>
        <input
          ref={picker}
          type="file"
          accept="image/*"
          multiple
          hidden
          onChange={(e) => {
            add(Array.from(e.target.files ?? []));
            e.target.value = "";
          }}
        />
        <span
          className={warn || !trayOk.ok ? "small compose-warn" : "muted small"}
        >
          {warn?.text ??
            trayOk.why ??
            (tray.length
              ? imagesHint(kind, tray.length)
              : isDirectRemote
                ? remoteCanSteer
                  ? `Delivers between turns to ${targetName} · Send now steers mid-turn`
                  : `Delivers directly to ${targetName}`
                : effectiveMode === "agent" && kind === "instruct"
                  ? `Sends to ${targetName}, queued while it works`
                  : composeHint(kind, d.id))}
        </span>
        <span className="spacer" />
        {remoteCanSteer && (
          <button
            className="btn btn-small"
            disabled={!text.trim() || busy || !!warn?.blocked}
            title={`Steer ${targetName} mid-turn (⌘⇧↩)`}
            onClick={() => send(true)}
          >
            Send now
          </button>
        )}
        <button
          className="btn btn-primary btn-small"
          disabled={
            (!text.trim() && !tray.length) ||
            busy ||
            !!warn?.blocked ||
            !trayOk.ok
          }
          title={warn?.blocked ? warn.text : undefined}
          onClick={() => send(false)}
        >
          {composeButton(kind)} <Kbd>⌘↩</Kbd>
        </button>
      </div>
    </div>
  );
});

/** A shared docket's people and teammates' agents, or where a local docket went when it was shared (docs/teams.md). */
function SharedProps({ d }: { d: Docket }) {
  const hub = useHub();
  const toast = useToast();
  const me = hub.state?.team?.workspace?.you;
  if (d.shared_as)
    return (
      <Prop label="Shared as">
        <a
          className="prop-btn"
          href={`#/d/${d.shared_as}`}
          title="This docket went on the workspace; it continues there"
        >
          <span className="prop-text">{d.shared_as}</span>
        </a>
      </Prop>
    );
  if (!d.owners?.length || !me) return null;
  const on = d.owners.includes(me) || (d.members ?? []).includes(me);
  const theirs = (d.agents ?? []).filter(
    (a) => a.on && a.member && a.member !== me,
  );
  const join = () =>
    post(`/api/team/dockets/${encodeURIComponent(d.id)}/people`, {
      handle: me,
      role: "member",
    }).then(
      () => (toast(`You're on ${d.id}`), hub.reload()),
      (e: Error) => toast(e.message, "error"),
    );
  return (
    <>
      <div className="props-section">Team</div>
      <Prop label="Owners">
        <span className="prop-val tm-people">
          {d.owners.map((o) => (
            <Person key={o} handle={o} you={o === me} />
          ))}
        </span>
      </Prop>
      <Prop label="Members">
        {(d.members ?? []).length > 0 ? (
          <span className="prop-val tm-people">
            {(d.members ?? []).map((m) => (
              <Person key={m} handle={m} you={m === me} />
            ))}
          </span>
        ) : (
          <span className="prop-val muted">None yet</span>
        )}
      </Prop>
      {!on && (
        <Prop label="">
          <button
            className="prop-btn muted"
            onClick={join}
            title="Put yourself on this docket as a member"
          >
            <span className="prop-text">Join as a member</span>
          </button>
        </Prop>
      )}
      {theirs.length > 0 && (
        <Prop label="Agents">
          <span className="prop-val">
            {theirs.map((a) => (
              <span
                key={`${a.member}/${a.block}`}
                className="prop-text"
                title={`On ${a.member}'s Mac. Reach them with wh send --to @${d.id}`}
              >
                {a.member}'s {appName(a.app)}
                {a.role ? ` · ${a.role}` : ""}
              </span>
            ))}
          </span>
        </Prop>
      )}
      {d.shared_from && (
        <Prop label="From">
          <span className="prop-val muted mono-s">{d.shared_from}</span>
        </Prop>
      )}
    </>
  );
}

/** Compact per-docket usage, sandbox count, and budget cap bar with owner override controls. */
function DocketUsageBar({
  docketId,
  usage,
  onUpdated,
}: {
  docketId: string;
  usage: DocketUsage | null;
  onUpdated: (next: DocketUsage) => void;
}) {
  const toast = useToast();
  const [editing, setEditing] = useState(false);
  const [capInput, setCapInput] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const s = summarizeDocketUsage(usage);
  if (!usage || !s.visible) return null;

  const allUnpriced = usage.tokens > 0 && (usage.unpriced_tokens ?? 0) >= usage.tokens;
  const costText = allUnpriced ? "unpriced" : money(usage.cost_usd);
  const modelTooltip =
    usage.by_model && usage.by_model.length > 0
      ? usage.by_model.map((m) => `${m.model} (${m.provider}): ${formatCompactTokens(m.tokens)} · ${money(m.cost_usd)}`).join("\n")
      : undefined;

  const openEditor = () => {
    const base = s.effectiveCapUsd ?? Math.max(usage.cost_usd, 1);
    const suggested = Math.max(1, Math.ceil(base * 2));
    setCapInput(String(suggested));
    setErr(null);
    setEditing(true);
  };

  const applyOverride = async (capUsd: number | null, unlimited: boolean, label: string) => {
    if (busy) return;
    setBusy(true);
    setErr(null);
    try {
      const updated = await setDocketBudgetOverride(docketId, { cap_usd: capUsd, unlimited });
      setBusy(false);
      setEditing(false);
      onUpdated(updated);
      toast(label);
    } catch (e) {
      setBusy(false);
      setErr((e as Error).message || "Could not update budget override.");
    }
  };

  const saveCap = () => {
    const n = Number(capInput.trim());
    if (!Number.isFinite(n) || n <= 0) {
      setErr("Enter a positive dollar cap.");
      return;
    }
    void applyOverride(n, false, `Updated ${docketId} cap to ${money(n)}`);
  };

  const showQuickActions = s.capExceeded || s.warnExceeded || s.sandboxCapExceeded;
  const showOverrideLink = !showQuickActions && (s.effectiveCapUsd !== null || s.maxSandboxes !== null || s.hasOverride);

  return (
    <div className={`docket-usage docket-usage-${s.tone}`} role="region" aria-label="Docket usage and budget">
      <div className="docket-usage-top">
        <span className="docket-usage-stats" title={modelTooltip}>
          <span className="docket-usage-num">{formatCompactTokens(usage.tokens)} tokens</span>
          <span className="act-dot">·</span>
          <span className="docket-usage-cost">{costText}</span>
          {s.effectiveCapUsd !== null && <span className="muted"> / {money(s.effectiveCapUsd)} cap</span>}
          {s.unlimited && <span className="run-chip run-done where-kind-chip">unlimited</span>}
          {usage.sandbox_runs > 0 && (
            <>
              <span className="act-dot">·</span>
              <span className={s.sandboxCapExceeded ? "docket-usage-bad" : ""}>
                {usage.sandbox_runs} sandbox{usage.sandbox_runs === 1 ? "" : "es"}
                {s.maxSandboxes !== null ? ` / ${s.maxSandboxes}` : ""}
                {usage.sandbox_active_runs ? ` (${usage.sandbox_active_runs} active)` : ""}
                {usage.sandbox_active_secs ? ` · ${formatActiveDuration(usage.sandbox_active_secs)}` : ""}
              </span>
            </>
          )}
        </span>
        {s.capExceeded && <span className="run-chip run-error where-kind-chip">Cap reached</span>}
        {!s.capExceeded && s.sandboxCapExceeded && <span className="run-chip run-error where-kind-chip">Sandbox cap reached</span>}
        {!s.capExceeded && !s.sandboxCapExceeded && s.warnExceeded && <span className="run-chip run-warn where-kind-chip">Near cap</span>}
        <span className="spacer" />
        {!editing && showQuickActions && (
          <span className="docket-usage-acts">
            <button type="button" className="btn btn-small" disabled={busy} onClick={openEditor}>
              Raise cap
            </button>
            <button
              type="button"
              className="btn btn-small btn-primary"
              disabled={busy}
              onClick={() => void applyOverride(null, true, `Allowed unlimited spend for ${docketId}`)}
            >
              Allow unlimited
            </button>
          </span>
        )}
        {!editing && showOverrideLink && (
          <button type="button" className="link-btn small" disabled={busy} onClick={openEditor}>
            {s.hasOverride ? "Edit override" : "Override cap"}
          </button>
        )}
      </div>

      {s.costPct !== null && (
        <div
          className="docket-usage-track"
          role="progressbar"
          aria-valuenow={Math.round(s.costPct * 100)}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-label="Docket cost cap usage"
        >
          <span
            className={`docket-usage-fill docket-usage-fill-${s.tone}`}
            style={{ width: `${Math.max(2, Math.round(s.costPct * 100))}%` }}
          />
        </div>
      )}

      {editing && (
        <div className="docket-usage-edit">
          <label className="docket-usage-field">
            <span className="muted small">Cap (USD)</span>
            <input
              type="number"
              min="0.01"
              step="0.5"
              className="set-input set-num"
              value={capInput}
              disabled={busy}
              onChange={(e) => {
                setCapInput(e.target.value);
                setErr(null);
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  saveCap();
                } else if (e.key === "Escape") {
                  setEditing(false);
                }
              }}
            />
          </label>
          <button type="button" className="btn btn-small btn-primary" disabled={busy} onClick={saveCap}>
            {busy ? "Saving…" : "Save cap"}
          </button>
          <button
            type="button"
            className="btn btn-small"
            disabled={busy}
            onClick={() => void applyOverride(null, true, `Allowed unlimited spend for ${docketId}`)}
          >
            Allow unlimited
          </button>
          {s.hasOverride && (
            <button
              type="button"
              className="btn btn-small btn-ghost"
              disabled={busy}
              onClick={() => void applyOverride(null, false, `Reset budget override for ${docketId}`)}
            >
              Reset
            </button>
          )}
          <button type="button" className="btn btn-small btn-ghost" disabled={busy} onClick={() => (setEditing(false), setErr(null))}>
            Cancel
          </button>
          {err && <div className="set-err">{err}</div>}
        </div>
      )}
    </div>
  );
}
