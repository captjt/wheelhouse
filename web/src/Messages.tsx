import { useEffect, useRef, useState } from "react";
import { appName, appOfName, type Msg } from "./api";
import { macName, waitingOn, type FleetMessage } from "./fleet";
import { AppAvatar, HubAvatar, IconExternal } from "./icons";
import { onThisMac } from "./Pane";
import { agoLong, useHub } from "./live";
import { Kbd, Prose, useToast } from "./ui";
import {
  UNDO_MS,
  bodyPreview,
  cancelDelayedAction,
  isDiscardOption,
  isReviseOption,
  scheduleDelayedAction,
  usePendingActions,
} from "./undo";

export const discardActionKey = (id: number) => `discard:m:${id}`;

/** Schedules a 5-second delayed Discard reply on a message, with Undo in both toast and button. */
export function scheduleDiscardMessage(
  hub: Pick<ReturnType<typeof useHub>, "replyTo">,
  toast: ReturnType<typeof useToast>,
  m: Pick<Msg, "id">,
  text: string,
  choice: string,
  hooks?: { onStart?: () => void; onDone?: () => void; onCancel?: () => void },
) {
  const key = discardActionKey(m.id);
  const handle = scheduleDelayedAction({
    key,
    delayMs: UNDO_MS,
    onCommit: () => {
      hooks?.onStart?.();
      void hub.replyTo(m.id, text, choice).finally(() => hooks?.onDone?.());
    },
    onCancel: hooks?.onCancel,
  });
  toast("Discarding in 5s…", undefined, {
    label: "Undo",
    run: () => {
      if (handle.cancel()) toast("Cancelled discard");
    },
  });
  return handle;
}

/** A message waiting for you: its words, its options as buttons, and a reply. */
export function MessageCard({
  m,
  compact,
  reviseChoice,
  reviseSeq,
  replySeq,
  onReviseClose,
}: {
  m: Msg;
  compact?: boolean;
  reviseChoice?: string | null;
  reviseSeq?: number;
  replySeq?: number;
  onReviseClose?: () => void;
}) {
  const hub = useHub();
  const toast = useToast();
  const pending = usePendingActions();
  const [text, setText] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [revising, setRevising] = useState<string | null>(null);
  const [compactReply, setCompactReply] = useState(false);
  const reviseRef = useRef<HTMLTextAreaElement>(null);
  const replyRef = useRef<HTMLTextAreaElement>(null);

  const discardKey = discardActionKey(m.id);
  const discardPending = pending.has(discardKey);

  useEffect(() => {
    if (reviseChoice) {
      setRevising(reviseChoice);
      setCompactReply(false);
      window.setTimeout(() => reviseRef.current?.focus(), 0);
    }
  }, [reviseChoice, reviseSeq]);

  useEffect(() => {
    if (replySeq) {
      setRevising(null);
      if (compact) setCompactReply(true);
      window.setTimeout(() => replyRef.current?.focus(), 0);
    }
  }, [replySeq, compact]);

  const closeRevise = () => {
    setRevising(null);
    onReviseClose?.();
  };

  const sendNow = (body: string, choice?: string) => {
    setBusy(choice ?? "reply");
    hub.replyTo(m.id, body, choice).finally(() => {
      setBusy(null);
      setText("");
      setRevising(null);
      setCompactReply(false);
      onReviseClose?.();
    });
  };

  const answer = (choice?: string) => {
    if (busy) return;
    if (choice && isReviseOption(choice) && !text.trim()) {
      setRevising(choice);
      setCompactReply(false);
      window.setTimeout(() => reviseRef.current?.focus(), 0);
      return;
    }
    if (choice && isDiscardOption(choice)) {
      if (discardPending) {
        if (cancelDelayedAction(discardKey)) toast("Cancelled discard");
        return;
      }
      scheduleDiscardMessage(hub, toast, m, text, choice, {
        onStart: () => setBusy(choice),
        onDone: () => {
          setBusy(null);
          setText("");
          setRevising(null);
        },
      });
      return;
    }
    if (!choice && !text.trim()) return;
    sendNow(text, choice);
  };

  const sendRevision = () => {
    if (busy || !revising || !text.trim()) return;
    sendNow(text.trim(), revising);
  };

  const preview = compact ? bodyPreview(m.body, 3) : "";

  return (
    <div className="msg-card">
      <div className="msg-head">
        {m.from === "wheelhouse" ? (
          <HubAvatar size={18} />
        ) : (
          <AppAvatar app={appOfName(m.from_app)} size={18} />
        )}
        <strong>{msgFrom(m)}</strong>
        <span className="muted">
          {m.options.length ? "asks you" : "wrote to you"}
        </span>
        {m.subject && <span className="msg-subject">· {m.subject}</span>}
        <span className="spacer" />
        <span className="act-time">{agoLong(m.created_at)}</span>
        <span className="row-id">#{m.id}</span>
      </div>
      {compact ? (
        preview && <div className="msg-body-preview">{preview}</div>
      ) : (
        <div className="msg-body">
          <Prose text={m.body} />
        </div>
      )}
      {m.preview && (
        <div className="msg-preview">
          {m.preview.down ? (
            <span className="muted small">
              The preview is down: {m.preview.down}.
            </span>
          ) : (
            <a
              className="btn btn-small btn-primary"
              href={onThisMac() ? m.preview.local : m.preview.url}
              target="_blank"
              rel="noreferrer"
              onClick={(e) => e.stopPropagation()}
            >
              Open preview <IconExternal size={11} />
            </a>
          )}
          <span className="muted small mono-s">:{m.preview.app_port}</span>
        </div>
      )}
      {m.options.length > 0 && (
        <div className="msg-options">
          {m.options.map((o, i) => {
            const isDiscard = isDiscardOption(o);
            const isPendingDiscard = isDiscard && discardPending;
            const isRevisingThis = revising === o;
            const cls = [
              "btn btn-small",
              i === 0 && !isDiscard ? "btn-approve" : "",
              isPendingDiscard ? "btn-undo-pending" : "",
              isRevisingThis ? "btn-revising" : "",
            ]
              .filter(Boolean)
              .join(" ");
            return (
              <button
                key={o}
                className={cls}
                disabled={!!busy || (discardPending && !isPendingDiscard)}
                onClick={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  answer(o);
                }}
              >
                {isPendingDiscard
                  ? "Discarding… Undo"
                  : busy === o
                    ? "Sending…"
                    : o}
              </button>
            );
          })}
        </div>
      )}
      {revising && (
        <div
          className="msg-revise"
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
          <textarea
            ref={reviseRef}
            placeholder="What should change?"
            value={text}
            rows={2}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                sendRevision();
              } else if (e.key === "Escape") {
                e.preventDefault();
                closeRevise();
              }
            }}
          />
          <div className="msg-revise-bar">
            <button
              type="button"
              className="btn btn-small btn-primary"
              disabled={!text.trim() || !!busy}
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                sendRevision();
              }}
            >
              {busy === revising ? "Sending…" : "Send revision"} <Kbd>⌘↩</Kbd>
            </button>
            <button
              type="button"
              className="btn btn-small btn-ghost"
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                closeRevise();
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}
      {compact && !revising && compactReply && (
        <div
          className="msg-revise"
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
          <textarea
            ref={replyRef}
            placeholder={`Reply to ${msgFrom(m)}…`}
            value={text}
            rows={2}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                answer();
              } else if (e.key === "Escape") {
                e.preventDefault();
                setCompactReply(false);
              }
            }}
          />
          <div className="msg-revise-bar">
            <button
              type="button"
              className="btn btn-small btn-primary"
              disabled={!text.trim() || !!busy}
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                answer();
              }}
            >
              {busy === "reply" ? "Sending…" : "Reply"} <Kbd>⌘↩</Kbd>
            </button>
            <button
              type="button"
              className="btn btn-small btn-ghost"
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                setCompactReply(false);
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}
      {!compact && !revising && (
        <div className="msg-reply">
          <textarea
            ref={replyRef}
            placeholder={
              m.options.length
                ? "Add words to your choice, or answer in your own…"
                : `Reply to ${msgFrom(m)}…`
            }
            value={text}
            rows={1}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
                (e.preventDefault(), answer());
            }}
          />
          <button
            className="btn btn-small"
            disabled={!text.trim() || !!busy}
            onClick={() => answer()}
          >
            Reply <Kbd>⌘↩</Kbd>
          </button>
          <button
            className="btn btn-small btn-ghost"
            onClick={() => hub.fileMessage(m.id)}
            title="File it without answering"
          >
            Done
          </button>
        </div>
      )}
    </div>
  );
}

export const msgTitle = (m: Msg) =>
  m.subject ||
  m.body
    .split("\n")
    .find((l) => l.trim())
    ?.trim() ||
  `Message #${m.id}`;
export const msgFrom = (m: Msg) =>
  m.from === "wheelhouse"
    ? "Wheelhouse"
    : m.from_member
      ? `${m.from_member}'s ${m.from_app || "agent"}`
      : m.from_app || appName(m.from);

/** An agent's message to you on another Mac: answered from here through that
 * Mac's hub, at once; while it's asleep, shown greyed with nothing to press. */
export function FleetMessageCard({
  m,
  compact,
}: {
  m: FleetMessage;
  compact?: boolean;
}) {
  const hub = useHub();
  const [text, setText] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [replying, setReplying] = useState(!compact);
  const shut = m.answers === false;
  const off = !!m.away || shut || !!busy;
  const send = (choice?: string) => {
    if (off || (!choice && !text.trim())) return;
    setBusy(choice ?? "reply");
    hub
      .replyThere(m, text, choice)
      .then(
        () => setText(""),
        () => {},
      )
      .finally(() => setBusy(null));
  };
  const from = `${m.from_app ? appName(m.from_app) : m.from} on ${macName(m.node)}`;
  const stop = (e: {
    preventDefault: () => void;
    stopPropagation: () => void;
  }) => {
    e.preventDefault();
    e.stopPropagation();
  };
  return (
    <div className={`msg-card${m.away ? " msg-away" : ""}`}>
      <div className="msg-head">
        <AppAvatar app={appOfName(m.from_app ?? undefined)} size={18} />
        <strong>{from}</strong>
        <span className="muted">
          {m.options.length ? "asks you" : "wrote to you"}
        </span>
        {m.subject && <span className="msg-subject">· {m.subject}</span>}
        <span className="spacer" />
        <span className="node-chip">{m.node}</span>
        {m.created_at && (
          <span className="act-time">{agoLong(m.created_at)}</span>
        )}
      </div>
      {compact ? (
        <div className="msg-body-preview">{bodyPreview(m.body, 3)}</div>
      ) : (
        <div className="msg-body">
          <Prose text={m.body} />
        </div>
      )}
      {m.cut && (
        <div className="muted small">
          Cut short here: read it whole on {m.node}.
        </div>
      )}
      {m.away && (
        <div className="inbox-stale-note">
          {waitingOn(m.node)}: you can answer once it's back.
        </div>
      )}
      {shut && !m.away && (
        <div className="inbox-stale-note">
          {macName(m.node)} doesn't take this Mac's answers: answer it on {macName(m.node)}, or
          add this Mac to fleet.answer in its settings.
        </div>
      )}
      {m.options.length > 0 && (
        <div className="msg-options">
          {m.options.map((o, i) => (
            <button
              key={o}
              className={`btn btn-small${i === 0 ? " btn-approve" : ""}`}
              disabled={off}
              onClick={(e) => {
                stop(e);
                send(o);
              }}
            >
              {busy === o ? "Sending…" : o}
            </button>
          ))}
        </div>
      )}
      {compact && !replying && !m.away && (
        <span className="inbox-msg-inline-bar">
          <button
            type="button"
            className="btn btn-small"
            onClick={(e) => {
              stop(e);
              setReplying(true);
            }}
          >
            Reply
          </button>
        </span>
      )}
      {replying && !m.away && (
        <div className="msg-reply" onClick={stop}>
          <textarea
            placeholder={
              m.options.length
                ? "Add words to your choice, or answer in your own…"
                : `Reply to ${from}…`
            }
            value={text}
            rows={compact ? 2 : 1}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey))
                (e.preventDefault(), send());
              else if (e.key === "Escape" && compact) setReplying(false);
            }}
          />
          <button
            className="btn btn-small"
            disabled={off || !text.trim()}
            onClick={() => send()}
          >
            {busy === "reply" ? "Sending…" : "Reply"} <Kbd>⌘↩</Kbd>
          </button>
        </div>
      )}
    </div>
  );
}
