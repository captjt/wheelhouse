import { useEffect, useRef, useState } from "react";
import type { ApiError } from "../api";
import { IconCode, IconHistory } from "../icons";
import { useChanges, useData } from "../live";
import { Kbd, Modal, useToast } from "../ui";
import {
  fetchLua,
  luaChangedInEvent,
  luaConflictFrom409,
  saveLua,
  type DocNotice,
  type LuaFileData,
  type LuaFileName,
} from "./api";

/**
 * In-app editor for `review.lua` and `build.lua`:
 * - Loads text + SHA-256 hash (`GET /api/settings/lua?file=...`)
 * - Saves with `base` compare-and-set (`POST /api/settings/lua`)
 * - Validated on the hub through LuaJIT and the config loader before writing
 * - Shows a 409 Reload / Keep mine notice and detects live `file:<name>` changes
 * - Includes a History button to inspect or restore `.history/` backups
 */
export function LuaEditor({
  file,
  onClose,
  onSaved,
  onOpenHistory,
}: {
  file: LuaFileName;
  onClose: () => void;
  onSaved: () => void;
  onOpenHistory: (file: string) => void;
}) {
  const toast = useToast();
  const { data, error, reload } = useData<LuaFileData>(`/api/settings/lua?file=${encodeURIComponent(file)}`, "none");
  const [text, setText] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [diskNotice, setDiskNotice] = useState<DocNotice | null>(null);
  const [leaving, setLeaving] = useState(false);
  const ownSave = useRef(false);
  const area = useRef<HTMLTextAreaElement>(null);

  const saved = data?.text ?? "";
  const loadedHash = data?.hash;
  const value = text !== null ? text : saved || (data && !data.exists ? "return {\n}\n" : "");
  const dirty = data ? (data.exists ? text !== null && text !== saved : value.trim().length > 0 && text !== null) : false;

  useEffect(() => {
    if (data && text === null) {
      window.setTimeout(() => area.current?.focus(), 0);
    }
  }, [!!data]);

  useChanges((c) => {
    if (ownSave.current) return;
    if (c.types.has("settings") && luaChangedInEvent(file, c.settingsChanged)) {
      if (!dirty) {
        reload();
        setDiskNotice(null);
      } else {
        setDiskNotice({ kind: "event" });
      }
      return;
    }
    if (c.all && loadedHash !== undefined) {
      fetchLua(file).then(
        (latest) => {
          if (latest.hash !== loadedHash) {
            if (dirty) setDiskNotice({ kind: "event" });
            else {
              reload();
              setDiskNotice(null);
            }
          }
        },
        () => {},
      );
    }
  });

  const save = (overrideBase?: string) => {
    if (busy || !data) return;
    setBusy(true);
    ownSave.current = true;
    const base = overrideBase !== undefined ? overrideBase : loadedHash;
    saveLua(file, value, base).then(
      () => {
        setBusy(false);
        setDiskNotice(null);
        setErr(null);
        toast(`Saved ${file}`);
        onSaved();
        onClose();
        window.setTimeout(() => {
          ownSave.current = false;
        }, 400);
      },
      (e: ApiError) => {
        setBusy(false);
        ownSave.current = false;
        const c = luaConflictFrom409(e);
        if (c) {
          setErr(null);
          setDiskNotice(c);
        } else {
          setErr(e.message);
        }
      },
    );
  };

  const reloadFromDisk = () => {
    if (diskNotice?.kind === "conflict" && diskNotice.text !== undefined) {
      setText(null);
      setDiskNotice(null);
      setErr(null);
      reload();
      return;
    }
    setText(null);
    setDiskNotice(null);
    setErr(null);
    reload();
  };

  const tryClose = () => (dirty ? setLeaving(true) : onClose());

  return (
    <Modal onClose={tryClose} className="doc-modal lua-modal">
      <div className="art-head doc-head">
        <span className="art-icon">
          <IconCode size={18} />
        </span>
        <div className="art-head-main">
          <div className="art-head-title">{file}</div>
          <div className="art-head-meta">
            Lua config{data ? (data.exists ? "" : " · not created yet") : ""}
            {data?.path && (
              <>
                {" "}
                · <span className="mono-s">{data.path}</span>
              </>
            )}
          </div>
        </div>
        <button className="btn btn-small btn-ghost" onClick={() => onOpenHistory(file)} title={`Open .history backups for ${file}`}>
          <IconHistory size={13} /> History
        </button>
      </div>
      {diskNotice && (
        <div className="doc-changed" role="status">
          <span className="doc-changed-body">
            <span className="doc-changed-text">{file} changed on disk.</span>
          </span>
          <span className="doc-changed-acts">
            <button className="btn btn-small" disabled={busy} onClick={reloadFromDisk}>
              Reload
            </button>
            {diskNotice.kind === "conflict" && diskNotice.hash !== undefined ? (
              <button className="btn btn-small" disabled={busy} onClick={() => save(diskNotice.hash)}>
                Keep mine
              </button>
            ) : (
              <button className="btn btn-small" disabled={busy} onClick={() => setDiskNotice(null)}>
                Keep editing
              </button>
            )}
          </span>
        </div>
      )}
      <div className="doc-about">
        Checked through LuaJIT and the config loader before writing. The previous copy is kept in <span className="mono-s">.history/</span>.
      </div>
      <div className="doc-body lua-body">
        {error && !data ? (
          <div className="art-error">{error}</div>
        ) : !data ? (
          <div className="art-loading muted">Loading...</div>
        ) : (
          <textarea
            ref={area}
            className="set-textarea lua-textarea"
            spellCheck={false}
            value={value}
            onChange={(e) => {
              setText(e.target.value);
              setErr(null);
              setLeaving(false);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                if (dirty) save();
              } else if (e.key === "Escape") {
                e.preventDefault();
                tryClose();
              } else if (e.key === "Tab") {
                e.preventDefault();
                const el = e.currentTarget;
                const start = el.selectionStart;
                const end = el.selectionEnd;
                const next = value.slice(0, start) + "  " + value.slice(end);
                setText(next);
                window.requestAnimationFrame(() => {
                  el.selectionStart = el.selectionEnd = start + 2;
                });
              }
            }}
          />
        )}
      </div>
      {err && <div className="set-err doc-err">{err}</div>}
      <div className="nd-foot doc-foot">
        {leaving ? (
          <>
            <span className="small">You have changes that aren't saved.</span>
            <span className="spacer" />
            <button className="btn btn-small" onClick={() => setLeaving(false)}>
              Keep editing
            </button>
            <button className="btn btn-small" onClick={onClose}>
              Discard them
            </button>
          </>
        ) : (
          <>
            <span className="muted small m-hide">Pure data can live in settings.json; keep Lua for custom functions.</span>
            <span className="spacer" />
            <button className="btn btn-small" onClick={tryClose}>
              {dirty ? "Cancel" : "Close"}
            </button>
            <button className="btn btn-small btn-primary" disabled={!dirty || busy || !data} onClick={() => save()}>
              {busy ? "Saving..." : "Save"} <Kbd>⌘↩</Kbd>
            </button>
          </>
        )}
      </div>
    </Modal>
  );
}
