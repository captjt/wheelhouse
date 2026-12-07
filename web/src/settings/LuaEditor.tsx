import { IconCode, IconHistory } from "../icons";
import { useChanges, useData } from "../live";
import { Modal } from "../ui";
import { luaChangedInEvent, type LuaFileData, type LuaFileName } from "./api";

/**
 * Read-only viewer for `review.lua` and `build.lua`.
 * Lua files run outside the wall in the hub, so they are never written over
 * the HTTP API; edit them directly on disk and this viewer updates live.
 */
export function LuaEditor({
  file,
  onClose,
  onOpenHistory,
}: {
  file: LuaFileName;
  onClose: () => void;
  onSaved?: () => void;
  onOpenHistory: (file: string) => void;
}) {
  const { data, error, reload } = useData<LuaFileData>(`/api/settings/lua?file=${encodeURIComponent(file)}`, "none");

  useChanges((c) => {
    if (c.types.has("settings") && luaChangedInEvent(file, c.settingsChanged)) {
      reload();
    } else if (c.all) {
      reload();
    }
  });

  const reason = data?.readonly_reason || `Reaches outside the wall: edit ${file} yourself.`;

  return (
    <Modal onClose={onClose} className="doc-modal lua-modal">
      <div className="art-head doc-head">
        <span className="art-icon">
          <IconCode size={18} />
        </span>
        <div className="art-head-main">
          <div className="art-head-title">{file}</div>
          <div className="art-head-meta">
            Read-only Lua config{data ? (data.exists ? "" : " · not created yet") : ""}
            {data?.path && (
              <>
                {" "}
                · <span className="mono-s">{data.path}</span>
              </>
            )}
          </div>
        </div>
        <button className="btn btn-small btn-ghost" onClick={() => onOpenHistory(file)} title={`Inspect .history backups for ${file}`}>
          <IconHistory size={13} /> History
        </button>
      </div>
      <div className="doc-about">
        {reason} Edit <span className="mono-s">{data?.path ?? `~/.config/wheelhouse/${file}`}</span> directly in your editor on this Mac.
      </div>
      <div className="doc-body lua-body">
        {error && !data ? (
          <div className="art-error">{error}</div>
        ) : !data ? (
          <div className="art-loading muted">Loading...</div>
        ) : !data.exists ? (
          <div className="art-loading muted">{file} has not been created yet.</div>
        ) : (
          <textarea className="set-textarea lua-textarea" readOnly spellCheck={false} value={data.text} />
        )}
      </div>
      <div className="nd-foot doc-foot">
        <span className="muted small m-hide">Read-only view. Changes made on disk show up here automatically.</span>
        <span className="spacer" />
        <button className="btn btn-small" onClick={onClose}>
          Close
        </button>
      </div>
    </Modal>
  );
}
