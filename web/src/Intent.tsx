import { useCallback, useMemo, useRef, useState } from "react";
import { actorName, post, type Decision, type Docket, type EntryView } from "./api";
import { IconEdit, IconHistory, IconIssue } from "./icons";
import { agoLong, stamp, useHub } from "./live";
import { Kbd, Modal, Prose, useToast } from "./ui";
import { docketFrom } from "./hubs.ts";
import { MarkdownEditor, type EditorHandle } from "./Editor";
import { renderMarkdown, toggleTask } from "./markdown";
import { stillAdding } from "./images";
import { lineDiff } from "./diff";

/** Who wrote an intent version, in words. */
function author(e: { actor: EntryView["actor"]; data: EntryView["data"] }, d: Docket, me?: string | null) {
  if (e.data?.source === "linear") return e.data?.taken_by ? `Linear (${e.data.key}), taken by you` : `Linear (${e.data?.key ?? d.linear?.key ?? "issue"})`;
  if (e.data?.source === "review") return "Wheelhouse, from the PR";
  return actorName(e.actor, d.id, me);
}

/**
 * The docket's living spec: what it's for, how you'll know it's done, what's
 * out of scope. Each edit is a new version on the record, by whoever made it.
 */
export function IntentSection({ d, entries, onSaved, locked }: { d: Docket; entries: EntryView[]; onSaved: () => void; locked?: string | null }) {
  const toast = useToast();
  const me = useHub().state?.team?.workspace?.you;
  const [editing, setEditing] = useState(false);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [history, setHistory] = useState(false);
  const area = useRef<EditorHandle>(null);
  const versions = useMemo(() => entries.filter((e) => e.kind === "intent"), [entries]);
  const current = versions[versions.length - 1];
  const intent = d.intent;
  // Linear's description moved on while the intent was edited here.
  // A Review's intent comes from its PR, not the issue's description.
  const linearAhead = d.protocol !== "review" && !!d.linear?.description && intent?.source !== "linear" && d.linear.description.trim() !== (intent?.body ?? "").trim() && !!intent;

  // Written on the other Mac now (its pen is there): read here, changed there.
  const edit = () => {
    if (locked) return;
    setText(intent?.body ?? "");
    setEditing(true);
    window.setTimeout(() => area.current?.focus(), 0);
  };
  // Ticking a box in the intent saves a new version, as an edit would.
  const tick = useCallback(
    (index: number, checked: boolean): Promise<boolean> => {
      const body = d.intent?.body ?? "";
      const count = renderMarkdown(body).querySelectorAll("input").length;
      const next = toggleTask(body, index, checked, count);
      if (next === null) {
        toast("That box isn't plain in the text: edit the intent to change it", "error");
        return Promise.resolve(false);
      }
      return post(`/api/dockets/${d.id}/intent`, { body: next }).then(
        () => (toast(`${d.id}: ${checked ? "ticked off" : "unticked"}, saved as version ${(d.intent_versions ?? 0) + 1}`), onSaved(), true),
        (e: Error) => (toast(e.message, "error"), false),
      );
    },
    [d.id, d.intent?.body, d.intent_versions, onSaved, toast],
  );
  const save = () => {
    // ⌘↩ while an image is still going up: wait for it.
    if (busy || stillAdding(text)) return;
    setBusy(true);
    post(`/api/dockets/${d.id}/intent`, { body: text }).then(
      () => {
        setBusy(false);
        setEditing(false);
        toast(`${d.id}: intent saved as version ${(d.intent_versions ?? 0) + 1}`);
        onSaved();
      },
      (e: Error) => {
        setBusy(false);
        toast(e.message, "error");
      },
    );
  };
  const takeLinear = () =>
    post(`/api/dockets/${d.id}/intent`, { take_linear: true }).then(
      () => (toast(`${d.id} follows ${d.linear?.key}'s description again`), onSaved()),
      (e: Error) => toast(e.message, "error"),
    );

  if (!intent?.body.trim() && !editing) {
    return (
      <section className="intent intent-folded">
        <div className="empty-inline">
          <span className="empty-inline-text">No intent yet</span>
          <span className="spacer" />
          {versions.length > 0 && (
            <button className="btn btn-ghost btn-small" onClick={() => setHistory(true)}>
              <IconHistory size={13} /> History
            </button>
          )}
          {!locked && (
            <button className="btn btn-ghost btn-small" onClick={edit} title="Write what this docket is for, how you'll know it's done, and what's out of scope">
              Add intent
            </button>
          )}
        </div>
        {history && <IntentHistory d={d} me={me} versions={versions} onClose={() => setHistory(false)} />}
      </section>
    );
  }

  return (
    <section className={`intent${editing ? " editing" : ""}`}>
      <div className="intent-head">
        <span className="intent-label">Intent</span>
        {intent && current && (
          <span className="intent-meta" title={stamp(intent.at)}>
            v{d.intent_versions} · {author(current, d, me)} · {agoLong(intent.at)}
          </span>
        )}
        <span className="spacer" />
        {versions.length > 1 && !editing && (
          <button className="btn btn-ghost btn-small" onClick={() => setHistory(true)}>
            <IconHistory size={13} /> History
          </button>
        )}
        {!editing && intent && !locked && (
          <button className="btn btn-ghost btn-small" onClick={edit} title="Edit the intent">
            <IconEdit size={13} /> Edit
          </button>
        )}
      </div>
      {linearAhead && !editing && !locked && (
        <div className="intent-notice">
          <IconIssue size={14} />
          <span>
            {d.linear?.key}'s description in Linear has changed since this was edited here.
          </span>
          <span className="spacer" />
          <button className="btn btn-small" onClick={takeLinear}>
            Use Linear's version
          </button>
        </div>
      )}
      {editing ? (
        <div className="intent-editor">
          <MarkdownEditor
            ref={area}
            value={text}
            onChange={setText}
            onSubmit={save}
            onCancel={() => setEditing(false)}
            // Images are kept by the hub this app came from: not on another Mac's docket (fleet phase 8).
            images={!docketFrom(d.id)}
            placeholder={"What must be true when this is done?\n\n## Acceptance\n- [ ] …\n\n## Out of scope\n- …"}
            footer={
              <div className="intent-bar">
                <span className="muted small">{stillAdding(text) ? "Adding images…" : docketFrom(d.id) ? "Each save is a new version on the record, signed as you. Images go in from that Mac's own app." : "Each save is a new version on the record, signed as you. Paste or drop a mockup to put it in."}</span>
                <span className="spacer" />
                <button className="btn btn-small" onClick={() => setEditing(false)}>
                  Cancel
                </button>
                <button className="btn btn-primary btn-small" disabled={busy || stillAdding(text) || text.trim() === (intent?.body ?? "").trim()} onClick={save}>
                  Save <Kbd>⌘↩</Kbd>
                </button>
              </div>
            }
          />
        </div>
      ) : intent?.body.trim() ? (
        <div className="intent-body" onDoubleClick={edit}>
          <Prose text={intent.body} onTask={locked ? undefined : tick} />
        </div>
      ) : (
        <button className="intent-empty" onClick={edit} disabled={!!locked}>
          Write the intent: what this docket is for, how you'll know it's done, and what's out of scope. Agents read it with <code>wh brief</code>.
        </button>
      )}
      {history && <IntentHistory d={d} me={me} versions={versions} onClose={() => setHistory(false)} />}
    </section>
  );
}

function IntentHistory({ d, me, versions, onClose }: { d: Docket; me?: string | null; versions: EntryView[]; onClose: () => void }) {
  const [i, setI] = useState(versions.length - 1);
  const v = versions[i];
  const prev = versions[i - 1];
  const diff = useMemo(() => lineDiff(prev?.body ?? "", v?.body ?? ""), [prev, v]);
  const [view, setView] = useState<"rendered" | "changes">("rendered");
  const showing = prev ? view : "rendered";
  return (
    <Modal onClose={onClose} className="history-modal">
      <div className="hist">
        <div className="hist-list">
          <div className="pal-group">Versions</div>
          {versions
            .map((x, n) => ({ x, n }))
            .reverse()
            .map(({ x, n }) => (
              <button key={x.seq} className={`hist-item${n === i ? " sel" : ""}`} onClick={() => setI(n)}>
                <span className="hist-v">v{n + 1}</span>
                <span className="hist-who">{author(x, d, me)}</span>
                <span className="hist-at">{agoLong(x.at)}</span>
              </button>
            ))}
        </div>
        <div className="hist-body">
          <div className="hist-title">
            v{i + 1} · {author(v, d, me)} · {stamp(v.at)}
            <span className="spacer" />
            {prev ? (
              <span className="seg seg-text hist-seg">
                <button className={showing === "rendered" ? "on" : ""} onClick={() => setView("rendered")}>
                  Rendered
                </button>
                <button className={showing === "changes" ? "on" : ""} onClick={() => setView("changes")} title={`What changed from v${i}`}>
                  Changes
                </button>
              </span>
            ) : (
              <span className="muted small">first version</span>
            )}
          </div>
          {showing === "rendered" ? (
            <div className="hist-rendered">
              <Prose text={v?.body ?? ""} />
            </div>
          ) : (
            <pre className="diff">
              {diff.map((l, n) => (
                <div key={n} className={`dl dl-${l.op}`}>
                  <span className="dl-op">{l.op === "add" ? "+" : l.op === "del" ? "−" : " "}</span>
                  {l.text || " "}
                </div>
              ))}
            </pre>
          )}
        </div>
      </div>
    </Modal>
  );
}

/** Decisions in force: what an agent asked you, and the answer that stands.
 * An answered one can stand for its repo: it goes in the repo's notes, so
 * later briefs there carry it. */
export function DecisionsSection({ decisions, docket, repo, showEmpty }: { decisions: Decision[]; docket?: string; repo?: string | null; showEmpty?: boolean }) {
  const toast = useToast();
  // What you made standing here, and what the hub refused, by decision.
  const [made, setMade] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState<string | null>(null);
  const [err, setErr] = useState<Record<string, string>>({});
  if (!decisions.length) {
    if (!showEmpty) return null;
    return (
      <section className="decisions decisions-folded">
        <div className="empty-inline">
          <span className="empty-inline-text">No decisions yet</span>
          <span className="spacer" />
          <span className="muted small">
            Use <code>/decide</code> in Activity
          </span>
        </div>
      </section>
    );
  }
  const open = decisions.filter((d) => !d.answer).length;
  const stand = (key: string) => {
    if (!docket || busy) return;
    setBusy(key);
    post<{ seq: number; repo: string; rule: string }>(`/api/dockets/${docket}/standing`, { key }).then(
      (r) => {
        setBusy(null);
        setMade((m) => ({ ...m, [key]: r.repo }));
        toast(`Standing in ${r.repo}: ${r.rule}`);
      },
      (e: Error) => {
        setBusy(null);
        setErr((x) => ({ ...x, [key]: e.message }));
      },
    );
  };
  return (
    <section className="decisions">
      <div className="intent-head">
        <span className="intent-label">Decisions</span>
        <span className="intent-meta">
          {decisions.length - open} in force{open ? ` · ${open} waiting on you` : ""}
        </span>
      </div>
      <ul className="dec-list">
        {decisions.map((d) => (
          <li key={d.key} className={`dec${d.answer ? "" : " open"}`} title={`${d.message == null ? `Decided by ${d.asked_by}` : `${d.key} · asked by ${d.asked_by}`}, ${stamp(d.asked_at)}${d.options.length ? `\nOptions: ${d.options.join(" · ")}` : ""}${!d.answer ? `\nAnswer it in the composer: /decide ${d.key} …` : ""}`}>
            <span className="dec-mark">{d.answer ? "✓" : "?"}</span>
            {d.question && <span className="dec-q">{d.question}</span>}
            {d.question && <span className="dec-arrow">→</span>}
            <span className="dec-a">{d.answer ?? "waiting on you"}</span>
            <span className="dec-by">
              {d.answer ? (d.by === "stood" ? "the recommendation stood" : d.by === "you" ? "you" : d.by) : ""}
              {d.at ? ` · ${agoLong(d.at)}` : ""}
            </span>
            {d.answer && docket && repo && (
              made[d.key] ? (
                <span className="dec-standing">standing in {made[d.key]}</span>
              ) : (
                <button className="dec-stand" disabled={busy === d.key} onClick={() => stand(d.key)} title={`Add it to ${repo}'s notes as a standing rule: later briefs in ${repo} carry it`}>
                  {busy === d.key ? "Making it standing…" : `Make standing for ${repo}`}
                </button>
              )
            )}
            {d.note && <span className="dec-note">“{d.note}”</span>}
            {err[d.key] && <span className="dec-err">{err[d.key]}</span>}
          </li>
        ))}
      </ul>
    </section>
  );
}
