import { useState } from "react";
import type { ApiError } from "../api";
import { useToast } from "../ui";
import { applyMigrate, previewMigrate, type MigratePreview, type MigrateResult } from "./api";

/**
 * One-time migration panel: moves pure data from `review.lua` into
 * `settings.json`, keeping Lua functions intact and backing up both files to
 * `.history/`. Always runs preview first so `settings_base` and `lua_base` are
 * pinned for compare-and-set on Apply.
 */
export function MigratePanel({ onMigrated, disabledReason }: { onMigrated: () => void; disabledReason?: string | null }) {
  const toast = useToast();
  const [preview, setPreview] = useState<MigratePreview | null>(null);
  const [result, setResult] = useState<MigrateResult | null>(null);
  const [busy, setBusy] = useState<"preview" | "apply" | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const runPreview = () => {
    setBusy("preview");
    setErr(null);
    setResult(null);
    previewMigrate().then(
      (p) => {
        setBusy(null);
        setPreview(p);
      },
      (e: ApiError) => {
        setBusy(null);
        setErr(e.message);
      },
    );
  };

  const runApply = () => {
    if (!preview) return;
    setBusy("apply");
    setErr(null);
    applyMigrate(preview.settings_base, preview.lua_base).then(
      (r) => {
        setBusy(null);
        setResult(r);
        setPreview(null);
        toast(r.applied ? `Moved ${r.keys.length} setting${r.keys.length === 1 ? "" : "s"} to settings.json` : "Nothing left to move");
        onMigrated();
      },
      (e: ApiError) => {
        setBusy(null);
        if (e.status === 409) {
          setErr("settings.json or review.lua changed since the preview. Run Preview again before applying.");
        } else {
          setErr(e.message);
        }
      },
    );
  };

  return (
    <div className="set-card set-migrate">
      <div className="set-card-head">
        <div>
          <div className="set-card-title">Move review.lua data to settings.json</div>
          <div className="set-sentence">
            Copies plain data from review.lua into settings.json without overwriting values already set there. Lua functions stay in review.lua, and both files are backed up to .history first.
          </div>
        </div>
        <button
          className="btn btn-small"
          disabled={!!busy || !!disabledReason}
          title={disabledReason ?? undefined}
          onClick={runPreview}
        >
          {busy === "preview" ? "Checking..." : preview ? "Refresh preview" : "Preview move"}
        </button>
      </div>

      {err && <div className="set-err">{err}</div>}

      {preview && (
        <div className="set-migrate-preview">
          {!preview.lua_exists ? (
            <div className="set-sentence">No review.lua file exists, so there is nothing to move.</div>
          ) : preview.nothing_to_move ? (
            <div className="set-sentence">
              Nothing left to move. All data from review.lua is already in settings.json.
              {preview.functions.length > 0 && ` ${preview.functions.length} Lua function${preview.functions.length === 1 ? "" : "s"} stay in review.lua.`}
            </div>
          ) : (
            <>
              <div className="set-migrate-group">
                <div className="set-migrate-label">
                  Settings moving to settings.json ({preview.keys.length})
                </div>
                <div className="set-migrate-keys">
                  {preview.keys.map((k) => (
                    <code key={k} className="set-code-chip">
                      {k}
                    </code>
                  ))}
                </div>
              </div>
              {preview.functions.length > 0 && (
                <div className="set-migrate-group">
                  <div className="set-migrate-label">
                    Lua functions kept in review.lua ({preview.functions.length})
                  </div>
                  <div className="set-migrate-keys">
                    {preview.functions.map((k) => (
                      <code key={k} className="set-code-chip muted">
                        {k}
                      </code>
                    ))}
                  </div>
                </div>
              )}
              {(preview.kept_in_lua?.length ?? 0) > 0 && (
                <div className="set-migrate-group">
                  <div className="set-migrate-label">
                    Outward settings kept in review.lua ({preview.kept_in_lua!.length})
                  </div>
                  <div className="set-migrate-keys">
                    {preview.kept_in_lua!.map((k) => (
                      <code key={k} className="set-code-chip muted">
                        {k}
                      </code>
                    ))}
                  </div>
                </div>
              )}
              <div className="set-actions">
                <span className="set-sentence">
                  Review pauses briefly during the write. Existing values in review.lua stay behind a header comment so rollback still works.
                </span>
                <span className="spacer" />
                <button className="btn btn-small btn-ghost" disabled={!!busy} onClick={() => setPreview(null)}>
                  Cancel
                </button>
                <button className="btn btn-small btn-primary" disabled={!!busy || !!disabledReason} title={disabledReason ?? undefined} onClick={runApply}>
                  {busy === "apply" ? "Moving..." : "Apply move"}
                </button>
              </div>
            </>
          )}
        </div>
      )}

      {result && result.applied && (
        <div className="set-note set-migrate-done">
          Moved {result.keys.length} setting{result.keys.length === 1 ? "" : "s"} into settings.json.
          {result.functions.length > 0 && ` Kept ${result.functions.length} Lua function${result.functions.length === 1 ? "" : "s"} in review.lua.`}
          {" "}Backups of both files are in .history/.
        </div>
      )}
    </div>
  );
}
