import { useEffect, useRef, useState } from "react";
import { fetchV1, runBook, since, useDocketLineages, useDocketRuns } from "./book";
import type { Docket } from "./api";
import { docketFrom } from "./hubs";
import {
  describeLostAttempt,
  excludeWhyLabel,
  isNonIgnoredExclusion,
  lineageGuidance,
  lineageStateLabel,
  lineageTone,
  sendMoveLineage,
  sendPreviewMove,
  sendRestoreFromBranch,
  type LineageCommandSent,
} from "./lineages";
import { useClock, useHub } from "./live";
import { newCommandId, type LineageView, type PreviewMove, type RunState } from "./runs";
import { Modal, useToast } from "./ui";

// Writable workspace lineage panel and move / restore modals (docs/fleet-v2.md §26.5, §28.4, M4-H).

export function LineageChip({ state }: { state: LineageView["state"] }) {
  return <span className={`run-chip run-${lineageTone(state)}`}>{lineageStateLabel(state)}</span>;
}

/** Docket-level writable lineage cards (quiet when empty). */
export function DocketLineagesPanel({ d }: { d: Docket }) {
  useClock();
  const isRemote = !!docketFrom(d.id);
  const { runs } = useDocketRuns(isRemote ? null : d.id);
  const probeBuild = !isRemote && d.protocol === "build";
  const { lineages, resyncing } = useDocketLineages(isRemote ? null : d.id, probeBuild);
  const [modal, setModal] = useState<{ lineage: LineageView; mode: "move" | "restore" } | null>(null);

  if (isRemote || resyncing || !lineages || lineages.length === 0) return null;

  return (
    <section className="runs lineage-section" aria-label="Workspace lineage">
      <div className="artifacts-head">
        <span className="artifacts-label">Workspace lineage</span>
        <span className="muted small">{lineages.length === 1 ? lineages[0].lineage : `${lineages.length} lineages`}</span>
      </div>
      <div className="lineage-cards">
        {lineages.map((lin) => (
          <LineageCard
            key={lin.lineage}
            lineage={lin}
            runs={runs ?? []}
            onMove={() => setModal({ lineage: lin, mode: "move" })}
            onRestore={() => setModal({ lineage: lin, mode: "restore" })}
          />
        ))}
      </div>
      {modal && modal.mode === "move" && (
        <LineageMoveModal
          key={`move:${modal.lineage.lineage}`}
          lineage={runBook.lineage(modal.lineage.lineage) ?? modal.lineage}
          runs={runs ?? []}
          onSwitchToRestore={() => setModal({ lineage: runBook.lineage(modal.lineage.lineage) ?? modal.lineage, mode: "restore" })}
          onClose={() => setModal(null)}
        />
      )}
      {modal && modal.mode === "restore" && (
        <LineageRestoreModal
          key={`restore:${modal.lineage.lineage}`}
          lineage={runBook.lineage(modal.lineage.lineage) ?? modal.lineage}
          runs={runs ?? []}
          onClose={() => setModal(null)}
        />
      )}
    </section>
  );
}

function LineageCard({
  lineage: l,
  runs,
  onMove,
  onRestore,
}: {
  lineage: LineageView;
  runs: RunState[];
  onMove: () => void;
  onRestore: () => void;
}) {
  const guide = lineageGuidance(l);
  const lastWriter = l.last_writer ? describeLostAttempt(l.last_writer, l, runs) : null;
  const nonIgnored = (l.checkpoint?.excluded ?? []).filter(isNonIgnoredExclusion);
  const canMove = l.state === "live" || l.state === "parked";
  const canRestore = l.state === "parked";

  return (
    <div className={`lineage-card lineage-state-${lineageTone(l.state)}`}>
      <div className="run-top">
        <span className="run-alias mono-s">{l.lineage}</span>
        <LineageChip state={l.state} />
        <span className="muted small">gen {l.generation}</span>
        <span className="spacer" />
        <span className="run-worker">{l.label ? `on ${l.label}` : l.state === "moving" ? "placing next run" : "no home"}</span>
      </div>

      {guide && (
        <div className={`callout effect-guidance effect-guidance-${guide.tone}`}>
          <strong>{guide.headline}</strong>
          <div>{guide.body}</div>
        </div>
      )}

      <dl className="run-facts">
        <dt>repo</dt>
        <dd>{l.repo}</dd>
        {lastWriter && (
          <>
            <dt>last writer</dt>
            <dd>{lastWriter.summary}</dd>
          </>
        )}
        {l.checkpoint && (
          <>
            <dt>checkpoint</dt>
            <dd>
              <span className="mono-s">{l.checkpoint.tip.slice(0, 7)}</span> ·{" "}
              <span className="mono-s" title={l.checkpoint.digest}>
                {l.checkpoint.digest.slice(0, 15)}…
              </span>{" "}
              · {since(l.checkpoint.at)}
              {l.checkpoint.excluded.length > 0 && (
                <span className="muted">
                  {" "}
                  · {l.checkpoint.excluded.length} excluded
                  {nonIgnored.length > 0 ? ` (${nonIgnored.length} non-ignored)` : ""}
                </span>
              )}
            </dd>
          </>
        )}
        {l.reason && (
          <>
            <dt>reason</dt>
            <dd>{l.reason.replace(/_/g, " ")}</dd>
          </>
        )}
      </dl>

      {(canMove || canRestore) && (
        <div className="run-actions">
          {canMove && (
            <button type="button" className="btn btn-small btn-primary" onClick={onMove}>
              Move lineage…
            </button>
          )}
          {canRestore && (
            <button type="button" className="btn btn-small" onClick={onRestore}>
              Restore from branch…
            </button>
          )}
        </div>
      )}
    </div>
  );
}

/**
 * Preview a lineage move (showing excluded files and any lost attempt + whose it was),
 * then commit the move with `expected_checkpoint` and explicit `accept_loss` when needed.
 */
export function LineageMoveModal({
  lineage,
  runs,
  onSwitchToRestore,
  onClose,
}: {
  lineage: LineageView;
  runs: RunState[];
  onSwitchToRestore: () => void;
  onClose: () => void;
}) {
  const toast = useToast();
  const hub = useHub();
  const [previewState, setPreviewState] = useState<
    { status: "loading" } | { status: "ready"; preview: PreviewMove } | { status: "error"; code: string; message: string }
  >({ status: "loading" });
  const [reason, setReason] = useState("");
  const [acceptedLoss, setAcceptedLoss] = useState(false);
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<LineageCommandSent | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const idRef = useRef<{ key: string; id: string } | null>(null);
  const lastRevRef = useRef<number | null>(null);

  const loadPreview = async (keepNotice = false) => {
    setPreviewState({ status: "loading" });
    setSaid(null);
    if (!keepNotice) setNotice(null);
    setAcceptedLoss(false);
    const res = await sendPreviewMove(fetchV1, lineage);
    if (res.ok) setPreviewState({ status: "ready", preview: res.preview });
    else setPreviewState({ status: "error", code: res.code, message: res.message });
  };

  useEffect(() => {
    const revChanged = lastRevRef.current !== null && lastRevRef.current !== lineage.revision;
    lastRevRef.current = lineage.revision;
    if (revChanged) setNotice("The lineage changed; the preview is refreshed.");
    void loadPreview(revChanged);
  }, [lineage.lineage, lineage.revision]);

  const preview = previewState.status === "ready" ? previewState.preview : null;
  const lostInfo = preview?.lost_attempt ? describeLostAttempt(preview.lost_attempt, lineage, runs) : null;
  const nonIgnored = (preview?.excluded ?? []).filter(isNonIgnoredExclusion);
  const ready = !!preview && !busy && reason.trim().length > 0 && (!lostInfo || acceptedLoss);

  const submit = async () => {
    if (!preview || !ready) return;
    const key = JSON.stringify([lineage.lineage, lineage.revision, preview.expected_checkpoint, preview.lost_attempt ?? null, reason.trim()]);
    if (idRef.current?.key !== key) idRef.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendMoveLineage(
      fetchV1,
      lineage,
      {
        expectedCheckpoint: preview.expected_checkpoint,
        acceptLoss: preview.lost_attempt
          ? { checkpoint: preview.checkpoint, lost_attempt: preview.lost_attempt }
          : undefined,
        reason,
      },
      idRef.current.id,
    );
    setBusy(false);
    if (out.kind === "done") {
      runBook.putLineage(out.lineage);
      hub.reload();
      toast(`Moving ${out.lineage.lineage} (gen ${out.lineage.generation})`);
      onClose();
      return;
    }
    if (out.kind === "stale") {
      setAcceptedLoss(false);
      setNotice("The lineage changed; the preview is refreshed.");
      if (out.lineage) {
        runBook.putLineage(out.lineage);
      } else {
        void loadPreview(true);
      }
      return;
    }
    setSaid(out);
  };

  return (
    <Modal onClose={onClose} className="ask-modal run-modal">
      <div className="nd-head run-head">
        <span className="run-alias">Move {lineage.lineage}</span>
        <LineageChip state={lineage.state} />
        <span className="spacer" />
        <button type="button" className="btn btn-small btn-ghost run-close" onClick={onClose}>
          Close
        </button>
      </div>
      <div className="ask-pad run-body">
        <p className="muted small">
          Preview runs first without writing anything. Moving releases generation {lineage.generation} on {lineage.label ?? "its old home"} and restores the checkpoint on the next eligible worker.
        </p>

        {notice && (
          <div className="callout callout-blocked run-said" role="status">
            {notice}
          </div>
        )}

        {previewState.status === "loading" && <p className="muted">Previewing move…</p>}

        {previewState.status === "error" && (
          <div className="set-err run-said" role="alert">
            <div>{previewState.message}</div>
            {lineage.state === "parked" && (
              <div className="lineage-err-actions">
                <button type="button" className="btn btn-small btn-primary" onClick={onSwitchToRestore}>
                  Restore from branch instead…
                </button>
              </div>
            )}
          </div>
        )}

        {preview && (
          <>
            <dl className="run-facts">
              <dt>restores tip</dt>
              <dd className="mono-s">{preview.tip.slice(0, 7)}</dd>
              <dt>checkpoint</dt>
              <dd className="mono-s" title={preview.checkpoint}>
                {preview.checkpoint.slice(0, 23)}…
              </dd>
            </dl>

            <div className="lineage-excluded">
              <div className="artifacts-head">
                <span className="artifacts-label">Not carried by restore</span>
                <span className="muted small">
                  {preview.excluded.length === 0 ? "none" : `${preview.excluded.length} path${preview.excluded.length === 1 ? "" : "s"}`}
                </span>
              </div>
              {preview.excluded.length === 0 ? (
                <p className="muted small">Every tracked and untracked file in this checkpoint will restore.</p>
              ) : (
                <ul className="lineage-excluded-list">
                  {preview.excluded.map((ex) => (
                    <li key={`${ex.path}:${ex.why}`} className={`lineage-excluded-row${isNonIgnoredExclusion(ex) ? " warn" : ""}`}>
                      <span className="mono-s">{ex.path}</span>
                      <span className={`run-chip run-${isNonIgnoredExclusion(ex) ? "warn" : "idle"}`}>{excludeWhyLabel(ex.why)}</span>
                    </li>
                  ))}
                </ul>
              )}
              {nonIgnored.length > 0 && (
                <p className="muted small">Non-ignored files above are excluded from the checkpoint and will not be present on the new worker.</p>
              )}
            </div>

            {lostInfo && (
              <div className="callout callout-blocked lineage-loss" role="alert">
                <strong>Uncheckpointed work will be lost</strong>
                <div>
                  Moving restores checkpoint <span className="mono-s">{preview.checkpoint.slice(0, 15)}…</span> and loses{" "}
                  <strong>{lostInfo.summary}</strong>.
                </div>
                <label className="run-check lineage-loss-check">
                  <input type="checkbox" checked={acceptedLoss} onChange={(e) => setAcceptedLoss(e.target.checked)} />
                  <span>Accept losing {lostInfo.summary}</span>
                </label>
              </div>
            )}

            {said?.kind === "stale" && (
              <div className="callout callout-blocked run-said" role="status">
                <div>{said.message}</div>
                <button type="button" className="btn btn-small" onClick={() => void loadPreview()}>
                  Refresh preview
                </button>
              </div>
            )}
            {(said?.kind === "refused" || said?.kind === "unknown") && (
              <div className="set-err run-said" role="alert">
                {said.message}
              </div>
            )}

            <label className="run-field">
              <span className="muted small">Reason (required, kept on the record)</span>
              <input
                className="set-input run-input"
                value={reason}
                onChange={(e) => setReason(e.target.value)}
                placeholder="Home worker is offline"
              />
            </label>

            <div className="run-form-foot">
              <button type="button" className="btn btn-small" disabled={busy} onClick={onClose}>
                Cancel
              </button>
              <button type="button" className="btn btn-small btn-primary" disabled={!ready} onClick={() => void submit()}>
                {busy ? "Moving…" : lostInfo ? "Move and accept loss" : "Move lineage"}
              </button>
            </div>
          </>
        )}
      </div>
    </Modal>
  );
}

/** Restore a parked lineage from a remote Git branch, naming the lost attempt and whose it was before confirming. */
export function LineageRestoreModal({
  lineage,
  runs,
  onClose,
}: {
  lineage: LineageView;
  runs: RunState[];
  onClose: () => void;
}) {
  const toast = useToast();
  const hub = useHub();
  const [branch, setBranch] = useState("");
  const [reason, setReason] = useState("");
  const [acceptedLoss, setAcceptedLoss] = useState(false);
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<LineageCommandSent | null>(null);
  const idRef = useRef<{ key: string; id: string } | null>(null);

  const lostAttempt = lineage.last_writer;
  const lostInfo = lostAttempt ? describeLostAttempt(lostAttempt, lineage, runs) : null;
  const defaultBranch = `wh/${lineage.docket}`;
  const ready = !!lostAttempt && acceptedLoss && reason.trim().length > 0 && !busy;

  useEffect(() => {
    setAcceptedLoss(false);
  }, [lineage.lineage, lineage.revision, lineage.last_writer?.run, lineage.last_writer?.n]);

  const submit = async () => {
    if (!lostAttempt || !ready) return;
    const key = JSON.stringify([lineage.lineage, lineage.revision, branch.trim(), lostAttempt, reason.trim()]);
    if (idRef.current?.key !== key) idRef.current = { key, id: newCommandId() };
    setBusy(true);
    const out = await sendRestoreFromBranch(
      fetchV1,
      lineage,
      { branch: branch.trim() || undefined, acceptLoss: { lost_attempt: lostAttempt }, reason },
      idRef.current.id,
    );
    setBusy(false);
    if (out.kind === "done") {
      runBook.putLineage(out.lineage);
      hub.reload();
      toast(`Restoring ${out.lineage.lineage} from ${branch.trim() || defaultBranch}`);
      onClose();
      return;
    }
    if (out.kind === "stale") {
      setAcceptedLoss(false);
      if (out.lineage) runBook.putLineage(out.lineage);
    }
    setSaid(out);
  };

  return (
    <Modal onClose={onClose} className="ask-modal run-modal">
      <div className="nd-head run-head">
        <span className="run-alias">Restore {lineage.lineage} from branch</span>
        <LineageChip state={lineage.state} />
        <span className="spacer" />
        <button type="button" className="btn btn-small btn-ghost run-close" onClick={onClose}>
          Close
        </button>
      </div>
      <div className="ask-pad run-body">
        <p className="muted small">
          Creates a clean generation from the remote branch tip on origin with no uncommitted local edits.
        </p>

        {lostInfo ? (
          <div className="callout callout-blocked lineage-loss" role="alert">
            <strong>Unpushed work will be lost</strong>
            <div>
              Restoring from <span className="mono-s">{branch.trim() || defaultBranch}</span> discards any unpushed changes from{" "}
              <strong>{lostInfo.summary}</strong>.
            </div>
            <label className="run-check lineage-loss-check">
              <input type="checkbox" checked={acceptedLoss} onChange={(e) => setAcceptedLoss(e.target.checked)} />
              <span>Accept losing unpushed work from {lostInfo.summary}</span>
            </label>
          </div>
        ) : (
          <div className="set-err run-said" role="alert">
            This lineage has no recorded last writer attempt to name in accept_loss.
          </div>
        )}

        {said && said.kind !== "done" && (
          <div className={said.kind === "stale" ? "callout callout-blocked run-said" : "set-err run-said"} role="alert">
            {said.message}
          </div>
        )}

        <label className="run-field">
          <span className="muted small">Branch (defaults to {defaultBranch})</span>
          <input
            className="set-input run-input mono-s"
            value={branch}
            onChange={(e) => setBranch(e.target.value)}
            placeholder={defaultBranch}
          />
        </label>

        <label className="run-field">
          <span className="muted small">Reason (required, kept on the record)</span>
          <input
            className="set-input run-input"
            value={reason}
            onChange={(e) => setReason(e.target.value)}
            placeholder="Old home lost without a verified checkpoint"
          />
        </label>

        <div className="run-form-foot">
          <button type="button" className="btn btn-small" disabled={busy} onClick={onClose}>
            Cancel
          </button>
          <button type="button" className="btn btn-small btn-primary" disabled={!ready} onClick={() => void submit()}>
            {busy ? "Restoring…" : "Restore from branch"}
          </button>
        </div>
      </div>
    </Modal>
  );
}
