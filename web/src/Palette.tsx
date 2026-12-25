import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  agentLabel,
  appName,
  effectiveLive,
  get,
  liveAgents,
  quick,
  paneRuntime,
  post,
  spawnRuntime,
  startAppFor,
  startApps,
  type Docket,
  type StartApp,
} from "./api";
import { LinearPicker } from "./Linear";
import { answerableThere, isOwnDocket, macName } from "./fleet";
import {
  IconActive,
  IconAgents,
  IconBuild,
  IconCall,
  IconChart,
  IconDone,
  IconEye,
  IconIssue,
  IconInbox,
  IconLayers,
  IconMemory,
  IconMonitor,
  IconMoon,
  IconPause,
  IconPlay,
  IconPlus,
  IconPR,
  IconSettings,
  IconShield,
  IconSun,
  IconTeam,
  IconTerminal,
  IconTraffic,
  StatusIcon,
} from "./icons";
import { AttentionIcon } from "./Verify";
import { attentionShown } from "./evidence";
import { go, setTheme, useHub } from "./live";
import { Kbd, Modal, useToast } from "./ui";
import { WherePicker, lastHost, rememberFolder } from "./Where";
import { fetchV1, runBook, useWorkers } from "./book";
import { buildRawRunSpec, emptyWhere, parseAgentWhere, RequestIds, submitRun, whereProblem, type WhereValue } from "./placement";
import { statusWord } from "./runs";
import { focusHere, usePane } from "./Pane";
import { STATUSES, canStartAgent, startLabel } from "./views";
import { inboxItems } from "./Inbox";

type Cmd = {
  id: string;
  group: string;
  label: string;
  icon?: ReactNode;
  hint?: ReactNode;
  keywords?: string;
  run: () => void;
};

/** How well `q` matches `text`: higher is better, -1 is no match. */
function score(q: string, text: string): number {
  if (!q) return 0;
  const t = text.toLowerCase();
  const i = t.indexOf(q);
  if (i >= 0) return 100 - i;
  let j = 0;
  let s = 0;
  for (const c of t) {
    if (c === q[j]) {
      j++;
      s++;
      if (j === q.length) return s;
    }
  }
  return -1;
}

export function Palette({
  onClose,
  onNew,
  onNewLinear,
  onNewAgent,
  onNewCall,
  context,
}: {
  onClose: () => void;
  onNew: () => void;
  onNewLinear: () => void;
  onNewAgent: () => void;
  onNewCall: () => void;
  context?: Docket;
}) {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const [q, setQ] = useState("");
  const [sel, setSel] = useState(0);
  const listRef = useRef<HTMLDivElement>(null);

  const cmds = useMemo<Cmd[]>(() => {
    const out: Cmd[] = [];
    // What needs you, answerable right here (local AND Fleet v2 remote prompts).
    const asks = inboxItems(
      hub.state?.dockets ?? [],
      hub.state?.messages ?? [],
      hub.state?.review?.prs ?? [],
      hub.state?.fleet_items,
      hub.state?.attention ?? [],
      hub.state?.asks ?? [],
    );
    for (const it of asks) {
      const d = it.d;
      const l = it.live ?? d.live;
      if (it.kind === "blocked" && l?.pickable && !l.stale && !l.away) {
        const who = it.who ? ` (${it.who})` : "";
        out.push({
          id: `pk-${it.key}`,
          group: "Needs you",
          label: `Answer ${d.id}${who}: ${l.msg ?? "question"}`,
          keywords: `answer question picker choice ${d.title} ${it.who ?? ""} ${it.worker ?? ""}`,
          run: () => go(`/d/${d.id}`),
        });
      } else if (it.kind === "blocked" && l && (it.rp || quick(l)) && !l.stale && !l.away) {
        const who = it.who ? ` (${it.who})` : "";
        out.push({
          id: `ap-${it.key}`,
          group: "Needs you",
          label: `Approve ${d.id}${who}: ${l.msg ?? "the prompt"}`,
          keywords: `approve permission yes ${d.title} ${it.worker ?? ""}`,
          run: () => hub.answer(d, true, l),
        });
        out.push({
          id: `dn-${it.key}`,
          group: "Needs you",
          label: `Deny ${d.id}${who}: ${l.msg ?? "the prompt"}`,
          keywords: `deny permission no ${d.title} ${it.worker ?? ""}`,
          run: () => hub.answer(d, false, l),
        });
      } else if (it.fm && it.fm.options.length && answerableThere(it.fm)) {
        const m = it.fm;
        for (const o of m.options)
          out.push({
            id: `fop-${it.key}-${o}`,
            group: "Needs you",
            label: `${m.docket} on ${macName(m.node)} · ${m.subject || "a question"}: ${o}`,
            keywords: `answer reply ${m.node} ${d.title}`,
            run: () => hub.replyThere(m, "", o),
          });
      } else if (it.m && it.m.options.length) {
        const m = it.m;
        for (const o of m.options)
          out.push({
            id: `op-${m.id}-${o}`,
            group: "Needs you",
            label: `${d.id} · ${m.subject || "a question"}: ${o}`,
            keywords: `answer reply ${d.title}`,
            run: () => hub.replyTo(m.id, "", o),
          });
      }
    }
    if (context) {
      const d = context;
      const cl = effectiveLive(d);
      if (cl && !cl.stale && !cl.away && !cl.remote && focusHere(d))
        out.push({
          id: "rex",
          group: d.id,
          label: `Open in ${paneRuntime(d)}`,
          icon: <IconTerminal size={15} />,
          hint: <Kbd>O</Kbd>,
          run: () => hub.openInRex(d.id),
        });
      if (cl && !cl.stale && !cl.away && (cl.remote ? cl.answerable : quick(cl))) {
        out.push({
          id: "approve",
          group: d.id,
          label: `Approve: ${cl.msg ?? "the prompt"}`,
          keywords: "permission yes allow",
          run: () => hub.answer(d, true, cl),
        });
        out.push({
          id: "deny",
          group: d.id,
          label: "Deny the prompt",
          keywords: "permission no reject",
          run: () => hub.answer(d, false, cl),
        });
      }
      if (cl && !cl.stale && !cl.away)
        out.push({
          id: "peek",
          group: d.id,
          label: !cl.remote && focusHere(d) ? "Peek at pane" : "View pane",
          icon: <IconEye size={15} />,
          keywords: "screen terminal message send",
          run: () => pane.view(d.id, cl.remote ? (cl.binding ?? undefined) : undefined),
        });
      for (const s of STATUSES)
        if (s.key !== d.status)
          out.push({
            id: `st-${s.key}`,
            group: d.id,
            label: `Move to ${s.label}`,
            icon: <StatusIcon status={s.key} />,
            keywords: "status",
            run: () => hub.setStatus(d.id, s.key),
          });
      if (d.hold)
        out.push({
          id: "resume",
          group: d.id,
          label: `Resume: it's on hold (${d.hold})`,
          icon: <IconPlay size={15} />,
          keywords: "hold unhold resume",
          run: () => void hub.resume(d.id).catch(() => {}),
        });
      else
        out.push({
          id: "hold",
          group: d.id,
          label: "Hold…",
          icon: <IconPause size={15} />,
          keywords: "hold pause stop wait",
          run: () => hub.setDialog({ kind: "hold", id: d.id }),
        });
      out.push({
        id: "checks",
        group: d.id,
        label: "Run checks",
        icon: <IconShield size={15} />,
        keywords: "verify test lint witnessed",
        run: () => void hub.runChecks(d.id).catch(() => {}),
      });
      if (canStartAgent(d))
        out.push({
          id: "start-agent",
          group: d.id,
          label: startLabel(d),
          icon: <IconAgents size={15} />,
          keywords: "agent claude codex agy antigravity pi start pane work",
          run: () => hub.setDialog({ kind: "agent", id: d.id }),
        });
    }
    // What else needs a look: held, failing, quiet, closed on your word.
    for (const a of attentionShown(
      hub.state?.attention,
      asks.map((i) => ({ docket: i.d.id, kind: i.kind })),
    ))
      if (a.docket)
        out.push({
          id: `at-${a.docket}-${a.kind}`,
          group: "Attention",
          label: `${a.docket} · ${a.text}`,
          icon: <AttentionIcon kind={a.kind} size={15} />,
          keywords: `${a.title} ${a.kind}`,
          run: () => go(`/d/${a.docket}`),
        });
    out.push(
      {
        id: "new",
        group: "Create",
        label: "New docket",
        icon: <IconPlus size={15} />,
        hint: <Kbd>C</Kbd>,
        run: onNew,
      },
      {
        id: "new-agent",
        group: "Create",
        label: "Start an agent on a new docket",
        icon: <IconAgents size={15} />,
        keywords: "claude codex agy antigravity pi start run",
        run: () => onNewAgent(),
      },
      {
        id: "new-call",
        group: "Create",
        label: "Add a call's transcript",
        icon: <IconCall size={15} />,
        keywords: "call meeting transcript listen listener zoom meet granola",
        run: () => onNewCall(),
      },
      {
        id: "new-linear",
        group: "Create",
        label: "New docket from a Linear issue",
        icon: <IconIssue size={15} />,
        keywords: "linear issue import",
        run: () => onNewLinear(),
      },
      {
        id: "inbox",
        group: "Go to",
        label: "Inbox",
        icon: <IconInbox size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>I</Kbd>
          </>
        ),
        run: () => go("/inbox"),
      },
      {
        id: "reviews",
        group: "Go to",
        label: "Reviews",
        icon: <IconPR size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>R</Kbd>
          </>
        ),
        keywords: "pr pull request github review",
        run: () => go("/reviews"),
      },
      {
        id: "builds",
        group: "Go to",
        label: "Builds",
        icon: <IconBuild size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>B</Kbd>
          </>
        ),
        keywords: "build task plan pr",
        run: () => go("/builds"),
      },
      {
        id: "active",
        group: "Go to",
        label: "Active",
        icon: <IconActive size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>A</Kbd>
          </>
        ),
        keywords: "active dockets open",
        run: () => go("/view/active"),
      },
      {
        id: "all",
        group: "Go to",
        label: "All dockets",
        icon: <IconLayers size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>D</Kbd>
          </>
        ),
        run: () => go("/view/all"),
      },
      {
        id: "done",
        group: "Go to",
        label: "Done",
        icon: <IconDone size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>X</Kbd>
          </>
        ),
        run: () => go("/view/done"),
      },
      {
        id: "agents",
        group: "Go to",
        label: "Agents",
        icon: <IconAgents size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>N</Kbd>
          </>
        ),
        run: () => go("/agents"),
      },
      ...(hub.state?.team?.workspace
        ? [
            {
              id: "team",
              group: "Go to",
              label: hub.state.team.workspace.name,
              icon: <IconTeam size={15} />,
              hint: (
                <>
                  <Kbd>G</Kbd>
                  <Kbd>T</Kbd>
                </>
              ),
              keywords: "team workspace shared",
              run: () => go("/team"),
            },
          ]
        : []),
      {
        id: "traffic",
        group: "Go to",
        label: "Traffic",
        icon: <IconTraffic size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>F</Kbd>
          </>
        ),
        keywords: "traffic messages agents talking live flow graph",
        run: () => go("/traffic"),
      },
      {
        id: "effects",
        group: "Go to",
        label: "Effects",
        icon: <IconPR size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>E</Kbd>
          </>
        ),
        keywords: "effects publisher github push pr review reply unknown failed ledger",
        run: () => go("/effects"),
      },
      {
        id: "memory",
        group: "Go to",
        label: "Memory",
        icon: <IconMemory size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>M</Kbd>
          </>
        ),
        keywords: "remember recall notes knowledge map",
        run: () => go("/memory"),
      },
      {
        id: "recap",
        group: "Go to",
        label: "Recap",
        icon: <IconChart size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>P</Kbd>
          </>
        ),
        keywords: "recap summary activity cost stats",
        run: () => go("/recap"),
      },
      {
        id: "settings",
        group: "Go to",
        label: "Settings",
        icon: <IconSettings size={15} />,
        hint: (
          <>
            <Kbd>G</Kbd>
            <Kbd>S</Kbd>
          </>
        ),
        keywords: "preferences config options",
        run: () => go("/settings"),
      },
      {
        id: "set-orders",
        group: "Settings",
        label: "Standing orders",
        icon: <IconSettings size={15} />,
        keywords: "settings pause resume post auto",
        run: () => go("/settings/orders"),
      },
      {
        id: "set-gates",
        group: "Settings",
        label: "Gates: where a Build asks you",
        icon: <IconSettings size={15} />,
        keywords: "settings ask auto plan open push",
        run: () => go("/settings/gates"),
      },
      {
        id: "set-runtimes",
        group: "Settings",
        label: "Runtimes: Rex, Herdr",
        icon: <IconSettings size={15} />,
        keywords: "settings runtime rex herdr terminal",
        run: () => go("/settings/runtimes"),
      },
      {
        id: "set-agents",
        group: "Settings",
        label: "Agents: builder, checker, reviewers",
        icon: <IconSettings size={15} />,
        keywords: "settings claude codex agy antigravity fix rounds",
        run: () => go("/settings/agents"),
      },
      {
        id: "set-repos",
        group: "Settings",
        label: "Repos: notes, checks, review guide",
        icon: <IconSettings size={15} />,
        keywords: "settings rules notes checks base branch plan",
        run: () => go("/settings/repos"),
      },
      {
        id: "set-guides",
        group: "Settings",
        label: "Guides & briefs",
        icon: <IconSettings size={15} />,
        keywords: "settings guide brief prompt style",
        run: () => go("/settings/guides"),
      },
      {
        id: "set-workers",
        group: "Settings",
        label: "Settings › Workers",
        icon: <IconSettings size={15} />,
        keywords: "settings workers fleet machines enroll drain mac host",
        run: () => go("/settings/workers"),
      },
      {
        id: "set-pools",
        group: "Settings",
        label: "Settings › Pools",
        icon: <IconSettings size={15} />,
        keywords: "settings pools fleet placement groups",
        run: () => go("/settings/pools"),
      },
      {
        id: "set-providers",
        group: "Settings",
        label: "Settings › Providers",
        icon: <IconSettings size={15} />,
        keywords: "settings providers sandbox cloud yard fleet",
        run: () => go("/settings/providers"),
      },
      {
        id: "set-execution",
        group: "Settings",
        label: "Settings › Execution & fleet",
        icon: <IconSettings size={15} />,
        keywords: "settings execution accounts aging admission slots publisher fleet",
        run: () => go("/settings/execution"),
      },
      {
        id: "verify",
        group: "Record",
        label: "Verify every docket's record",
        icon: <IconShield size={15} />,
        keywords: "check chain signatures",
        run: () =>
          get<{ ok: boolean; dockets: { ok: boolean }[] }>("/api/verify").then(
            (r) =>
              toast(
                r.ok
                  ? `All ${r.dockets.length} records check: chains intact, signatures good`
                  : `${r.dockets.filter((d) => !d.ok).length} records don't check`,
                r.ok ? undefined : "error",
              ),
            (e: Error) => toast(e.message, "error"),
          ),
      },
    );
    out.push(
      {
        id: "th-system",
        group: "Theme",
        label: "Theme: System",
        icon: <IconMonitor size={15} />,
        keywords: "appearance mode auto os",
        run: () => setTheme("system"),
      },
      {
        id: "th-light",
        group: "Theme",
        label: "Theme: Light",
        icon: <IconSun size={15} />,
        keywords: "appearance mode",
        run: () => setTheme("light"),
      },
      {
        id: "th-dark",
        group: "Theme",
        label: "Theme: Dark",
        icon: <IconMoon size={15} />,
        keywords: "appearance mode",
        run: () => setTheme("dark"),
      },
    );
    for (const d of hub.state?.dockets ?? [])
      out.push({
        id: `d-${d.id}`,
        group: "Dockets",
        label: d.title,
        icon: <StatusIcon status={d.status} />,
        hint: <span className="row-id">{d.id}</span>,
        keywords: `${d.id} ${d.agent?.cwd ?? ""} ${d.agent?.rex_session ?? ""}`,
        run: () => go(`/d/${d.id}`),
      });
    return out;
  }, [hub, pane, context, onNew, onNewLinear, onNewAgent, onNewCall, toast]);

  const shown = useMemo(() => {
    const query = q.trim().toLowerCase();
    // Settings' sections come up when you type; Go to holds Settings itself.
    if (!query)
      return cmds
        .filter((c) => c.group !== "Dockets" && c.group !== "Settings")
        .concat(cmds.filter((c) => c.group === "Dockets").slice(0, 6));
    return cmds
      .map((c) => ({
        c,
        s: Math.max(
          score(query, c.label),
          score(query, `${c.keywords ?? ""}`) - 20,
        ),
      }))
      .filter((x) => x.s >= 0)
      .sort((a, b) => b.s - a.s)
      .slice(0, 30)
      .map((x) => x.c);
  }, [q, cmds]);

  useEffect(() => setSel(0), [q]);
  useEffect(() => {
    listRef.current
      ?.querySelector(".pal-item.sel")
      ?.scrollIntoView({ block: "nearest" });
  }, [sel]);

  const run = (c?: Cmd) => {
    if (!c) return;
    onClose();
    c.run();
  };

  let lastGroup = "";
  return (
    <Modal onClose={onClose} className="palette">
      <div className="pal-top">
        {context && <span className="pal-context">{context.id}</span>}
        <input
          autoFocus
          className="pal-input"
          placeholder="Type a command or search dockets…"
          value={q}
          onChange={(e) => setQ(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown" || (e.key === "n" && e.ctrlKey))
              (e.preventDefault(),
                setSel((s) => Math.min(shown.length - 1, s + 1)));
            else if (e.key === "ArrowUp" || (e.key === "p" && e.ctrlKey))
              (e.preventDefault(), setSel((s) => Math.max(0, s - 1)));
            else if (e.key === "Enter") (e.preventDefault(), run(shown[sel]));
          }}
        />
      </div>
      <div className="pal-list" ref={listRef}>
        {shown.length === 0 && <div className="pal-empty">No results</div>}
        {shown.map((c, i) => {
          const head =
            c.group !== lastGroup ? (
              <div className="pal-group">{c.group}</div>
            ) : null;
          lastGroup = c.group;
          return (
            <div key={c.id}>
              {head}
              <button
                className={`pal-item${i === sel ? " sel" : ""}`}
                onMouseMove={() => setSel(i)}
                onClick={() => run(c)}
              >
                <span className="pal-icon">{c.icon}</span>
                <span className="pal-label">{c.label}</span>
                <span className="pal-hint">{c.hint}</span>
              </button>
            </div>
          );
        })}
      </div>
    </Modal>
  );
}

/** Start an agent on a docket you already have, in a new pane: beside any agents already on it. */
export function StartAgent({
  id,
  prompt,
  onClose,
}: {
  id: string;
  prompt?: string;
  onClose: () => void;
}) {
  const hub = useHub();
  const toast = useToast();
  const d = hub.byId.get(id);
  const [folders, setFolders] = useState<string[]>([]);
  const initialWhere = parseAgentWhere(d?.agent?.cwd, d?.agent?.host);
  const [whereVal, setWhereVal] = useState<WhereValue>(() => emptyWhere(initialWhere.cwd, initialWhere.host));
  const [app, setApp] = useState<StartApp>(startAppFor(d?.agent?.app));
  // From the composer's /task: what to do, after reading the docket's brief.
  const [note, setNote] = useState(
    prompt
      ? `Read wh brief ${id}, then: ${prompt}`
      : `Read wh brief ${id}, then work on its intent.`,
  );
  const [busy, setBusy] = useState(false);
  const reqIds = useRef(new RequestIds());
  const others = liveAgents(d);
  const { workers } = useWorkers();
  const repos = useMemo(() => {
    const out = new Set<string>();
    for (const w of workers ?? []) {
      for (const r of w.capabilities?.workspace?.repos ?? []) out.add(r);
    }
    return [...out].sort();
  }, [workers]);
  useEffect(() => {
    get<{ folders: string[]; suggested: string | null }>(
      `/api/folders?docket=${encodeURIComponent(id)}`,
    ).then(
      (r) => {
        setFolders(r.folders);
        if (r.suggested) setWhereVal((w) => (w.cwd || w.host !== "local" ? w : { ...w, cwd: r.suggested! }));
      },
      () => {},
    );
  }, [id]);
  const problem = whereProblem(whereVal);
  const startIt = () => {
    if (busy || problem) return;
    setBusy(true);
    const useLegacy =
      whereVal.workspace === "folder" &&
      (Boolean(d?.shared_from || d?.shared_as) ||
        whereVal.host.startsWith("herdr:") ||
        (whereVal.host === "local" && spawnRuntime(hub.state) === "Herdr"));
    if (useLegacy) {
      post<{ docket: string; pane?: string; others?: number }>(
        "/api/agents/start",
        {
          app,
          cwd: whereVal.cwd.trim(),
          prompt: note.trim() || undefined,
          docket: id,
          host: whereVal.host,
        },
      ).then(
        (r) => {
          rememberFolder(whereVal.host, whereVal.cwd.trim());
          const n = r.others ?? 0;
          toast(
            `${appName(app)} is on ${id}, in ${r.pane ?? `wheelhouse/${id}`}${n ? `, beside ${n} other agent${n > 1 ? "s" : ""}` : ""}`,
          );
          if (prompt) window.dispatchEvent(new CustomEvent("wh-task-started", { detail: id }));
          hub.reload();
          onClose();
        },
        (e: Error) => (setBusy(false), toast(e.message, "error")),
      );
      return;
    }
    const spec = buildRawRunSpec({ docket: id, app, prompt: note, where: whereVal });
    if (!spec) {
      setBusy(false);
      return;
    }
    void submitRun(fetchV1, spec, reqIds.current.for(spec)).then((res) => {
      if (!res.ok) {
        setBusy(false);
        toast(res.message, "error");
        return;
      }
      if (whereVal.workspace === "folder") rememberFolder(whereVal.host, whereVal.cwd.trim());
      runBook.put(res.run);
      toast(`${res.run.alias}: ${appName(app)} ${statusWord(res.run)}`);
      if (prompt) window.dispatchEvent(new CustomEvent("wh-task-started", { detail: id }));
      hub.reload();
      onClose();
    });
  };
  const keys = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
      (e.preventDefault(), startIt());
  };
  return (
    <Modal onClose={onClose} className="new-docket">
      <div className="nd-head">
        <span className="chip">{id}</span>
        <span className="muted nd-crumb">›</span>
        <span className="nd-name">
          {others.length ? "Add an agent" : "Start an agent"}
        </span>
        <span className="spacer" />
        <span className="muted small nd-for" title={d?.title}>
          {d?.title}
        </span>
      </div>
      {others.length > 0 && (
        <div className="nd-beside muted small">
          It joins{" "}
          {others.length === 1 ? "the agent" : `the ${others.length} agents`} on{" "}
          {id}:{" "}
          {others.map((a) => `${appName(a.app)} (${agentLabel(a)})`).join(", ")}
          . They can reach each other with <code>wh send --to @{id}</code>.
        </div>
      )}
      <textarea
        autoFocus
        className="nd-note nd-prompt"
        placeholder="What should the agent do first? Leave it empty to start it idle."
        value={note}
        rows={4}
        onChange={(e) => setNote(e.target.value)}
        onKeyDown={keys}
      />
      <WherePicker
        value={whereVal}
        onChange={setWhereVal}
        docket={id}
        app={app}
        prompt={note}
        suggested={folders}
        repos={repos}
        onKeyDown={keys}
      />
      <div className="nd-row">
        <label className="nd-label">Agent</label>
        <AppPicker app={app} onPick={setApp} />
      </div>
      <div className="nd-foot">
        <span className="muted small nd-hint">
          {whereVal.workspace === "git"
            ? gitWhereHint(whereVal)
            : `${where(hub.state, whereVal.host, workers)}, named ${id}. The agent works on this docket and reads its intent.`}
        </span>
        <span className="spacer" />
        <button
          className="btn btn-primary nd-go"
          disabled={!!problem || busy}
          onClick={startIt}
        >
          {busy ? "Starting…" : "Start agent"} <Kbd>⌘↩</Kbd>
        </button>
      </div>
    </Modal>
  );
}

function gitWhereHint(w: WhereValue): string {
  const repo = w.repo.trim() || "the repo";
  const sha = w.head.trim();
  const ref = w.gitRef?.trim();
  const suffix = sha ? ` @ ${sha.slice(0, 7)}` : ref ? ` (${ref})` : "";
  return `Isolated Git worktree on ${repo}${suffix}.`;
}

/** Where a new agent's pane opens, in words, for the line beside Start. */
function where(
  s: Parameters<typeof spawnRuntime>[0],
  host: string,
  workers?: { worker: string; label: string }[] | null,
): string {
  const [kind, name] = host.includes(":")
    ? host.split(/:(.*)/s)
    : ["local", ""];
  if (kind === "worker") {
    const label = workers?.find((w) => w.worker === name || w.label === name)?.label ?? name;
    return `A new tab on ${label}'s wheelhouse session`;
  }
  if (kind === "herdr")
    return `A new terminal on ${name}, in Herdr's wheelhouse space`;
  if (kind === "rex")
    return `A new tab in ${name}'s wheelhouse session, in Rex`;
  return `A new tab in ${spawnRuntime(s)}'s wheelhouse session`;
}

/** Which agent to start: one button each. */
function AppPicker({
  app,
  onPick,
}: {
  app: StartApp;
  onPick: (a: StartApp) => void;
}) {
  return (
    <div className="seg">
      {startApps.map((a) => (
        <button
          key={a}
          className={app === a ? "on" : ""}
          onClick={() => onPick(a)}
        >
          {appName(a)}
        </button>
      ))}
    </div>
  );
}

export function NewDocket({
  onClose,
  linear,
  agent,
  call,
  docket,
}: {
  onClose: () => void;
  linear?: boolean;
  agent?: boolean;
  call?: boolean;
  docket?: string;
}) {
  const hub = useHub();
  const toast = useToast();
  const [mode, setMode] = useState<"blank" | "linear" | "agent" | "call">(
    call ? "call" : agent ? "agent" : linear ? "linear" : "blank",
  );
  const [whereVal, setWhereVal] = useState<WhereValue>(() => emptyWhere("", lastHost()));
  const [app, setApp] = useState<StartApp>("claude-code");
  const reqIds = useRef(new RequestIds());
  const { workers } = useWorkers();
  const repos = useMemo(() => {
    const out = new Set<string>();
    for (const w of workers ?? []) {
      for (const r of w.capabilities?.workspace?.repos ?? []) out.add(r);
    }
    return [...out].sort();
  }, [workers]);
  // Where agents have worked on this Mac, newest first.
  const folders = Array.from(
    new Set(
      [...(hub.state?.dockets ?? [])]
        .sort((a, b) => (b.updated_at ?? "").localeCompare(a.updated_at ?? ""))
        .filter((d) => !d.agent?.host || d.agent.host === "local")
        .map((d) => d.agent?.cwd)
        .filter((c): c is string => !!c && !c.includes("/.local/share/")),
    ),
  );
  const [opening, setOpening] = useState<string | null>(null);
  const [title, setTitle] = useState("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const create = () => {
    if (!title.trim() || busy) return;
    setBusy(true);
    hub.create(title.trim(), note).then(
      (id) => {
        onClose();
        go(`/d/${id}`);
      },
      () => setBusy(false),
    );
  };
  const keys = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
      (e.preventDefault(), create());
  };
  const head = (
    <div className="nd-head">
      <span className="chip nd-crumb">Wheelhouse</span>
      <span className="muted nd-crumb">›</span>
      <span className="nd-name">New docket</span>
      <span className="spacer" />
      <div className="seg nd-modes">
        <button
          className={mode === "blank" ? "on" : ""}
          onClick={() => setMode("blank")}
          title="A blank docket"
        >
          Blank
        </button>
        <button
          className={mode === "linear" ? "on" : ""}
          onClick={() => setMode("linear")}
          title="From a Linear issue"
        >
          From Linear
        </button>
        <button
          className={mode === "agent" ? "on" : ""}
          onClick={() => setMode("agent")}
          title="Start an agent on a new docket"
        >
          Agent
        </button>
        <button
          className={mode === "call" ? "on" : ""}
          onClick={() => setMode("call")}
          title="A call's transcript: the Listener proposes what it settled for your dockets"
        >
          Call
        </button>
      </div>
    </div>
  );
  if (mode === "call")
    return <NewCall head={head} onClose={onClose} docket={docket} />;
  if (mode === "agent") {
    const problem = whereProblem(whereVal);
    const startIt = () => {
      if (busy || problem) return;
      setBusy(true);
      const useLegacy =
        whereVal.workspace === "folder" &&
        (whereVal.host.startsWith("herdr:") ||
          (whereVal.host === "local" && spawnRuntime(hub.state) === "Herdr"));
      if (useLegacy) {
        post<{ docket: string }>("/api/agents/start", {
          app,
          cwd: whereVal.cwd.trim(),
          prompt: note,
          title: title || undefined,
          host: whereVal.host,
        }).then(
          (r) => {
            rememberFolder(whereVal.host, whereVal.cwd.trim());
            toast(`${r.docket}: ${appName(app)} started in wheelhouse/${r.docket}`);
            hub.reload();
            onClose();
            go(`/d/${r.docket}`);
          },
          (e: Error) => (setBusy(false), toast(e.message, "error")),
        );
        return;
      }
      const spec = buildRawRunSpec({ docket: null, app, prompt: note, title, where: whereVal });
      if (!spec) {
        setBusy(false);
        return;
      }
      void submitRun(fetchV1, spec, reqIds.current.for(spec)).then((res) => {
        if (!res.ok) {
          setBusy(false);
          toast(res.message, "error");
          return;
        }
        if (whereVal.workspace === "folder") rememberFolder(whereVal.host, whereVal.cwd.trim());
        runBook.put(res.run);
        toast(`${res.run.alias}: ${appName(app)} ${statusWord(res.run)}`);
        hub.reload();
        onClose();
        go(`/d/${res.run.docket}`);
      });
    };
    const keys = (e: React.KeyboardEvent) => {
      if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
        (e.preventDefault(), startIt());
    };
    return (
      <Modal onClose={onClose} className="new-docket">
        {head}
        <textarea
          autoFocus
          className="nd-note nd-prompt"
          placeholder="What should the agent do? (its first prompt; the docket is named from it)"
          value={note}
          rows={5}
          onChange={(e) => setNote(e.target.value)}
          onKeyDown={keys}
        />
        <WherePicker
          value={whereVal}
          onChange={setWhereVal}
          docket={null}
          app={app}
          prompt={note}
          title={title}
          suggested={folders}
          repos={repos}
          onKeyDown={keys}
        />
        <div className="nd-row">
          <label className="nd-label">Agent</label>
          <AppPicker app={app} onPick={setApp} />
        </div>
        <div className="nd-foot">
          <span className="muted small nd-hint">
            {whereVal.workspace === "git"
              ? gitWhereHint(whereVal)
              : `${where(hub.state, whereVal.host, workers)}, named after the docket.`}
          </span>
          <span className="spacer" />
          <button
            className="btn btn-primary nd-go"
            disabled={!!problem || busy}
            onClick={startIt}
          >
            {busy ? "Starting…" : "Start agent"} <Kbd>⌘↩</Kbd>
          </button>
        </div>
      </Modal>
    );
  }
  if (mode === "linear")
    return (
      <Modal onClose={onClose} className="new-docket">
        {head}
        <LinearPicker
          busy={opening}
          onPick={(i) => {
            setOpening(i.identifier);
            post<{ docket: string; existing?: boolean; control?: string }>(
              "/api/dockets/from-linear",
              { key: i.identifier },
            ).then(
              (r) => {
                toast(
                  r.existing
                    ? `${i.identifier} is already ${r.docket}`
                    : `${r.docket} created from ${i.identifier}${r.control ? ` on ${r.control}` : ""}`,
                );
                hub.reload();
                onClose();
                go(`/d/${r.docket}`);
              },
              (e: Error) => (setOpening(null), toast(e.message, "error")),
            );
          }}
        />
      </Modal>
    );
  return (
    <Modal onClose={onClose} className="new-docket">
      {head}
      <input
        autoFocus
        className="nd-title"
        placeholder="Docket title"
        value={title}
        onChange={(e) => setTitle(e.target.value)}
        onKeyDown={(e) => {
          keys(e);
          if (e.key === "Enter" && !e.metaKey && !e.ctrlKey)
            (e.preventDefault(),
              document.querySelector<HTMLTextAreaElement>(".nd-note")?.focus());
        }}
      />
      <textarea
        className="nd-note"
        placeholder="Add a note… (it goes on the record, signed as you)"
        value={note}
        rows={4}
        onChange={(e) => setNote(e.target.value)}
        onKeyDown={keys}
      />
      <div className="nd-foot">
        <span className="chip">
          <StatusIcon status="todo" size={12} /> To do
        </span>
        <span className="spacer" />
        <button
          className="btn btn-primary nd-go"
          disabled={!title.trim() || busy}
          onClick={create}
        >
          Create docket <Kbd>⌘↩</Kbd>
        </button>
      </div>
    </Modal>
  );
}

/** A call's transcript, pasted or from a file: a call docket that keeps it, and the Listener reading it (src/calls.rs). */
/** A docket a call's transcript can be kept on: one of your own, open, not itself a call. */
export const callable = (d: {
  id: string;
  status: string;
  protocol?: string | null;
  shared_as?: string | null;
}) =>
  isOwnDocket(d.id) &&
  !d.shared_as &&
  (d.status === "todo" || d.status === "in_progress") &&
  d.protocol !== "call";

/** Add a call's transcript from a docket's page: on that docket. */
export function NewCallModal({
  docket,
  onClose,
  onAdded,
}: {
  docket: string;
  onClose: () => void;
  onAdded?: () => void;
}) {
  const head = (
    <div className="nd-head">
      <span className="chip">{docket}</span>
      <span className="muted">›</span>
      <span className="nd-mode">Add a call</span>
    </div>
  );
  return (
    <NewCall head={head} onClose={onClose} docket={docket} onAdded={onAdded} />
  );
}

function NewCall({
  head,
  onClose,
  docket,
  onAdded,
}: {
  head: ReactNode;
  onClose: () => void;
  docket?: string;
  onAdded?: () => void;
}) {
  const hub = useHub();
  const toast = useToast();
  const dockets = (hub.state?.dockets ?? []).filter(callable);
  const [on, setOn] = useState(
    docket && dockets.some((d) => d.id === docket) ? docket : "",
  );
  const [title, setTitle] = useState("");
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const read = (f: File | undefined) => {
    if (!f) return;
    if (f.size > CALL_MAX)
      return toast(
        `${f.name} is over ${Math.round(CALL_MAX / 1000)} KB: a transcript is at most that`,
        "error",
      );
    f.text().then(
      (t) => (
        setText(t),
        setTitle((x) => x || f.name.replace(/\.[a-z0-9]+$/i, ""))
      ),
      () => toast(`${f.name} couldn't be read`, "error"),
    );
  };
  const add = () => {
    if (!text.trim() || busy) return;
    setBusy(true);
    post<{ docket: string; call: number }>("/api/calls", {
      docket: on || undefined,
      title: title.trim() || undefined,
      transcript: text,
    }).then(
      (r) => {
        toast(`${r.docket}: the Listener is reading the call`);
        hub.reload();
        onAdded?.();
        onClose();
        go(`/d/${r.docket}`);
      },
      (e: Error) => (setBusy(false), toast(e.message, "error")),
    );
  };
  const keys = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
      (e.preventDefault(), add());
  };
  return (
    <Modal onClose={onClose} className="new-docket">
      {head}
      <input
        className="nd-title"
        placeholder="What the call was (Webhooks sync)"
        value={title}
        onChange={(e) => setTitle(e.target.value)}
        onKeyDown={keys}
      />
      <label className="nd-on small">
        <span className="muted">About</span>
        <select
          className="set-select"
          value={on}
          onChange={(e) => setOn(e.target.value)}
        >
          <option value="">No one docket: a docket of its own</option>
          {dockets.map((d) => (
            <option key={d.id} value={d.id}>
              {d.id} · {d.title}
            </option>
          ))}
        </select>
      </label>
      <textarea
        autoFocus
        className="nd-note nd-transcript"
        placeholder="Paste the call's transcript, or drop its file here (.txt, .vtt, .srt, .md)"
        value={text}
        rows={10}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={keys}
        onDragOver={(e) => e.preventDefault()}
        onDrop={(e) => (e.preventDefault(), read(e.dataTransfer.files[0]))}
      />
      <div className="nd-foot">
        <label className="btn btn-small btn-ghost nd-file">
          Choose file…
          <input
            type="file"
            accept=".txt,.vtt,.srt,.md,text/plain"
            hidden
            onChange={(e) => read(e.target.files?.[0])}
          />
        </label>
        <span className="muted small nd-hint">
          {on
            ? `The Listener reads it against ${on}: its intent, decisions and agents, and proposes.`
            : "The Listener reads it against your open dockets and proposes."}{" "}
          Nothing changes until you apply it.
        </span>
        <span className="spacer" />
        <button
          className="btn btn-primary nd-go"
          disabled={!text.trim() || busy || text.length > CALL_MAX}
          onClick={add}
        >
          {busy ? "Adding…" : "Add call"} <Kbd>⌘↩</Kbd>
        </button>
      </div>
    </Modal>
  );
}

/** A transcript is at most this long (src/calls.rs MAX_TRANSCRIPT). */
const CALL_MAX = 400_000;
