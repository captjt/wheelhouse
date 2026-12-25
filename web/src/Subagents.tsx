import { useState } from "react";
import type { Docket } from "./api";
import { AppAvatar, IconChevron, LiveIcon } from "./icons";
import { ago, useData } from "./live";
import {
  agentKey,
  callerName,
  earlierLabel,
  formatTokens,
  groupAgents,
  plural,
  summaryText,
  trimmed,
  visibleAgents,
  type Answer,
  type Sub,
} from "./subagents-data";
import { Prose } from "./ui";

// What the docket's agents spawned (src/subagents.rs): persisted finished
// summaries merged with live local scans and remote-worker caches.

const POLL = 10_000;
const live = (s: Sub["state"]) => ({ running: "working", done: "done", idle: "idle", stopped: "error" })[s];
const word = (s: Sub["state"]) => ({ running: "Running", done: "Done", idle: "Quiet", stopped: "Stopped" })[s];

/** `fold`: each agent's are a tap away (a phone, where a hundred would bury the rest); those running show. */
export function SubagentsSection({ d, fold }: { d: Docket; fold?: boolean }) {
  // Subagents run in an agent's turn, read from its transcripts and remote
  // worker caches: docket events refresh promptly, with a periodic fallback.
  const { data } = useData<Answer>(`/api/dockets/${d.id}/subagents`, { docket: d.id }, { every: POLL, gap: POLL });
  const [earlier, setEarlier] = useState(false);
  const [open, setOpen] = useState<string | null>(null);
  const [unfolded, setUnfolded] = useState<ReadonlySet<string>>(new Set());
  const toggle = (key: string) =>
    setUnfolded((s) => {
      const next = new Set(s);
      if (!next.delete(key)) next.add(key);
      return next;
    });

  const agents = visibleAgents(data?.agents ?? []);
  if (!data || agents.length === 0) return null;

  const groups = groupAgents(agents);
  const shown = earlier ? groups : groups.slice(0, 1);
  const rest = groups.slice(1).reduce((n, g) => n + g.agents.reduce((m, a) => m + a.subagents.length, 0), 0);
  const summary = summaryText(data);

  return (
    <section className="subagents">
      <div className="artifacts-head">
        <span className="artifacts-label">Subagents</span>
        {summary && <span className="muted small">{summary}</span>}
      </div>
      {shown.map((g) => (
        <div key={g.key} className="sa-group">
          {groups.length > 1 && g.round != null && <div className="art-group-label">Round {g.round}</div>}
          {g.agents.map((a) => {
            const ak = agentKey(a);
            const tip = `${a.cwd}${trimmed(a.session) ? `\nsession ${trimmed(a.session)}` : ""}`;
            const worker = trimmed(a.worker);
            const note = trimmed(a.tracking_note);
            const metaParts: string[] = [];
            if (a.subagents.length > 0) metaParts.push(plural(a.subagents.length, "subagent"));
            if (worker) metaParts.push(`on ${worker}`);
            if (a.began_at) metaParts.push(ago(a.began_at));
            const head = (
              <>
                <AppAvatar app={a.app === "claude" ? "claude-code" : a.app} size={16} />
                <span className="sa-agent-label">{a.label}</span>
                {metaParts.length > 0 && <span className="muted small">{metaParts.join(" · ")}</span>}
              </>
            );
            const canFold = Boolean(fold && a.subagents.length > 0);
            const list = canFold && !unfolded.has(ak) ? a.subagents.filter((s) => s.state === "running") : a.subagents;
            return (
              <div key={ak} className="sa-agent">
                {canFold ? (
                  <button
                    type="button"
                    className={`sa-agent-head sa-fold${unfolded.has(ak) ? " open" : ""}`}
                    aria-expanded={unfolded.has(ak)}
                    title={tip}
                    onClick={() => toggle(ak)}
                  >
                    {head}
                    <span className="spacer" />
                    <IconChevron size={12} />
                  </button>
                ) : (
                  <div className="sa-agent-head" title={tip}>
                    {head}
                  </div>
                )}
                {a.subagents.length === 0 && note ? (
                  <div className="sa-note muted small">{note}</div>
                ) : (
                  <ul className="sa-list">
                    {list.map((s) => {
                      const k = `${ak}/${s.id}`;
                      const expanded = open === k;
                      const depth = Math.max(1, s.depth ?? 1);
                      const task = trimmed(s.task);
                      const title = trimmed(s.title);
                      const words = trimmed(s.words);
                      const tok = formatTokens(s.tokens);
                      return (
                        <li key={k} className={`sa-row sa-${s.state}${expanded ? " open" : ""}`} style={{ paddingLeft: 6 + (depth - 1) * 16 }}>
                          <button className="sa-line" onClick={() => setOpen(expanded ? null : k)} aria-expanded={expanded} title={title || task || s.name}>
                            {depth > 1 && (
                              <span className="sa-nest" aria-hidden="true">
                                ↳
                              </span>
                            )}
                            <span title={word(s.state)}>
                              <LiveIcon state={live(s.state)} size={12} />
                            </span>
                            <span className="sa-name">{s.name}</span>
                            {task && <span className="sa-task">{task}</span>}
                            <span className="spacer" />
                            <span className="sa-meta">
                              <span className="sa-model">{[s.model, s.effort].filter(Boolean).join(" · ")}</span>
                              {tok ? <span className="sa-tok">{tok}</span> : null}
                              <span className="sa-when" title={s.last_at ?? ""}>
                                {s.state === "running" ? word(s.state) : s.last_at ? ago(s.last_at) : ""}
                              </span>
                            </span>
                          </button>
                          {expanded && (
                            <div className="sa-words">
                              {words ? <Prose text={words} /> : <span className="muted small">Nothing said yet.</span>}
                              <div className="muted small sa-ids">
                                {word(s.state)}
                                {s.started_at ? ` · started ${ago(s.started_at)}` : ""}
                                {` · spawned by ${callerName(a, s)}`}
                                {s.background ? " · in the background" : ""} · <span className="mono-s">{s.id}</span>
                              </div>
                            </div>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                )}
              </div>
            );
          })}
        </div>
      ))}
      {groups.length > 1 && (
        <button className="btn btn-small btn-ghost sa-more" onClick={() => setEarlier(!earlier)}>
          {earlierLabel(earlier, groups.length - 1, rest)}
        </button>
      )}
    </section>
  );
}
