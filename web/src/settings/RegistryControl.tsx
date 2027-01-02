import { useEffect, useRef, useState, type ReactNode } from "react";
import type { ApiError } from "../api";
import {
  AGENTS,
  CHECK_TIMEOUT,
  EFFORT_LEVELS,
  PRICE_FIELD_LABELS,
  PRICE_FIELDS,
  agentLabel,
  checkProblem,
  checkValue,
  effortDraft,
  effortSummary,
  effortValue,
  isLuaFn,
  patchAt,
  pathFromKey,
  priceDraftValidate,
  timeoutWord,
  whenDraft,
  whenValue,
  type AutoWhen,
  type EffortDraft,
  type EffortLevel,
  type PriceField,
  type PricesMap,
  type Settings,
  type WhenDraft,
} from "../config";
import { IconCode, IconFile, IconHistory, IconPlus, IconX } from "../icons";
import {
  isValidAutoPool,
  placementSettingOptions,
  providerPoolOptions,
  SUGGESTED_REQUIRES,
  type PlacementSettingGroup,
  type PlacementTarget,
} from "../placement";
import type { WorkerView } from "../runs";
import { useToast } from "../ui";
import {
  ADMISSION_FIELDS,
  EXEC_AGENT_APPS,
  accountDraftFrom,
  admissionDraftFrom,
  agingDraftFrom,
  canSaveDraft,
  captureExpect,
  clearSecret,
  fieldConflictOnLiveUpdate,
  parseAccountRows,
  saveSecret,
  schemaValue,
  secretLockReason,
  validateAccountDraft,
  validateAdmissionDraft,
  validateAgingDraft,
  type AccountDraft,
  type AccountRow,
  type AdmissionDraft,
  type AdmissionKey,
  type AgingDraft,
  type FieldConflict,
  type LuaFileName,
  type SchemaEntry,
  type SettingsSchema,
  type SetupInfo,
} from "./api";

/** Shared context passed from SettingsView into registry-driven controls and sections. */
export type RegistryCtx = {
  s: Settings;
  schema: SettingsSchema | null;
  setup: SetupInfo | null;
  /** Optional placement targets (`GET /api/v1/placement/targets`) for structured placement/pool pickers. */
  targets?: PlacementTarget[];
  /** Optional enrolled workers for resolving embedded worker pin labels. */
  workers?: WorkerView[];
  change: (
    where: string,
    patch: Record<string, unknown>,
    done?: string | ((s: Settings) => string),
    expectOverride?: Record<string, unknown>,
  ) => Promise<Settings | null>;
  act: (where: string, url: string, body: unknown, done: string) => Promise<boolean>;
  errs: Record<string, string>;
  conflicts: Record<string, FieldConflict>;
  clearConflict: (where: string) => void;
  keepMine: (where: string) => void;
  busy: string | null;
  lockFor: (key: string) => string | null;
  openDoc: (id: string, fresh?: string) => void;
  openLua: (file: LuaFileName) => void;
  openHistory: (file?: string) => void;
  reloadAll: () => void;
};

function labelForOption(opt: string): string {
  const known: Record<string, string> = {
    rex: "Rex",
    merge: "Merge",
    rebase: "Rebase",
    full: "Full",
    summary: "Summary",
    off: "Off",
    config: "Config",
    ask: "Ask",
    auto: "Auto",
    by_size: "By size",
    checker: "Checker",
    reviewers: "Reviewers",
    recall: "Recall",
    index: "Index",
    digest: "Digest",
    api: "API",
    claude: "Claude",
    compact: "Compact",
    default: "Default",
    comfortable: "Comfortable",
    small: "Small",
    large: "Large",
    inbox: "Inbox",
    active: "Active",
    reviews: "Reviews",
    builds: "Builds",
    agents: "Agents",
    list: "List",
    board: "Board",
    attention: "Attention",
    status: "Status",
    session: "Session",
    repo: "Repo",
    none: "None",
    updated: "Updated",
    created: "Created",
    priority: "Priority",
    title: "Title",
  };
  return known[opt] ?? opt;
}

function formatReadOnlyValue(v: unknown): { text: string; empty: boolean; mono: boolean } {
  if (v === null || v === undefined || v === "") return { text: "None", empty: true, mono: false };
  if (typeof v === "boolean") return { text: v ? "On" : "Off", empty: false, mono: false };
  if (typeof v === "number") return { text: String(v), empty: false, mono: true };
  if (typeof v === "string") return { text: v, empty: false, mono: true };
  if (Array.isArray(v)) {
    if (v.length === 0) return { text: "None", empty: true, mono: false };
    return { text: v.map((x) => (typeof x === "string" ? x : JSON.stringify(x))).join(", "), empty: false, mono: true };
  }
  if (typeof v === "object") {
    const obj = v as Record<string, unknown>;
    const keys = Object.keys(obj).filter((k) => obj[k] !== null && obj[k] !== undefined);
    if (keys.length === 0) return { text: "None", empty: true, mono: false };
    const parts: string[] = [];
    if (typeof obj.program === "string" && obj.program) parts.push(obj.program);
    if (Array.isArray(obj.args) && obj.args.length) parts.push(`args: ${obj.args.join(" ")}`);
    if (Array.isArray(obj.extra_args) && obj.extra_args.length) parts.push(`extra: ${obj.extra_args.join(" ")}`);
    if (parts.length > 0) return { text: parts.join(" · "), empty: false, mono: true };
    return { text: JSON.stringify(v), empty: false, mono: true };
  }
  return { text: String(v), empty: false, mono: false };
}

/** Accessible toggle switch for `bool` settings. */
export function ToggleSwitch({
  checked,
  onChange,
  disabled,
  lockReason,
  label,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  lockReason?: string | null;
  label: string;
}) {
  const locked = !!lockReason;
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      className={`set-switch${checked ? " on" : ""}${locked ? " is-disabled" : ""}`}
      disabled={disabled || locked}
      title={lockReason ?? undefined}
      onClick={() => !(disabled || locked) && onChange(!checked)}
    >
      <span className="set-switch-thumb" />
    </button>
  );
}

function MetaBadges({ entry }: { entry: SchemaEntry }) {
  return (
    <>
      {entry.locked_by && (
        <span className="set-meta-badge env" title={`Overridden by environment variable ${entry.locked_by}`}>
          Set by <code>{entry.locked_by}</code>
        </span>
      )}
      {entry.restart && <span className="set-meta-badge restart">Takes effect on restart</span>}
    </>
  );
}

function ResetLink({
  c,
  entry,
  where,
}: {
  c: RegistryCtx;
  entry: SchemaEntry;
  where: string;
}) {
  if (entry.access !== "edit" || entry.source !== "settings") return null;
  if (["doc", "secret", "lua_file", "gates", "checks"].includes(entry.type.kind)) return null;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const part = entry.key.startsWith("build.") ? "build" : entry.key.startsWith("review.") ? "review" : null;
  const fallbackName = part && c.s[part].lua_exists ? `${part}.lua's` : "the default";
  return (
    <span className="set-here">
      Set here
      <span className="act-dot">·</span>
      <button
        type="button"
        className="set-link"
        disabled={c.busy === where || !!lock}
        title={lock ?? `Remove ${entry.key} from settings.json`}
        onClick={() => c.change(where, patchAt(path, null), `${entry.label}: back to ${fallbackName}`)}
      >
        Use {fallbackName}
      </button>
    </span>
  );
}

function InlineConflict({
  conflict,
  busy,
  onKeep,
  onUse,
}: {
  conflict: FieldConflict;
  busy?: boolean;
  onKeep: () => void;
  onUse: () => void;
}) {
  const [expanded, setExpanded] = useState(false);
  return (
    <div className="set-conflict" role="status">
      <span className="set-conflict-body" title={conflict.fullValue} onClick={() => setExpanded((v) => !v)}>
        <span className={`set-conflict-text${expanded ? " expanded" : ""}`}>{conflict.label}</span>
      </span>
      <span className="set-conflict-acts">
        <button type="button" className="btn btn-small" disabled={busy} onClick={onKeep}>
          Keep mine
        </button>
        <button type="button" className="btn btn-small" disabled={busy} onClick={onUse}>
          Use theirs
        </button>
      </span>
    </div>
  );
}

function InlineErr({ c, where }: { c: RegistryCtx; where: string }) {
  const conflict = c.conflicts[where];
  const e = c.errs[where];
  return (
    <>
      {conflict && <InlineConflict conflict={conflict} busy={c.busy === where} onKeep={() => c.keepMine(where)} onUse={() => c.clearConflict(where)} />}
      {e && <div className="set-err">{e}</div>}
    </>
  );
}

// ---- EffortRule editor (also reusable in Repos / Agents) ----

export function EffortRuleControl({
  c,
  entryKey,
  label,
  value,
  luaFn,
  fnNote,
  help,
  source,
  showReset = true,
}: {
  c: RegistryCtx;
  entryKey: string;
  label: string;
  value: unknown;
  luaFn?: boolean;
  fnNote?: string;
  help?: string;
  source?: string;
  showReset?: boolean;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState<EffortDraft>(() => effortDraft(value));
  const [base, setBase] = useState<Record<string, unknown> | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const where = `reg.${entryKey}`;
  const lock = c.lockFor(entryKey);
  const path = pathFromKey(entryKey);
  const isFn = Boolean(luaFn || isLuaFn(value));
  const curMode: "default" | "fixed" | "by_size" | "fn" = isFn
    ? "fn"
    : value && typeof value === "object" && !Array.isArray(value) && "by_size" in (value as Record<string, unknown>)
      ? "by_size"
      : typeof value === "string"
        ? "fixed"
        : "default";

  const startEdit = (mode: "fixed" | "by_size") => {
    const next = effortDraft(value);
    next.mode = mode;
    setBase(captureExpect(c.schema, [entryKey], value ?? null));
    setDraft(next);
    setEditing(true);
    setProblem(null);
  };

  const pickMode = (mode: "default" | "fixed" | "by_size") => {
    setProblem(null);
    if (mode === "default") {
      setEditing(false);
      setBase(null);
      c.change(where, patchAt(path, null), `${label}: agent default`);
      return;
    }
    startEdit(mode);
  };

  const saveDraft = () => {
    if (!canSaveDraft(c.conflicts[where])) return;
    const res = effortValue(draft);
    if ("error" in res) return setProblem(res.error);
    c.change(
      where,
      patchAt(path, res.value),
      res.value === null ? `${label}: agent default` : `${label}: ${effortSummary(res.value)}`,
      base ?? undefined,
    ).then((s) => {
      if (s) {
        setEditing(false);
        setBase(null);
        setProblem(null);
      }
    });
  };

  const shownMode = editing ? draft.mode : curMode === "fn" ? "" : curMode;

  return (
    <div className="set-effort-wrap">
      <div className="set-inline-wrap">
        <span className={`seg seg-text set-seg${lock ? " is-disabled" : ""}`} role="radiogroup" aria-label={label} title={lock ?? undefined}>
          {(
            [
              ["default", "Default"],
              ["fixed", "Fixed"],
              ["by_size", "By PR size"],
            ] as const
          ).map(([k, lbl]) => (
            <button
              type="button"
              key={k}
              role="radio"
              aria-checked={shownMode === k}
              className={shownMode === k ? "on" : ""}
              disabled={c.busy === where || !!lock}
              title={lock ?? undefined}
              onClick={() => pickMode(k)}
            >
              {lbl}
            </button>
          ))}
        </span>
        {!editing && (
          <span className="set-sentence">
            {isFn ? `${fnNote || "Set by a function in review.lua"}. Pick Fixed or By PR size to override it here.` : effortSummary(value, fnNote)}
          </span>
        )}
        {!editing && (curMode === "fixed" || curMode === "by_size") && (
          <button type="button" className="set-link" disabled={!!lock} title={lock ?? undefined} onClick={() => startEdit(curMode)}>
            Edit
          </button>
        )}
      </div>

      {editing && (
        <div className="set-check-edit">
          {draft.mode === "fixed" ? (
            <div className="set-check-fields">
              <div className="set-field">
                <span>Effort level</span>
                <span className="seg seg-text set-seg" role="radiogroup" aria-label={`${label} level`}>
                  {EFFORT_LEVELS.map((lvl) => (
                    <button
                      type="button"
                      key={lvl}
                      role="radio"
                      aria-checked={draft.fixed === lvl}
                      className={draft.fixed === lvl ? "on" : ""}
                      onClick={() => {
                        setDraft({ ...draft, fixed: lvl });
                        setProblem(null);
                      }}
                    >
                      {lvl}
                    </button>
                  ))}
                </span>
              </div>
            </div>
          ) : (
            <>
              <div className="set-tiers">
                {draft.tiers.map((tier, idx) => (
                  <div key={idx} className="set-tier-row">
                    <span className="muted small">Up to</span>
                    <input
                      className="set-input set-num"
                      inputMode="numeric"
                      aria-label={`Tier ${idx + 1} max lines`}
                      value={tier.maxLines}
                      placeholder="200"
                      onChange={(e) => {
                        const tiers = draft.tiers.map((t, i) => (i === idx ? { ...t, maxLines: e.target.value.replace(/[^0-9]/g, "") } : t));
                        setDraft({ ...draft, tiers });
                        setProblem(null);
                      }}
                    />
                    <span className="muted small">lines:</span>
                    <select
                      className="set-select"
                      aria-label={`Tier ${idx + 1} level`}
                      value={tier.level}
                      onChange={(e) => {
                        const tiers = draft.tiers.map((t, i) => (i === idx ? { ...t, level: e.target.value as EffortLevel } : t));
                        setDraft({ ...draft, tiers });
                        setProblem(null);
                      }}
                    >
                      {EFFORT_LEVELS.map((lvl) => (
                        <option key={lvl} value={lvl}>
                          {lvl}
                        </option>
                      ))}
                    </select>
                    <button
                      type="button"
                      className="btn btn-small btn-ghost"
                      disabled={draft.tiers.length <= 1}
                      aria-label={`Remove tier ${idx + 1}`}
                      onClick={() => {
                        setDraft({ ...draft, tiers: draft.tiers.filter((_, i) => i !== idx) });
                        setProblem(null);
                      }}
                    >
                      <IconX size={12} />
                    </button>
                  </div>
                ))}
                <button
                  type="button"
                  className="btn btn-small btn-ghost set-add"
                  onClick={() => {
                    const last = Number(draft.tiers[draft.tiers.length - 1]?.maxLines || 200);
                    setDraft({ ...draft, tiers: [...draft.tiers, { maxLines: String(last * 2), level: "high" }] });
                    setProblem(null);
                  }}
                >
                  <IconPlus size={12} /> Add tier
                </button>
              </div>
              <div className="set-tier-default">
                <span className="muted small">Larger PRs use:</span>
                <select
                  className="set-select"
                  aria-label="Default effort level for larger PRs"
                  value={draft.fallback}
                  onChange={(e) => {
                    setDraft({ ...draft, fallback: e.target.value as EffortLevel });
                    setProblem(null);
                  }}
                >
                  {EFFORT_LEVELS.map((lvl) => (
                    <option key={lvl} value={lvl}>
                      {lvl}
                    </option>
                  ))}
                </select>
              </div>
            </>
          )}
          <div className="set-actions">
            <span className="set-sentence">Tiers are matched from smallest line count upward.</span>
            <span className="spacer" />
            <button
              type="button"
              className="btn btn-small btn-ghost"
              onClick={() => {
                setEditing(false);
                setBase(null);
                setProblem(null);
              }}
            >
              Cancel
            </button>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock || !!c.conflicts[where]} onClick={saveDraft}>
              Save
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      )}

      {help && !editing && <span className="set-sentence set-help-line">{help}</span>}
      {showReset && source === "settings" && (
        <span className="set-here">
          Set here
          <span className="act-dot">·</span>
          <button type="button" className="set-link" disabled={c.busy === where || !!lock} onClick={() => c.change(where, patchAt(path, null), `${label}: back to default`)}>
            Reset
          </button>
        </span>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

// ---- Write-only Secret control ----

export function SecretControl({
  c,
  entry,
  secretName,
}: {
  c: RegistryCtx;
  entry: SchemaEntry;
  secretName?: "linear" | "anthropic";
}) {
  const toast = useToast();
  const [input, setInput] = useState("");
  const [busy, setBusy] = useState<"save" | "clear" | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const name: "linear" | "anthropic" =
    secretName ?? (entry.key.startsWith("linear.") ? "linear" : "anthropic");
  const setupSec = c.setup?.secrets?.[name];
  const valObj = (entry.value && typeof entry.value === "object" ? entry.value : {}) as {
    configured?: boolean;
    source?: string;
  };
  const configured = setupSec?.configured ?? Boolean(valObj.configured);
  const source = setupSec?.source ?? valObj.source ?? entry.source ?? "none";
  const viaTailnet = Boolean(c.setup?.via_tailnet);
  const disabledReason = setupSec?.disabled_reason ?? null;
  const lock = secretLockReason({ locked_by: setupSec?.locked_by ?? entry.locked_by }, viaTailnet, disabledReason);

  const envName = setupSec?.locked_by ?? entry.locked_by ?? entry.env ?? "env";
  const statusText =
    source === "env"
      ? `Set by ${envName}`
      : source === "keychain" || configured
        ? "Saved in Keychain"
        : "Not set";
  const noteText =
    source === "env"
      ? "Takes precedence over the Keychain."
      : "Kept in your login Keychain; never shown again.";
  const inputBlocked = Boolean(disabledReason || viaTailnet);

  const onSave = () => {
    const trimmed = input.trim();
    if (!trimmed || busy || lock) return;
    setBusy("save");
    setErr(null);
    saveSecret(name, trimmed).then(
      () => {
        setBusy(null);
        setInput("");
        toast(`Saved ${entry.label} in Keychain`);
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr(e.message);
      },
    );
  };

  const onClear = () => {
    if (busy || lock) return;
    setBusy("clear");
    setErr(null);
    clearSecret(name).then(
      () => {
        setBusy(null);
        setInput("");
        toast(`Cleared ${entry.label} from Keychain`);
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr(e.message);
      },
    );
  };

  return (
    <div className="set-secret">
      <div className="set-secret-top">
        {source === "env" ? (
          <span className="set-meta-badge env">
            Set by <code>{envName}</code>
          </span>
        ) : (
          <span className={`set-status-pill ${configured ? "ok" : "off"}`}>{statusText}</span>
        )}
        <span className="set-sentence">{noteText}</span>
      </div>
      {inputBlocked ? (
        <div className="set-disabled-reason">{lock}</div>
      ) : (
        <div className="set-inline-wrap">
          <input
            type="password"
            autoComplete="off"
            className="set-input mono-s set-secret-input"
            value={input}
            disabled={!!lock || !!busy}
            title={lock ?? undefined}
            placeholder={configured ? "Enter new key to replace" : "Paste API key"}
            onChange={(e) => {
              setInput(e.target.value);
              setErr(null);
            }}
            onKeyDown={(e) => e.key === "Enter" && onSave()}
          />
          <button type="button" className="btn btn-small btn-primary" disabled={!!lock || !!busy || !input.trim()} title={lock ?? undefined} onClick={onSave}>
            {busy === "save" ? "Saving..." : "Save"}
          </button>
          {source === "keychain" && (
            <button type="button" className="btn btn-small btn-ghost" disabled={!!lock || !!busy} title={lock ?? undefined} onClick={onClear}>
              {busy === "clear" ? "Clearing..." : "Clear"}
            </button>
          )}
        </div>
      )}
      {!inputBlocked && lock && <div className="set-disabled-reason">{lock}</div>}
      {err && <div className="set-err">{err}</div>}
    </div>
  );
}

// ---- Prices editor ----

export function PricesEditor({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const prices: PricesMap =
    entry.value && typeof entry.value === "object" && !Array.isArray(entry.value) ? (entry.value as PricesMap) : {};
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const [editing, setEditing] = useState<{
    provider: string;
    model: string;
    fields: Record<PriceField, string>;
    isEdit?: boolean;
  } | null>(null);
  const [problem, setProblem] = useState<string | null>(null);

  const rows: { provider: string; model: string; fields: Partial<Record<PriceField, number>> }[] = [];
  for (const [provider, models] of Object.entries(prices).sort(([a], [b]) => a.localeCompare(b))) {
    if (!models || typeof models !== "object") continue;
    for (const [model, fields] of Object.entries(models).sort(([a], [b]) => a.localeCompare(b))) {
      if (!fields || typeof fields !== "object") continue;
      rows.push({ provider, model, fields });
    }
  }

  const emptyFields = (): Record<PriceField, string> => ({
    input: "",
    cache_read: "",
    cache_write: "",
    output: "",
    cache_write_1h: "",
  });

  const openEdit = (provider: string, model: string, fields: Partial<Record<PriceField, number>>) => {
    const f = emptyFields();
    for (const k of PRICE_FIELDS) {
      if (typeof fields[k] === "number") f[k] = String(fields[k]);
    }
    setEditing({ provider, model, fields: f, isEdit: true });
    setProblem(null);
  };

  const savePrice = () => {
    if (!editing) return;
    const res = priceDraftValidate(editing.provider, editing.model, editing.fields);
    if ("error" in res) return setProblem(res.error);
    c.change(where, { prices: { [res.provider]: { [res.model]: res.value } } }, `Saved price for ${res.provider}/${res.model}`).then((s) => {
      if (s) {
        setEditing(null);
        setProblem(null);
      }
    });
  };

  const removePrice = (provider: string, model: string) => {
    c.change(where, { prices: { [provider]: { [model]: null } } }, `Removed custom price for ${provider}/${model}`);
  };

  return (
    <div className="set-prices">
      {rows.length === 0 && !editing && (
        <div className="set-empty-line">No overrides yet. Built-in provider prices are used.</div>
      )}
      {rows.length > 0 && (
        <div className="set-price-list">
          {rows.map((r) => (
            <div key={`${r.provider}/${r.model}`} className="set-price-row">
              <span className="set-price-name mono-s">
                {r.provider} / {r.model}
              </span>
              <span className="set-price-vals mono-s muted">
                {PRICE_FIELDS.filter((f) => typeof r.fields[f] === "number")
                  .map((f) => `${PRICE_FIELD_LABELS[f].toLowerCase()} $${r.fields[f]}`)
                  .join(" · ")}
              </span>
              <span className="set-check-acts">
                <button type="button" className="set-link" disabled={!!lock} onClick={() => openEdit(r.provider, r.model, r.fields)}>
                  Edit
                </button>
                <button type="button" className="set-link" disabled={c.busy === where || !!lock} onClick={() => removePrice(r.provider, r.model)}>
                  Remove
                </button>
              </span>
            </div>
          ))}
        </div>
      )}

      {editing ? (
        <div className="set-check-edit">
          <div className="set-check-fields">
            <label className="set-field">
              <span>Provider</span>
              <input
                className="set-input mono-s"
                value={editing.provider}
                disabled={editing.isEdit}
                placeholder="anthropic"
                onChange={(e) => {
                  setEditing({ ...editing, provider: e.target.value });
                  setProblem(null);
                }}
              />
            </label>
            <label className="set-field set-field-grow">
              <span>Model</span>
              <input
                className="set-input mono-s"
                value={editing.model}
                disabled={editing.isEdit}
                placeholder="Opus 5.5"
                onChange={(e) => {
                  setEditing({ ...editing, model: e.target.value });
                  setProblem(null);
                }}
              />
            </label>
          </div>
          <div className="set-price-grid">
            {PRICE_FIELDS.map((f) => (
              <label key={f} className="set-field">
                <span>{PRICE_FIELD_LABELS[f]} ($/MTok)</span>
                <input
                  className="set-input set-num"
                  inputMode="decimal"
                  value={editing.fields[f]}
                  placeholder="0.00"
                  onChange={(e) => {
                    setEditing({ ...editing, fields: { ...editing.fields, [f]: e.target.value } });
                    setProblem(null);
                  }}
                  onKeyDown={(e) => e.key === "Enter" && savePrice()}
                />
              </label>
            ))}
          </div>
          <div className="set-actions">
            <span className="set-sentence">Dollars per million tokens. Unlisted models need input, cache read, cache write, and output.</span>
            <span className="spacer" />
            <button type="button" className="btn btn-small btn-ghost" onClick={() => (setEditing(null), setProblem(null))}>
              Cancel
            </button>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={savePrice}>
              Save price
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      ) : (
        <button
          type="button"
          className="btn btn-small btn-ghost set-add"
          disabled={!!lock}
          title={lock ?? undefined}
          onClick={() => {
            setEditing({ provider: "anthropic", model: "", fields: emptyFields() });
            setProblem(null);
          }}
        >
          <IconPlus size={12} /> Add price override
        </button>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

// ---- Generic PostRule control (for registry-rendered post_rule) ----

function GenericPostRule({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const [draft, setDraft] = useState<WhenDraft | null>(null);
  const [base, setBase] = useState<Record<string, unknown> | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const v = entry.value;
  const isFn = Boolean(entry.lua_fn || isLuaFn(v));
  const curAuto: AutoWhen | null =
    v && typeof v === "object" && !Array.isArray(v) && "auto" in (v as Record<string, unknown>)
      ? ((v as { auto?: AutoWhen }).auto ?? null)
      : null;
  const mode: "ask" | "auto" | "rule" | "" = draft
    ? "rule"
    : isFn
      ? ""
      : v === "auto"
        ? "auto"
        : curAuto
          ? "rule"
          : "ask";

  const pick = (k: "ask" | "auto" | "rule") => {
    setProblem(null);
    if (k === "rule") {
      setBase(captureExpect(c.schema, [entry.key], v ?? null));
      setDraft(whenDraft(curAuto));
      return;
    }
    setDraft(null);
    setBase(null);
    c.change(where, patchAt(path, k), `${entry.label}: ${k}`);
  };

  const saveRule = () => {
    if (!draft || !canSaveDraft(c.conflicts[where])) return;
    const res = whenValue(draft);
    if ("error" in res) return setProblem(res.error);
    c.change(where, patchAt(path, res.value), `${entry.label}: rule saved`, base ?? undefined).then((s) => {
      if (s) {
        setDraft(null);
        setBase(null);
        setProblem(null);
      }
    });
  };

  return (
    <div className="set-effort-wrap">
      <div className="set-inline-wrap">
        <span className={`seg seg-text set-seg${lock ? " is-disabled" : ""}`} role="radiogroup" aria-label={entry.label} title={lock ?? undefined}>
          {(
            [
              ["ask", "Ask"],
              ["auto", "Auto"],
              ["rule", "When..."],
            ] as const
          ).map(([k, lbl]) => (
            <button type="button" key={k} role="radio" aria-checked={mode === k} className={mode === k ? "on" : ""} disabled={c.busy === where || !!lock} onClick={() => pick(k)}>
              {lbl}
            </button>
          ))}
        </span>
        {isFn && !draft && (
          <span className="set-sentence">{entry.fn_note || "Set by a function in review.lua"}. Pick Ask, Auto, or When... to set it here instead.</span>
        )}
        {!draft && curAuto && (
          <button type="button" className="set-link" disabled={!!lock} onClick={() => pick("rule")}>
            Edit rule
          </button>
        )}
      </div>
      {draft && (
        <div className="set-check-edit">
          <div className="set-check-fields">
            <label className="set-field">
              <span>Verdict</span>
              <select className="set-select" value={draft.approve ? "approve" : "any"} onChange={(e) => setDraft({ ...draft, approve: e.target.value === "approve" })}>
                <option value="approve">Approves</option>
                <option value="any">Any</option>
              </select>
            </label>
            <label className="set-field">
              <span>Merge risk</span>
              <select className="set-select" value={draft.risk || "any"} onChange={(e) => setDraft({ ...draft, risk: e.target.value === "any" ? "" : (e.target.value as "low" | "medium") })}>
                <option value="low">Low</option>
                <option value="medium">Medium or lower</option>
                <option value="any">Any</option>
              </select>
            </label>
            <label className="set-field">
              <span>At most, lines</span>
              <input className="set-input set-num" inputMode="numeric" value={draft.maxLines} placeholder="any" onChange={(e) => setDraft({ ...draft, maxLines: e.target.value.replace(/[^0-9]/g, "") })} />
            </label>
          </div>
          <div className="set-check-fields">
            <label className="set-field set-field-grow">
              <span>Authors</span>
              <input className="set-input" value={draft.authors} placeholder="anyone" onChange={(e) => setDraft({ ...draft, authors: e.target.value })} />
            </label>
            <label className="set-field set-field-grow">
              <span>Labels</span>
              <input className="set-input" value={draft.labels} placeholder="any labels" onChange={(e) => setDraft({ ...draft, labels: e.target.value })} />
            </label>
            <label className="set-field set-field-grow">
              <span>Not touching</span>
              <input className="set-input mono-s" value={draft.notTouching} placeholder="db/migrations/" onChange={(e) => setDraft({ ...draft, notTouching: e.target.value })} />
            </label>
          </div>
          <div className="set-actions">
            <span className="spacer" />
            <button type="button" className="btn btn-small btn-ghost" onClick={() => (setDraft(null), setBase(null), setProblem(null))}>
              Cancel
            </button>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={saveRule}>
              Save
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

// ---- Generic Text / Path / Number / List / Agent / AgentCfg / Gates / Checks controls ----

function TextControl({ c, entry, mono }: { c: RegistryCtx; entry: SchemaEntry; mono?: boolean }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const multiline = Boolean(entry.type.multiline);
  const isReviewGuideSlot = entry.key.startsWith("review.guides.") || (entry.key.startsWith("review.repos.") && entry.key.includes(".guides."));
  const disabledSlot = isReviewGuideSlot && entry.value === false;
  const serverStr = typeof entry.value === "string" ? entry.value : "";

  const [draft, setDraft] = useState<string | null>(null);
  const [base, setBase] = useState<Record<string, unknown> | null>(null);
  const [liveConflict, setLiveConflict] = useState<FieldConflict | null>(null);
  const prevServer = useRef(serverStr);

  useEffect(() => {
    if (serverStr !== prevServer.current) {
      prevServer.current = serverStr;
      if (draft !== null && draft !== serverStr) {
        setLiveConflict(fieldConflictOnLiveUpdate([entry.key], new Set([entry.key]), draft, serverStr));
      } else if (draft === null) {
        setLiveConflict(null);
      }
    }
  }, [serverStr, draft, entry.key]);

  const activeConflict = liveConflict ?? c.conflicts[where] ?? null;

  const save = (keepOverride?: Record<string, unknown>) => {
    if (draft === null) return;
    if (!canSaveDraft(activeConflict, keepOverride !== undefined)) return;
    const trimmed = multiline ? draft : draft.trim();
    const val = trimmed === "" && !multiline ? null : trimmed;
    c.change(where, patchAt(path, val), `Saved ${entry.label}`, keepOverride ?? base ?? undefined).then((s) => {
      if (s) {
        setDraft(null);
        setBase(null);
        setLiveConflict(null);
      }
    });
  };

  const val = draft ?? serverStr;
  const dirty = draft !== null && draft !== serverStr;

  return (
    <div className="set-field-col">
      {multiline ? (
        <textarea
          className="set-textarea"
          value={val}
          rows={Math.min(10, Math.max(3, val.split("\n").length + 1))}
          disabled={!!lock}
          title={lock ?? undefined}
          onChange={(e) => {
            if (draft === null) setBase(captureExpect(c.schema, [entry.key], entry.value ?? null));
            setDraft(e.target.value);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
              e.preventDefault();
              save();
            } else if (e.key === "Escape") {
              e.preventDefault();
              setDraft(null);
              setBase(null);
              setLiveConflict(null);
              c.clearConflict(where);
            }
          }}
        />
      ) : (
        <div className="set-inline-wrap">
          <input
            className={`set-input${mono ? " mono-s set-input-wide" : ""}`}
            value={val}
            disabled={!!lock}
            title={lock ?? undefined}
            placeholder={disabledSlot ? "Disabled (false)" : typeof entry.default === "string" ? entry.default : "(not set)"}
            onChange={(e) => {
              if (draft === null) setBase(captureExpect(c.schema, [entry.key], entry.value ?? null));
              setDraft(e.target.value);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                save();
              } else if (e.key === "Escape") {
                e.preventDefault();
                setDraft(null);
                setBase(null);
                setLiveConflict(null);
                c.clearConflict(where);
              }
            }}
          />
          {dirty && (
            <>
              <button
                type="button"
                className="btn btn-small btn-primary"
                disabled={c.busy === where || !!lock || !!activeConflict}
                onClick={() => save()}
              >
                Save
              </button>
              <button
                type="button"
                className="btn btn-small btn-ghost"
                onClick={() => {
                  setDraft(null);
                  setBase(null);
                  setLiveConflict(null);
                  c.clearConflict(where);
                }}
              >
                Cancel
              </button>
            </>
          )}
          {isReviewGuideSlot && !dirty && (
            <button
              type="button"
              className="btn btn-small btn-ghost"
              disabled={c.busy === where || !!lock}
              onClick={() =>
                c.change(where, patchAt(path, disabledSlot ? null : false), disabledSlot ? `${entry.label}: restored default` : `${entry.label}: disabled`)
              }
            >
              {disabledSlot ? "Re-enable" : "Disable"}
            </button>
          )}
        </div>
      )}
      {multiline && dirty && (
        <div className="set-actions">
          <span className="spacer" />
          <button type="button" className="btn btn-small btn-ghost" onClick={() => (setDraft(null), setBase(null), setLiveConflict(null))}>
            Cancel
          </button>
          <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock || !!activeConflict} onClick={() => save()}>
            Save
          </button>
        </div>
      )}
      {activeConflict && (
        <InlineConflict
          conflict={activeConflict}
          busy={c.busy === where}
          onKeep={() => {
            const fresh = activeConflict.key === entry.key ? activeConflict.now : (schemaValue(c.schema, entry.key) ?? null);
            save({ [entry.key]: fresh });
          }}
          onUse={() => {
            setDraft(null);
            setBase(null);
            setLiveConflict(null);
            c.clearConflict(where);
          }}
        />
      )}
      {c.errs[where] && <div className="set-err">{c.errs[where]}</div>}
    </div>
  );
}

function NumberControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const kind = entry.type.kind;
  const isFloat = kind === "float";
  const isDuration = kind === "duration";
  const isUsd = entry.key.endsWith("_usd");
  const allowNull = entry.default === null || entry.default === undefined;
  const min = isDuration ? (entry.type.min_s ?? 0) : (entry.type.min ?? 0);
  const max = isDuration ? (entry.type.max_s ?? 3600) : (entry.type.max ?? 10000);
  const curNum = typeof entry.value === "number" ? entry.value : typeof entry.default === "number" ? entry.default : null;
  const serverText = curNum !== null ? String(curNum) : "";

  const [draft, setDraft] = useState<string | null>(null);
  const [problem, setProblem] = useState<string | null>(null);

  // Use stepper for small non-nullable integer ranges
  if (kind === "int" && !allowNull && curNum !== null && max - min <= 20) {
    return (
      <div className="set-inline-wrap">
        <span className={`set-stepper${lock ? " is-disabled" : ""}`} role="group" aria-label={entry.label} title={lock ?? undefined}>
          <button
            type="button"
            disabled={c.busy === where || !!lock || curNum <= min}
            onClick={() => c.change(where, patchAt(path, curNum - 1), `${entry.label}: ${curNum - 1}`)}
            aria-label={`Fewer ${entry.label}`}
          >
            -
          </button>
          <span className="set-step-n">{curNum}</span>
          <button
            type="button"
            disabled={c.busy === where || !!lock || curNum >= max}
            onClick={() => c.change(where, patchAt(path, curNum + 1), `${entry.label}: ${curNum + 1}`)}
            aria-label={`More ${entry.label}`}
          >
            +
          </button>
        </span>
        <InlineErr c={c} where={where} />
      </div>
    );
  }

  const shown = draft ?? serverText;
  const parsed = Number(shown);
  const dirty = draft !== null && shown.trim() !== serverText;

  const save = () => {
    const raw = shown.trim();
    if (!raw && allowNull) {
      setProblem(null);
      c.change(where, patchAt(path, null), `${entry.label}: off`).then((s) => {
        if (s) setDraft(null);
      });
      return;
    }
    const n = Number(raw);
    if (!raw || !Number.isFinite(n)) return setProblem(`Enter a number between ${min} and ${max}.`);
    if (!isFloat && !Number.isInteger(n)) return setProblem(`Enter a whole number between ${min} and ${max}.`);
    if (n < min || n > max) return setProblem(`Must be between ${min} and ${max}${isDuration ? " seconds" : ""}.`);
    setProblem(null);
    c.change(where, patchAt(path, n), `${entry.label}: ${isDuration ? timeoutWord(n) : isUsd ? `$${n}` : n}`).then((s) => {
      if (s) setDraft(null);
    });
  };

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        {isUsd && <span className="muted small">$</span>}
        <input
          type="number"
          className="set-input set-num"
          min={min}
          max={max}
          step={isFloat ? "0.01" : "1"}
          value={shown}
          placeholder={allowNull ? "Off" : undefined}
          disabled={!!lock}
          title={lock ?? undefined}
          onChange={(e) => {
            setDraft(e.target.value);
            setProblem(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              save();
            } else if (e.key === "Escape") {
              setDraft(null);
              setProblem(null);
            }
          }}
        />
        {isDuration && (
          <span className="muted small">
            s{shown.trim() && Number.isFinite(parsed) && parsed >= 0 ? ` (${timeoutWord(Math.round(parsed))})` : ""}
          </span>
        )}
        {!isDuration && (
          <span className="muted small">
            {isUsd ? `USD${allowNull ? " · blank = off" : ""}` : allowNull ? `${min}–${max} · blank = off` : `${min} to ${max}`}
          </span>
        )}
        {dirty && (
          <>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={save}>
              Save
            </button>
            <button type="button" className="btn btn-small btn-ghost" onClick={() => (setDraft(null), setProblem(null))}>
              Cancel
            </button>
          </>
        )}
      </div>
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

const PLACEMENT_GROUP_LABELS: Record<Exclude<PlacementSettingGroup, "inherit" | "auto">, string> = {
  sandbox_pools: "Sandbox pools (Yard)",
  host_pools: "Host pools",
  workers: "Macs",
  custom: "Saved",
};

/** Structured placement dropdown for per-repo Review/Build placement settings. */
export function PlacementSelectControl({
  c,
  entryKey,
  path,
  label,
  value,
  allowInherit = false,
  help,
  source,
  part,
}: {
  c: RegistryCtx;
  entryKey: string;
  path: string[];
  label: string;
  value?: string | null;
  allowInherit?: boolean;
  help?: string;
  source?: string;
  part: "build" | "review";
}) {
  const where = `reg.${entryKey}`;
  const lock = c.lockFor(entryKey);
  const current = typeof value === "string" ? value.trim() : "";
  const effective = current || (allowInherit ? "" : "auto");
  const options = placementSettingOptions(c.targets ?? [], {
    allowInherit,
    currentValue: current || null,
    workers: c.workers,
  });
  const topOptions = options.filter((o) => o.group === "inherit" || o.group === "auto");
  const groupedOrder: Exclude<PlacementSettingGroup, "inherit" | "auto">[] = ["sandbox_pools", "host_pools", "workers", "custom"];

  const onChange = (next: string) => {
    const patchVal = next === "" ? null : next;
    const msg = next === "" ? `${label}: inherit repo default` : `${label}: ${next}`;
    void c.change(where, patchAt(path, patchVal), msg);
  };

  const fallbackName = c.s[part].lua_exists ? `${part}.lua's` : "the default";

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        <select
          className="set-select set-placement-select"
          aria-label={label}
          value={effective}
          disabled={c.busy === where || !!lock}
          title={lock ?? undefined}
          onChange={(e) => onChange(e.target.value)}
        >
          {topOptions.map((o) => (
            <option key={o.value || "__inherit"} value={o.value}>
              {o.label}
            </option>
          ))}
          {groupedOrder.map((grp) => {
            const items = options.filter((o) => o.group === grp);
            if (items.length === 0) return null;
            return (
              <optgroup key={grp} label={PLACEMENT_GROUP_LABELS[grp]}>
                {items.map((o) => (
                  <option key={o.value} value={o.value}>
                    {o.label}
                  </option>
                ))}
              </optgroup>
            );
          })}
        </select>
        {help && <span className="set-sentence">{help}</span>}
      </div>
      {source === "settings" && (
        <span className="set-here">
          Set here
          <span className="act-dot">·</span>
          <button
            type="button"
            className="set-link"
            disabled={c.busy === where || !!lock}
            onClick={() => c.change(where, patchAt(path, null), `${label}: back to ${fallbackName}`)}
          >
            Use {fallbackName}
          </button>
        </span>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

/** Multi-select chip toggle for `execution.auto_pools` and per-repo `*.auto_pools`. */
export function AutoPoolsControl({
  c,
  entryKey,
  path,
  label,
  value,
  inherited = false,
  inheritLabel,
  help,
  source,
  part,
}: {
  c: RegistryCtx;
  entryKey: string;
  path: string[];
  label: string;
  value: unknown;
  inherited?: boolean;
  inheritLabel?: string;
  help?: string;
  source?: string;
  part?: "build" | "review";
}) {
  const where = `reg.${entryKey}`;
  const lock = c.lockFor(entryKey);
  const saved = Array.isArray(value) ? value.filter((x): x is string => typeof x === "string" && x.trim().length > 0) : [];
  const available = providerPoolOptions(c.targets ?? []);
  const availableNames = new Set(available.map((p) => p.name));
  const extraSaved = saved.filter((s) => !availableNames.has(s));
  const [manual, setManual] = useState("");
  const [problem, setProblem] = useState<string | null>(null);

  const commit = (next: string[], msg: string) => {
    setProblem(null);
    void c.change(where, patchAt(path, next), msg);
  };

  const toggle = (name: string) => {
    const has = saved.includes(name);
    const next = has ? saved.filter((s) => s !== name) : [...saved, name];
    commit(next, has ? `${label}: removed ${name}` : `${label}: added ${name}`);
  };

  const addManual = () => {
    const raw = manual.trim();
    if (!raw) return;
    if (!isValidAutoPool(raw)) {
      setProblem("Use <provider>:<pool> (for example, yard:review) with no spaces.");
      return;
    }
    if (saved.includes(raw)) {
      setManual("");
      setProblem(null);
      return;
    }
    setManual("");
    commit([...saved, raw], `${label}: added ${raw}`);
  };

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        {available.length > 0 && (
          <span className="set-chips" role="group" aria-label={label}>
            {available.map((pool) => {
              const on = saved.includes(pool.name);
              return (
                <button
                  type="button"
                  key={pool.name}
                  className={`set-chip${on ? " on" : ""}`}
                  aria-pressed={on}
                  disabled={c.busy === where || !!lock}
                  title={pool.subtitle ? `${pool.name} — ${pool.subtitle}` : pool.name}
                  onClick={() => toggle(pool.name)}
                >
                  <span className="mono-s">{pool.name}</span>
                  {pool.subtitle && <span className="set-chip-sub"> · {pool.subtitle}</span>}
                </button>
              );
            })}
          </span>
        )}
        {extraSaved.map((name) => (
          <span key={name} className="set-chip on set-chip-removable" title="Saved pool (provider currently offline)">
            <span className="mono-s">{name}</span>
            <button
              type="button"
              className="set-chip-x"
              aria-label={`Remove ${name}`}
              disabled={c.busy === where || !!lock}
              onClick={() => toggle(name)}
            >
              <IconX size={10} />
            </button>
          </span>
        ))}
        {inherited && saved.length === 0 && (
          <span className="muted small">{inheritLabel ?? "Inheriting execution.auto_pools"}</span>
        )}
      </div>
      <div className="set-inline-wrap">
        <input
          className="set-input mono-s"
          value={manual}
          disabled={!!lock}
          placeholder={available.length === 0 ? "yard:review (no providers enrolled yet)" : "Add pool (provider:pool)"}
          onChange={(e) => {
            setManual(e.target.value);
            setProblem(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              addManual();
            }
          }}
        />
        <button
          type="button"
          className="btn btn-small"
          disabled={!manual.trim() || c.busy === where || !!lock}
          onClick={addManual}
        >
          Add
        </button>
        {!inherited && inheritLabel && source === "settings" && (
          <button
            type="button"
            className="set-link"
            disabled={c.busy === where || !!lock}
            onClick={() => c.change(where, patchAt(path, null), `${label}: inherit global`)}
          >
            {inheritLabel}
          </button>
        )}
      </div>
      {help && <span className="set-sentence set-help-line">{help}</span>}
      {part && !inheritLabel && source === "settings" && (
        <span className="set-here">
          Set here
          <span className="act-dot">·</span>
          <button
            type="button"
            className="set-link"
            disabled={c.busy === where || !!lock}
            onClick={() => c.change(where, patchAt(path, null), `${label}: reset`)}
          >
            Reset
          </button>
        </span>
      )}
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

/** Chip editor for per-repo `requires` tags (`os:macos`, `os:linux`, `xcode`, `gvisor`, custom). */
export function RequiresChipsControl({
  c,
  entryKey,
  path,
  label,
  value,
  help,
  source,
  part,
}: {
  c: RegistryCtx;
  entryKey: string;
  path: string[];
  label: string;
  value: unknown;
  help?: string;
  source?: string;
  part: "build" | "review";
}) {
  const where = `reg.${entryKey}`;
  const lock = c.lockFor(entryKey);
  const saved = Array.isArray(value) ? value.filter((x): x is string => typeof x === "string" && x.trim().length > 0) : [];
  const suggestedSet = new Set<string>(SUGGESTED_REQUIRES);
  const customSaved = saved.filter((s) => !suggestedSet.has(s));
  const [adding, setAdding] = useState("");
  const [problem, setProblem] = useState<string | null>(null);

  const commit = (next: string[], msg: string) => {
    setProblem(null);
    void c.change(where, patchAt(path, next), msg);
  };

  const toggle = (tag: string) => {
    const has = saved.includes(tag);
    const next = has ? saved.filter((x) => x !== tag) : [...saved, tag];
    commit(next, has ? `${label}: removed ${tag}` : `${label}: added ${tag}`);
  };

  const addCustom = () => {
    const raw = adding.trim();
    if (!raw) return;
    if (/[\s\x00-\x1f\x7f]/.test(raw)) {
      setProblem("Requirement tags cannot contain spaces.");
      return;
    }
    if (saved.includes(raw)) {
      setAdding("");
      setProblem(null);
      return;
    }
    setAdding("");
    commit([...saved, raw], `${label}: added ${raw}`);
  };

  const fallbackName = c.s[part].lua_exists ? `${part}.lua's` : "the default";

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        <span className="set-chips" role="group" aria-label={label}>
          {SUGGESTED_REQUIRES.map((tag) => {
            const on = saved.includes(tag);
            return (
              <button
                type="button"
                key={tag}
                className={`set-chip mono-s${on ? " on" : ""}`}
                aria-pressed={on}
                disabled={c.busy === where || !!lock}
                onClick={() => toggle(tag)}
              >
                {tag}
              </button>
            );
          })}
          {customSaved.map((tag) => (
            <span key={tag} className="set-chip on set-chip-removable mono-s">
              <span>{tag}</span>
              <button
                type="button"
                className="set-chip-x"
                aria-label={`Remove ${tag}`}
                disabled={c.busy === where || !!lock}
                onClick={() => toggle(tag)}
              >
                <IconX size={10} />
              </button>
            </span>
          ))}
        </span>
      </div>
      <div className="set-inline-wrap">
        <input
          className="set-input mono-s"
          value={adding}
          disabled={!!lock}
          placeholder="tool:cargo, label:gpu"
          onChange={(e) => {
            setAdding(e.target.value);
            setProblem(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              addCustom();
            }
          }}
        />
        <button
          type="button"
          className="btn btn-small"
          disabled={!adding.trim() || c.busy === where || !!lock}
          onClick={addCustom}
        >
          Add
        </button>
      </div>
      {help && <span className="set-sentence set-help-line">{help}</span>}
      {source === "settings" && (
        <span className="set-here">
          Set here
          <span className="act-dot">·</span>
          <button
            type="button"
            className="set-link"
            disabled={c.busy === where || !!lock}
            onClick={() => c.change(where, patchAt(path, null), `${label}: back to ${fallbackName}`)}
          >
            Use {fallbackName}
          </button>
        </span>
      )}
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function ListControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const itemKind = entry.type.item?.kind ?? "text";
  const current = Array.isArray(entry.value) ? entry.value : [];
  const [adding, setAdding] = useState("");
  const [problem, setProblem] = useState<string | null>(null);

  if (itemKind === "agent") {
    const isRepoReviewers = entry.key.startsWith("review.repos.") && entry.key.endsWith(".reviewers");
    const isReviewers = entry.key === "review.reviewers" || isRepoReviewers;
    const isInherited = isRepoReviewers && (entry.value === null || entry.value === undefined);
    const agentKey = (x: unknown): string =>
      typeof x === "string" ? x : x && typeof x === "object" && typeof (x as { agent?: unknown }).agent === "string" ? String((x as { agent: string }).agent) : "";
    const activeKeys = current.map(agentKey).filter(Boolean);
    const toggle = (k: string) => {
      const has = activeKeys.includes(k);
      let next: unknown[];
      if (has) {
        next = current.filter((x) => agentKey(x) !== k);
        if (isRepoReviewers && next.length === 0) {
          setProblem(null);
          c.change(where, patchAt(path, null), `Reset ${entry.label} to global`);
          return;
        }
        if (isReviewers && next.length === 0) {
          setProblem("Keep at least one reviewer.");
          return;
        }
      } else {
        if (isReviewers && current.length >= 4) {
          setProblem("At most 4 reviewers can run at once.");
          return;
        }
        next = [...current, k];
      }
      setProblem(null);
      c.change(where, patchAt(path, next), `Updated ${entry.label}`);
    };
    return (
      <div className="set-field-col">
        <div className="set-inline-wrap">
          <span className="set-chips" role="group" aria-label={entry.label} title={lock ?? undefined}>
            {AGENTS.map((a) => (
              <button
                type="button"
                key={a.key}
                className={`set-chip${activeKeys.includes(a.key) ? " on" : ""}`}
                aria-pressed={activeKeys.includes(a.key)}
                disabled={c.busy === where || !!lock}
                title={lock ?? undefined}
                onClick={() => toggle(a.key)}
              >
                {a.label}
              </button>
            ))}
          </span>
          {isRepoReviewers &&
            (isInherited ? (
              <span className="muted small">Using global</span>
            ) : (
              <button
                type="button"
                className="set-link"
                disabled={c.busy === where || !!lock}
                onClick={() => {
                  setProblem(null);
                  c.change(where, patchAt(path, null), `Reset ${entry.label} to global`);
                }}
              >
                Use global
              </button>
            ))}
        </div>
        {problem && <div className="set-err">{problem}</div>}
        <InlineErr c={c} where={where} />
      </div>
    );
  }

  const items = current.filter((x): x is string => typeof x === "string");
  const isPath = itemKind === "path";

  const add = () => {
    const v = adding.trim();
    if (!v) return;
    if (items.includes(v)) {
      setProblem(`${v} is already in the list.`);
      return;
    }
    setProblem(null);
    c.change(where, patchAt(path, [...items, v]), `Added to ${entry.label}`).then((s) => {
      if (s) setAdding("");
    });
  };

  const remove = (idx: number) => {
    const next = items.filter((_, i) => i !== idx);
    c.change(where, patchAt(path, next), `Removed from ${entry.label}`);
  };

  return (
    <div className="set-list-ed">
      {items.length > 0 && (
        <div className="set-list-chips">
          {items.map((item, idx) => (
            <span key={`${item}-${idx}`} className="set-list-chip">
              <span className={isPath ? "mono-s" : ""}>{item}</span>
              <button
                type="button"
                className="set-list-rm"
                disabled={c.busy === where || !!lock}
                aria-label={`Remove ${item}`}
                onClick={() => remove(idx)}
              >
                <IconX size={11} />
              </button>
            </span>
          ))}
        </div>
      )}
      <div className="set-inline-wrap">
        <input
          className={`set-input${isPath ? " mono-s" : ""}`}
          value={adding}
          disabled={!!lock}
          title={lock ?? undefined}
          placeholder={isPath ? "~/bin or /opt/homebrew/bin" : "Add item"}
          onChange={(e) => {
            setAdding(e.target.value);
            setProblem(null);
          }}
          onKeyDown={(e) => e.key === "Enter" && (e.preventDefault(), add())}
        />
        <button type="button" className="btn btn-small" disabled={c.busy === where || !!lock || !adding.trim()} onClick={add}>
          <IconPlus size={12} /> Add
        </button>
      </div>
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function AgentControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const v = entry.value;
  const isOptionalOverride = entry.default === null && (entry.key.startsWith("review.repos.") || entry.key.startsWith("build.repos."));
  const isInherited = isOptionalOverride && (v === null || v === undefined);
  const curObj = v && typeof v === "object" && !Array.isArray(v) ? (v as { agent?: string; extra_args?: string[]; effort?: unknown }) : null;
  const curAgent = typeof v === "string" ? v : (curObj?.agent ?? (isOptionalOverride ? null : "claude"));
  const curExtra = Array.isArray(curObj?.extra_args) ? curObj!.extra_args.join(" ") : "";

  const [openExtra, setOpenExtra] = useState(false);
  const [extraDraft, setExtraDraft] = useState(curExtra);

  const pickAgent = (a: string) => {
    const next = curObj ? { ...curObj, agent: a } : { agent: a };
    c.change(where, patchAt(path, next), `${entry.label}: ${agentLabel(a)}`);
  };

  const saveExtra = () => {
    if (!curAgent) return;
    const parts = extraDraft
      .trim()
      .split(/\s+/)
      .filter(Boolean);
    const next: Record<string, unknown> = { ...(curObj ?? {}), agent: curAgent, extra_args: parts.length ? parts : null };
    c.change(where, patchAt(path, next), `Updated ${entry.label} options`).then((s) => s && setOpenExtra(false));
  };

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        <span className={`seg seg-text set-seg${lock ? " is-disabled" : ""}`} role="radiogroup" aria-label={entry.label} title={lock ?? undefined}>
          {AGENTS.map((a) => (
            <button
              type="button"
              key={a.key}
              role="radio"
              aria-checked={curAgent === a.key}
              className={curAgent === a.key ? "on" : ""}
              disabled={c.busy === where || !!lock}
              onClick={() => curAgent !== a.key && pickAgent(a.key)}
            >
              {a.label}
            </button>
          ))}
        </span>
        {isInherited ? (
          <span className="muted small">Using global</span>
        ) : (
          <>
            <button
              type="button"
              className="set-link"
              disabled={!!lock}
              onClick={() => {
                setExtraDraft(curExtra);
                setOpenExtra((o) => !o);
              }}
            >
              {openExtra ? "Hide args" : curExtra ? `Args: ${curExtra}` : "Extra args"}
            </button>
            {isOptionalOverride && (
              <button
                type="button"
                className="set-link"
                disabled={c.busy === where || !!lock}
                onClick={() => {
                  setOpenExtra(false);
                  c.change(where, patchAt(path, null), `Reset ${entry.label} to global`);
                }}
              >
                Use global
              </button>
            )}
          </>
        )}
      </div>
      {openExtra && !isInherited && (
        <div className="set-inline-wrap">
          <input
            className="set-input mono-s set-input-wide"
            value={extraDraft}
            placeholder="--model sonnet"
            onChange={(e) => setExtraDraft(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && saveExtra()}
          />
          <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={saveExtra}>
            Save
          </button>
        </div>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function AgentCfgControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const obj = (entry.value && typeof entry.value === "object" && !Array.isArray(entry.value) ? entry.value : {}) as {
    program?: string;
    args?: string[];
    extra_args?: string[];
  };
  const [open, setOpen] = useState(false);
  const [program, setProgram] = useState(obj.program ?? "");
  const [args, setArgs] = useState((obj.args ?? []).join(" "));
  const [extraArgs, setExtraArgs] = useState((obj.extra_args ?? []).join(" "));

  const summaryParts: string[] = [];
  if (obj.program) summaryParts.push(`program: ${obj.program}`);
  if (obj.args?.length) summaryParts.push(`args: ${obj.args.join(" ")}`);
  if (obj.extra_args?.length) summaryParts.push(`extra: ${obj.extra_args.join(" ")}`);

  const startEdit = () => {
    setProgram(obj.program ?? "");
    setArgs((obj.args ?? []).join(" "));
    setExtraArgs((obj.extra_args ?? []).join(" "));
    setOpen(true);
  };

  const save = () => {
    const splitArgs = (s: string) =>
      s
        .trim()
        .split(/\s+/)
        .filter(Boolean);
    const p = program.trim();
    const a = splitArgs(args);
    const ea = splitArgs(extraArgs);
    const payload: Record<string, unknown> = {
      program: p || null,
      args: a.length ? a : null,
      extra_args: ea.length ? ea : null,
    };
    const allEmpty = !p && a.length === 0 && ea.length === 0;
    c.change(where, patchAt(path, allEmpty ? null : payload), `Saved ${entry.key}`).then((s) => {
      if (s) setOpen(false);
    });
  };

  return (
    <div className="set-field-col">
      <div className="set-inline-wrap">
        <span className={`set-sentence${summaryParts.length ? " mono-s" : ""}`}>
          {summaryParts.length ? summaryParts.join(" · ") : "Built-in command"}
        </span>
        {!open && (
          <button type="button" className="set-link" disabled={!!lock} title={lock ?? undefined} onClick={startEdit}>
            Configure
          </button>
        )}
      </div>
      {open && (
        <div className="set-check-edit">
          <div className="set-check-fields">
            <label className="set-field set-field-grow">
              <span>Program</span>
              <input className="set-input mono-s" value={program} placeholder="default binary" onChange={(e) => setProgram(e.target.value)} />
            </label>
          </div>
          <div className="set-check-fields">
            <label className="set-field set-field-grow">
              <span>Replace args (space-separated)</span>
              <input className="set-input mono-s" value={args} placeholder="leave empty to keep defaults" onChange={(e) => setArgs(e.target.value)} />
            </label>
            <label className="set-field set-field-grow">
              <span>Extra args (appended)</span>
              <input className="set-input mono-s" value={extraArgs} placeholder="-m gpt-5.6" onChange={(e) => setExtraArgs(e.target.value)} />
            </label>
          </div>
          <div className="set-actions">
            <span className="spacer" />
            <button type="button" className="btn btn-small btn-ghost" onClick={() => setOpen(false)}>
              Cancel
            </button>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={save}>
              Save
            </button>
          </div>
        </div>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function GenericGatesControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const keys = entry.type.keys ?? [];
  const vals = (entry.value && typeof entry.value === "object" && !Array.isArray(entry.value) ? entry.value : {}) as Record<string, string>;
  return (
    <div className="set-field-col">
      {keys.map((gk) => {
        const where = `reg.${entry.key}.${gk}`;
        const lock = c.lockFor(`${entry.key}.${gk}`);
        const v = vals[gk] === "auto" ? "auto" : "ask";
        return (
          <div key={gk} className="set-inline-wrap">
            <span className="mono-s set-gate-k">{gk}</span>
            <span className={`seg seg-text set-seg${lock ? " is-disabled" : ""}`} role="radiogroup" aria-label={gk}>
              {(["ask", "auto"] as const).map((opt) => (
                <button
                  type="button"
                  key={opt}
                  role="radio"
                  aria-checked={v === opt}
                  className={v === opt ? "on" : ""}
                  disabled={c.busy === where || !!lock}
                  onClick={() => v !== opt && c.change(where, patchAt([...pathFromKey(entry.key), gk], opt), `${gk}: ${opt}`)}
                >
                  {labelForOption(opt)}
                </button>
              ))}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function GenericChecksControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const obj = (entry.value && typeof entry.value === "object" && !Array.isArray(entry.value) ? entry.value : {}) as Record<string, unknown>;
  const names = Object.keys(obj).filter((k) => obj[k] !== false && obj[k] !== null);
  const [name, setName] = useState("");
  const [run, setRun] = useState("");
  const [problem, setProblem] = useState<string | null>(null);

  const add = () => {
    const p = checkProblem({ name, run, timeout: CHECK_TIMEOUT }, names);
    if (p) return setProblem(p);
    setProblem(null);
    c.change(where, patchAt([...path, name.trim()], checkValue({ run, required: true, timeout: CHECK_TIMEOUT })), `Added check ${name.trim()}`).then((s) => {
      if (s) {
        setName("");
        setRun("");
      }
    });
  };

  return (
    <div className="set-field-col">
      {names.map((k) => {
        const raw = obj[k];
        const cmd = typeof raw === "string" ? raw : raw && typeof raw === "object" ? String((raw as { run?: unknown }).run ?? "") : "";
        return (
          <div key={k} className="set-inline-wrap">
            <code className="set-code-chip">{k}</code>
            <span className="mono-s muted">{cmd}</span>
            <button type="button" className="set-link" disabled={c.busy === where || !!lock} onClick={() => c.change(where, patchAt([...path, k], null), `Removed ${k}`)}>
              Remove
            </button>
          </div>
        );
      })}
      <div className="set-inline-wrap">
        <input className="set-input mono-s" value={name} disabled={!!lock} placeholder="name" onChange={(e) => setName(e.target.value)} />
        <input className="set-input mono-s" value={run} disabled={!!lock} placeholder="cargo test" onChange={(e) => setRun(e.target.value)} onKeyDown={(e) => e.key === "Enter" && add()} />
        <button type="button" className="btn btn-small" disabled={c.busy === where || !!lock} onClick={add}>
          Add
        </button>
      </div>
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function SavedViewsControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const list = Array.isArray(entry.value)
    ? entry.value.filter((x): x is Record<string, unknown> => Boolean(x && typeof x === "object" && !Array.isArray(x)))
    : [];

  const summarize = (v: Record<string, unknown>): string => {
    const parts: string[] = [];
    const f = v.filters && typeof v.filters === "object" && !Array.isArray(v.filters) ? (v.filters as Record<string, unknown>) : {};
    if (typeof f.repo === "string" && f.repo) parts.push(`repo:${f.repo}`);
    if (typeof f.session === "string" && f.session) parts.push(`session:${f.session}`);
    if (typeof f.runtime === "string" && f.runtime) parts.push(`runtime:${f.runtime}`);
    if (typeof f.protocol === "string" && f.protocol) parts.push(`protocol:${f.protocol}`);
    if (Array.isArray(f.status) && f.status.length) parts.push(`status:${f.status.join(",")}`);
    if (f.needs_me === true) parts.push("needs me");
    if (f.stalled === true) parts.push("stalled");
    if (typeof v.group_by === "string" && v.group_by) parts.push(`group:${v.group_by}`);
    return parts.length ? parts.join(" · ") : "All dockets";
  };

  const removeView = (id: string, name: string) => {
    const next = list.filter((item) => item.id !== id);
    c.change(where, patchAt(path, next), `Removed saved view ${name || id}`);
  };

  return (
    <div className="set-field-col">
      {list.length === 0 ? (
        <div className="set-empty-line">No custom saved views yet. Built-in starter views are always available.</div>
      ) : (
        <div className="set-price-list">
          {list.map((v, idx) => {
            const id = typeof v.id === "string" ? v.id : String(idx);
            const name = typeof v.name === "string" && v.name.trim() ? v.name : id;
            return (
              <div key={id} className="set-price-row">
                <span className="set-price-name">
                  {name} <code className="set-code-chip">{id}</code>
                </span>
                <span className="set-price-vals mono-s muted">{summarize(v)}</span>
                <span className="set-check-acts">
                  <button
                    type="button"
                    className="set-link"
                    disabled={c.busy === where || !!lock}
                    title={lock ?? `Remove saved view ${name}`}
                    onClick={() => removeView(id, name)}
                  >
                    Remove
                  </button>
                </span>
              </div>
            );
          })}
        </div>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

// ---- Fleet v2 Execution object editors (`accounts`, `aging`, `admission`) ----

function AccountsControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const rows = parseAccountRows(entry.value);
  const [editing, setEditing] = useState<{ draft: AccountDraft; editingName?: string } | null>(null);
  const [problem, setProblem] = useState<string | null>(null);

  const appLabel = (k: string) => EXEC_AGENT_APPS.find((a) => a.key === k)?.label ?? k;

  const saveRow = () => {
    if (!editing) return;
    const res = validateAccountDraft(
      editing.draft,
      rows.map((r) => r.name),
      editing.editingName,
    );
    if ("error" in res) return setProblem(res.error);
    const next: AccountRow[] = editing.editingName
      ? rows.map((r) => (r.name === editing.editingName ? res.value : r))
      : [...rows, res.value];
    setProblem(null);
    c.change(where, patchAt(path, next), `Saved account ${res.value.name}`).then((s) => {
      if (s) setEditing(null);
    });
  };

  const removeRow = (name: string) => {
    const next = rows.filter((r) => r.name !== name);
    c.change(where, patchAt(path, next), `Removed account ${name}`);
  };

  return (
    <div className="set-prices">
      {rows.length === 0 && !editing && (
        <div className="set-empty-line">No agent accounts configured. All apps run without account caps.</div>
      )}
      {rows.length > 0 && (
        <div className="set-price-list">
          {rows.map((r) => (
            <div key={r.name} className="set-price-row">
              <span className="set-price-name mono-s">{r.name}</span>
              <span className="set-price-vals muted small">
                {r.apps.map(appLabel).join(", ")} · {r.workers.includes("*") ? "all workers" : r.workers.join(", ")} · max {r.max}
              </span>
              <span className="set-check-acts">
                <button
                  type="button"
                  className="set-link"
                  disabled={!!lock}
                  title={lock ?? undefined}
                  onClick={() => {
                    setEditing({ draft: accountDraftFrom(r), editingName: r.name });
                    setProblem(null);
                  }}
                >
                  Edit
                </button>
                <button
                  type="button"
                  className="set-link"
                  disabled={c.busy === where || !!lock}
                  title={lock ?? undefined}
                  onClick={() => removeRow(r.name)}
                >
                  Remove
                </button>
              </span>
            </div>
          ))}
        </div>
      )}

      {editing ? (
        <div className="set-check-edit">
          <div className="set-check-fields">
            <label className="set-field">
              <span>Account name</span>
              <input
                className="set-input mono-s"
                value={editing.draft.name}
                placeholder="claude"
                onChange={(e) => {
                  setEditing({ ...editing, draft: { ...editing.draft, name: e.target.value } });
                  setProblem(null);
                }}
                onKeyDown={(e) => e.key === "Enter" && saveRow()}
              />
            </label>
            <label className="set-field set-field-grow">
              <span>Workers (* or labels)</span>
              <input
                className="set-input mono-s"
                value={editing.draft.workersText}
                placeholder="* or studio, mbp"
                onChange={(e) => {
                  setEditing({ ...editing, draft: { ...editing.draft, workersText: e.target.value } });
                  setProblem(null);
                }}
                onKeyDown={(e) => e.key === "Enter" && saveRow()}
              />
            </label>
            <label className="set-field">
              <span>Max concurrent</span>
              <input
                className="set-input set-num"
                inputMode="numeric"
                value={editing.draft.maxText}
                placeholder="4"
                onChange={(e) => {
                  setEditing({
                    ...editing,
                    draft: { ...editing.draft, maxText: e.target.value.replace(/[^0-9]/g, "") },
                  });
                  setProblem(null);
                }}
                onKeyDown={(e) => e.key === "Enter" && saveRow()}
              />
            </label>
          </div>
          <div className="set-field">
            <span>Apps covered</span>
            <span className="set-chips" role="group" aria-label="Account apps">
              {EXEC_AGENT_APPS.map((a) => {
                const on = editing.draft.apps.includes(a.key);
                return (
                  <button
                    type="button"
                    key={a.key}
                    className={`set-chip${on ? " on" : ""}`}
                    aria-pressed={on}
                    onClick={() => {
                      const nextApps = on
                        ? editing.draft.apps.filter((x) => x !== a.key)
                        : [...editing.draft.apps, a.key];
                      setEditing({ ...editing, draft: { ...editing.draft, apps: nextApps } });
                      setProblem(null);
                    }}
                  >
                    {a.label}
                  </button>
                );
              })}
            </span>
          </div>
          <div className="set-actions">
            <span className="set-sentence">Lowercase slug (a–z, 0–9, -). Use * to cover every worker.</span>
            <span className="spacer" />
            <button
              type="button"
              className="btn btn-small btn-ghost"
              onClick={() => {
                setEditing(null);
                setProblem(null);
              }}
            >
              Cancel
            </button>
            <button
              type="button"
              className="btn btn-small btn-primary"
              disabled={c.busy === where || !!lock}
              onClick={saveRow}
            >
              {editing.editingName ? "Save account" : "Add account"}
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      ) : (
        <button
          type="button"
          className="btn btn-small btn-ghost set-add"
          disabled={!!lock}
          title={lock ?? undefined}
          onClick={() => {
            setEditing({ draft: accountDraftFrom() });
            setProblem(null);
          }}
        >
          <IconPlus size={12} /> Add account
        </button>
      )}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function AgingControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const server = agingDraftFrom(entry.value, entry.default);
  const [draft, setDraft] = useState<AgingDraft | null>(null);
  const [problem, setProblem] = useState<string | null>(null);

  const shown = draft ?? server;
  const dirty = draft !== null && (draft.normal.trim() !== server.normal || draft.background.trim() !== server.background);

  const save = () => {
    const res = validateAgingDraft(shown);
    if ("error" in res) return setProblem(res.error);
    setProblem(null);
    c.change(
      where,
      patchAt(path, res.value),
      `Priority aging: normal ${res.value.normal}, background ${res.value.background}`,
    ).then((s) => {
      if (s) setDraft(null);
    });
  };

  const onKey = (e: React.KeyboardEvent) => {
    if (e.key === "Enter") {
      e.preventDefault();
      save();
    } else if (e.key === "Escape") {
      setDraft(null);
      setProblem(null);
    }
  };

  return (
    <div className="set-field-col">
      <div className="set-exec-grid">
        <label className="set-field">
          <span>Normal → Interactive</span>
          <input
            className="set-input mono-s"
            value={shown.normal}
            disabled={!!lock}
            title={lock ?? undefined}
            placeholder="10m"
            onChange={(e) => {
              setDraft({ ...shown, normal: e.target.value });
              setProblem(null);
            }}
            onKeyDown={onKey}
          />
        </label>
        <label className="set-field">
          <span>Background → Normal</span>
          <input
            className="set-input mono-s"
            value={shown.background}
            disabled={!!lock}
            title={lock ?? undefined}
            placeholder="30m"
            onChange={(e) => {
              setDraft({ ...shown, background: e.target.value });
              setProblem(null);
            }}
            onKeyDown={onKey}
          />
        </label>
      </div>
      {dirty && (
        <div className="set-inline-wrap">
          <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={save}>
            Save
          </button>
          <button
            type="button"
            className="btn btn-small btn-ghost"
            onClick={() => {
              setDraft(null);
              setProblem(null);
            }}
          >
            Cancel
          </button>
        </div>
      )}
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

function AdmissionControl({ c, entry }: { c: RegistryCtx; entry: SchemaEntry }) {
  const where = `reg.${entry.key}`;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const server = admissionDraftFrom(entry.value, entry.default);
  const [draft, setDraft] = useState<AdmissionDraft | null>(null);
  const [problem, setProblem] = useState<string | null>(null);

  const shown = draft ?? server;
  const dirty =
    draft !== null &&
    ADMISSION_FIELDS.some((f) => draft[f.key].trim() !== server[f.key]);

  const setField = (k: AdmissionKey, val: string) => {
    setDraft({ ...shown, [k]: val.replace(/[^0-9]/g, "") });
    setProblem(null);
  };

  const save = () => {
    const res = validateAdmissionDraft(shown);
    if ("error" in res) return setProblem(res.error);
    setProblem(null);
    c.change(where, patchAt(path, res.value), `Saved ${entry.label}`).then((s) => {
      if (s) setDraft(null);
    });
  };

  const onKey = (e: React.KeyboardEvent) => {
    if (e.key === "Enter") {
      e.preventDefault();
      save();
    } else if (e.key === "Escape") {
      setDraft(null);
      setProblem(null);
    }
  };

  return (
    <div className="set-field-col">
      <div className="set-exec-grid">
        {ADMISSION_FIELDS.map((f) => (
          <label key={f.key} className="set-field">
            <span>{f.label}</span>
            <input
              type="number"
              min={0}
              step={1}
              className="set-input set-num"
              value={shown[f.key]}
              disabled={!!lock}
              title={lock ?? undefined}
              placeholder="0"
              onChange={(e) => setField(f.key, e.target.value)}
              onKeyDown={onKey}
            />
          </label>
        ))}
      </div>
      <div className="set-inline-wrap">
        <span className="muted small">0 turns a limit off.</span>
        {dirty && (
          <>
            <button type="button" className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={save}>
              Save
            </button>
            <button
              type="button"
              className="btn btn-small btn-ghost"
              onClick={() => {
                setDraft(null);
                setProblem(null);
              }}
            >
              Cancel
            </button>
          </>
        )}
      </div>
      {problem && <div className="set-err">{problem}</div>}
      <InlineErr c={c} where={where} />
    </div>
  );
}

// ---- Main RegistryControl dispatcher ----

/**
 * Renders any visible schema entry automatically according to its `Kind`.
 * Supports all 19 kinds emitted by `src/settings/registry.rs`.
 */
export function RegistryControl({
  c,
  entry,
  labelOverride,
}: {
  c: RegistryCtx;
  entry: SchemaEntry;
  labelOverride?: string;
}) {
  const where = `reg.${entry.key}`;
  const kind = entry.type.kind;
  const lock = c.lockFor(entry.key);
  const path = pathFromKey(entry.key);
  const displayLabel = labelOverride ?? entry.label;

  // Lua config files: read-only viewer (never written over the API).
  if (kind === "lua_file") {
    const val = (entry.value && typeof entry.value === "object" ? entry.value : {}) as { file?: string; exists?: boolean };
    const file: LuaFileName = val.file === "build.lua" || entry.key === "lua.build" ? "build.lua" : "review.lua";
    return (
      <div className="set-row" data-setting-key={entry.key}>
        <span className="set-label">{displayLabel}</span>
        <div className="set-value">
          <div className="set-inline-wrap">
            <button type="button" className="btn btn-small" onClick={() => c.openLua(file)}>
              <IconCode size={13} /> View {file}
            </button>
            <button type="button" className="btn btn-small btn-ghost" onClick={() => c.openHistory(file)}>
              <IconHistory size={13} /> History
            </button>
            <span className={`set-status-pill ${val.exists ? "ok" : "off"}`}>{val.exists ? "Present" : "Not created"}</span>
          </div>
          {entry.readonly_reason && <span className="set-sentence set-help-line">{entry.readonly_reason}</span>}
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </div>
      </div>
    );
  }

  // Read-only Hub / env / outward settings
  if (entry.access === "read_only") {
    const fmt = formatReadOnlyValue(entry.value);
    return (
      <div className="set-row" data-setting-key={entry.key}>
        <span className="set-label">{displayLabel}</span>
        <div className="set-value">
          <div className="set-ro-line">
            <span className={`set-ro-text${fmt.mono ? " mono-s" : ""}${fmt.empty ? " muted" : ""}`}>{fmt.text}</span>
            <span className={`set-meta-badge ${entry.source === "env" ? "env" : ""}`}>
              {entry.source === "env" ? (
                <>
                  Set by <code>{entry.locked_by ?? entry.env ?? "env"}</code>
                </>
              ) : entry.source === "lua" ? (
                "lua"
              ) : entry.source === "settings" ? (
                "settings"
              ) : (
                "default"
              )}
            </span>
            {entry.restart && <span className="set-meta-badge restart">Takes effect on restart</span>}
            {entry.readonly_reason && <span className="set-sentence">{entry.readonly_reason}</span>}
          </div>
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </div>
      </div>
    );
  }

  let control: ReactNode = null;

  switch (kind) {
    case "bool": {
      const checked = Boolean(entry.value);
      control = (
        <>
          <ToggleSwitch
            label={displayLabel}
            checked={checked}
            disabled={c.busy === where}
            lockReason={lock}
            onChange={(next) => c.change(where, patchAt(path, next), `${displayLabel}: ${next ? "on" : "off"}`)}
          />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
          <InlineErr c={c} where={where} />
        </>
      );
      break;
    }
    case "int":
    case "float":
    case "duration": {
      control = (
        <>
          <NumberControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "choice": {
      const opts = entry.type.options ?? [];
      const cur = typeof entry.value === "string" ? entry.value : typeof entry.default === "string" ? entry.default : "";
      control = (
        <>
          {opts.length <= 4 ? (
            <span className={`seg seg-text set-seg${lock ? " is-disabled" : ""}`} role="radiogroup" aria-label={displayLabel} title={lock ?? undefined}>
              {opts.map((o) => (
                <button
                  type="button"
                  key={o}
                  role="radio"
                  aria-checked={cur === o}
                  className={cur === o ? "on" : ""}
                  disabled={c.busy === where || !!lock}
                  title={lock ?? undefined}
                  onClick={() => cur !== o && c.change(where, patchAt(path, o), `${displayLabel}: ${labelForOption(o)}`)}
                >
                  {labelForOption(o)}
                </button>
              ))}
            </span>
          ) : (
            <select
              className="set-select"
              aria-label={displayLabel}
              value={cur}
              disabled={c.busy === where || !!lock}
              title={lock ?? undefined}
              onChange={(e) => c.change(where, patchAt(path, e.target.value), `${displayLabel}: ${labelForOption(e.target.value)}`)}
            >
              {opts.map((o) => (
                <option key={o} value={o}>
                  {labelForOption(o)}
                </option>
              ))}
            </select>
          )}
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
          <InlineErr c={c} where={where} />
        </>
      );
      break;
    }
    case "text": {
      control = (
        <>
          <TextControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "path": {
      control = (
        <>
          <TextControl c={c} entry={entry} mono />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "list": {
      if (entry.key === "execution.auto_pools" || entry.key.endsWith(".auto_pools")) {
        control = (
          <>
            <AutoPoolsControl
              c={c}
              entryKey={entry.key}
              path={path}
              label={displayLabel}
              value={entry.value}
              help={entry.help}
              source={entry.source}
            />
            <MetaBadges entry={entry} />
            <ResetLink c={c} entry={entry} where={where} />
          </>
        );
      } else {
        control = (
          <>
            <ListControl c={c} entry={entry} />
            <MetaBadges entry={entry} />
            {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
            <ResetLink c={c} entry={entry} where={where} />
          </>
        );
      }
      break;
    }
    case "agent": {
      control = (
        <>
          <AgentControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "agent_cfg": {
      control = (
        <>
          <AgentCfgControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "post_rule": {
      control = (
        <>
          <GenericPostRule c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "effort_rule": {
      control = (
        <>
          <EffortRuleControl
            c={c}
            entryKey={entry.key}
            label={displayLabel}
            value={entry.value}
            luaFn={entry.lua_fn}
            fnNote={entry.fn_note}
            help={entry.help}
            source={entry.source}
          />
          <MetaBadges entry={entry} />
        </>
      );
      break;
    }
    case "gates": {
      control = (
        <>
          <GenericGatesControl c={c} entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </>
      );
      break;
    }
    case "checks": {
      control = (
        <>
          <GenericChecksControl c={c} entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </>
      );
      break;
    }
    case "prices": {
      control = <PricesEditor c={c} entry={entry} />;
      break;
    }
    case "doc": {
      const ids = Array.isArray(entry.value) ? entry.value.filter((x): x is string => typeof x === "string") : [];
      control = (
        <>
          <div className="set-doc-links">
            {ids.map((id) => (
              <button type="button" key={id} className="btn btn-small btn-ghost" onClick={() => c.openDoc(id)}>
                <IconFile size={12} /> {id}
              </button>
            ))}
          </div>
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </>
      );
      break;
    }
    case "secret": {
      control = <SecretControl c={c} entry={entry} />;
      break;
    }
    case "lua_file": {
      const val = (entry.value && typeof entry.value === "object" ? entry.value : {}) as { file?: string; exists?: boolean };
      const file: LuaFileName = val.file === "build.lua" || entry.key === "lua.build" ? "build.lua" : "review.lua";
      control = (
        <>
          <div className="set-inline-wrap">
            <button type="button" className="btn btn-small" onClick={() => c.openLua(file)}>
              <IconCode size={13} /> Edit {file}
            </button>
            <button type="button" className="btn btn-small btn-ghost" onClick={() => c.openHistory(file)}>
              <IconHistory size={13} /> History
            </button>
            <span className={`set-status-pill ${val.exists ? "ok" : "off"}`}>{val.exists ? "Present" : "Not created"}</span>
          </div>
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
        </>
      );
      break;
    }
    case "saved_views": {
      control = (
        <>
          <SavedViewsControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "accounts": {
      control = (
        <>
          <AccountsControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "aging": {
      control = (
        <>
          <AgingControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    case "admission": {
      control = (
        <>
          <AdmissionControl c={c} entry={entry} />
          <MetaBadges entry={entry} />
          {entry.help && <span className="set-sentence set-help-line">{entry.help}</span>}
          <ResetLink c={c} entry={entry} where={where} />
        </>
      );
      break;
    }
    default: {
      const fmt = formatReadOnlyValue(entry.value);
      control = <span className={`set-ro-text${fmt.mono ? " mono-s" : ""}${fmt.empty ? " muted" : ""}`}>{fmt.text}</span>;
    }
  }

  return (
    <div className="set-row" data-setting-key={entry.key}>
      <span className="set-label">{displayLabel}</span>
      <div className="set-value">{control}</div>
    </div>
  );
}

/** Render a list of schema entries inside `.set-rows`. */
export function RegistryRows({
  c,
  entries,
  labelFor,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  labelFor?: (entry: SchemaEntry) => string;
}) {
  if (entries.length === 0) return null;
  return (
    <div className="set-rows">
      {entries.map((entry) => (
        <RegistryControl key={entry.key} c={c} entry={entry} labelOverride={labelFor?.(entry)} />
      ))}
    </div>
  );
}
