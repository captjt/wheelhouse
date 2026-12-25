import { useState, type ReactNode } from "react";
import type { ApiError } from "../api";
import {
  IconBell,
  IconDownload,
  IconGlobe,
  IconHook,
  IconMemory,
  IconMoon,
  IconTeam,
  IconTerminal,
} from "../icons";
import { useToast } from "../ui";
import {
  installMemoryModel,
  powerPill,
  runSetupHooks,
  runSetupSkill,
  runSetupTailnet,
  setupActionLockReason,
  splitHubEntries,
  unsubscribePush,
  type SchemaEntry,
} from "./api";
import { MigratePanel } from "./MigratePanel";
import { RegistryRows, type RegistryCtx } from "./RegistryControl";

function SectionShell({
  id,
  title,
  lead,
  lockReason,
  action,
  children,
}: {
  id: string;
  title: string;
  lead?: ReactNode;
  lockReason?: string | null;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="set-section" id={`set-${id}`}>
      <div className="set-head">
        <h2>{title}</h2>
        <span className="spacer" />
        {action}
      </div>
      {lead && <p className="set-lead">{lead}</p>}
      {lockReason && <div className="set-lock-note">{lockReason}</div>}
      {children}
    </section>
  );
}

// ---- Memory ----

export function MemorySection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  const toast = useToast();
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const mem = c.setup?.memory;

  const downloadModel = () => {
    if (busy) return;
    setBusy(true);
    setErr(null);
    installMemoryModel().then(
      (r) => {
        setBusy(false);
        toast(
          r.installed
            ? "Embedding model is already installed"
            : "Started downloading the local embedding model",
        );
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(false);
        setErr(e.message);
      },
    );
  };

  return (
    <SectionShell
      id="memory"
      title="Memory"
      lead="How Wheelhouse remembers decisions across sessions and hands matching notes to agent prompts."
      lockReason={lockReason}
    >
      <RegistryRows c={c} entries={entries} />
      {mem && (
        <div className="set-card set-setup-card">
          <div className="set-card-head">
            <div className="set-card-title-row">
              <IconMemory size={14} />
              <span className="set-card-title">Local embedding model</span>
              <span
                className={`set-status-pill ${mem.model_installed ? "ok" : mem.model_downloading ? "warn" : "off"}`}
              >
                {mem.model_installed
                  ? "Installed"
                  : mem.model_downloading
                    ? "Downloading..."
                    : "Not downloaded"}
              </span>
            </div>
            {!mem.model_installed && (
              <button
                type="button"
                className="btn btn-small"
                disabled={busy || mem.model_downloading}
                onClick={downloadModel}
              >
                <IconDownload size={12} />{" "}
                {mem.model_downloading || busy
                  ? "Downloading..."
                  : "Download model"}
              </button>
            )}
          </div>
          <div className="set-sentence">
            <span className="mono-s">{mem.model}</span> in{" "}
            <span className="mono-s">{mem.model_dir}</span>. Used to rank
            memories locally by meaning.
          </div>
          {mem.model_error && <div className="set-err">{mem.model_error}</div>}
          {err && <div className="set-err">{err}</div>}
        </div>
      )}
    </SectionShell>
  );
}

// ---- Notifications ----

function hostOf(endpoint: string): string {
  try {
    return new URL(endpoint).host;
  } catch {
    return endpoint;
  }
}

export function NotificationsSection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  const toast = useToast();
  const [busy, setBusy] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const push = c.setup?.push;

  const removeOne = (endpoint: string) => {
    setBusy(endpoint);
    setErr(null);
    unsubscribePush({ endpoint }).then(
      () => {
        setBusy(null);
        toast("Unsubscribed device from web push");
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr(e.message);
      },
    );
  };

  const removeAll = () => {
    setBusy("__all__");
    setErr(null);
    unsubscribePush({ all: true }).then(
      () => {
        setBusy(null);
        toast("Unsubscribed all phone web push devices");
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr(e.message);
      },
    );
  };

  return (
    <SectionShell
      id="notifications"
      title="Notifications"
      lead="Alerts when work waits on you."
      lockReason={lockReason}
    >
      <RegistryRows c={c} entries={entries} />
      {push?.route && <div className="set-sentence">{push.route}</div>}
      {push && (
        <div className="set-card set-setup-card">
          <div className="set-card-head">
            <div className="set-card-title-row">
              <IconBell size={14} />
              <span className="set-card-title">
                Phone web push subscriptions
              </span>
              <span className="view-count">{push.count}</span>
            </div>
            {push.count > 0 && (
              <button
                type="button"
                className="btn btn-small btn-ghost"
                disabled={busy !== null}
                onClick={removeAll}
              >
                {busy === "__all__" ? "Removing..." : "Unsubscribe all"}
              </button>
            )}
          </div>
          {push.subscriptions.length === 0 ? (
            <div className="set-sentence">
              No phones subscribed to web push yet. Open Wheelhouse over your
              tailnet on your phone to subscribe.
            </div>
          ) : (
            <div className="set-sub-list">
              {push.subscriptions.map((sub) => (
                <div key={sub.endpoint} className="set-sub-row">
                  <div className="set-sub-main">
                    <span className="set-sub-agent">
                      {sub.agent || hostOf(sub.endpoint)}
                    </span>
                    <span
                      className="mono-s muted set-sub-ep"
                      title={sub.endpoint}
                    >
                      {hostOf(sub.endpoint)}
                      {sub.last_ok ? ` · last ok ${sub.last_ok}` : ""}
                      {sub.failures > 0
                        ? ` · ${sub.failures} failure${sub.failures === 1 ? "" : "s"}`
                        : ""}
                    </span>
                  </div>
                  <button
                    type="button"
                    className="btn btn-small btn-ghost"
                    disabled={busy !== null}
                    onClick={() => removeOne(sub.endpoint)}
                  >
                    {busy === sub.endpoint ? "Removing..." : "Unsubscribe"}
                  </button>
                </div>
              ))}
            </div>
          )}
          {err && <div className="set-err">{err}</div>}
        </div>
      )}
    </SectionShell>
  );
}

// ---- Costs ----

export function CostsSection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  return (
    <SectionShell
      id="costs"
      title="Costs"
      lead="Custom token prices for Recap, in dollars per million tokens."
      lockReason={lockReason}
    >
      <RegistryRows c={c} entries={entries} />
    </SectionShell>
  );
}

// ---- Setup ----

export function SetupSection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  const toast = useToast();
  const [busy, setBusy] = useState<string | null>(null);
  const [errs, setErrs] = useState<Record<string, string>>({});
  const setup = c.setup;

  const setErr = (k: string, msg: string | null) =>
    setErrs((prev) => {
      const next = { ...prev };
      if (msg) next[k] = msg;
      else delete next[k];
      return next;
    });

  const runHooks = (action: "install" | "remove") => {
    setBusy(`hooks.${action}`);
    setErr("hooks", null);
    runSetupHooks(action).then(
      () => {
        setBusy(null);
        toast(
          action === "install"
            ? "Installed agent hooks"
            : "Removed agent hooks",
        );
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr("hooks", e.message);
      },
    );
  };

  const runSkill = (action: "install" | "remove") => {
    setBusy(`skill.${action}`);
    setErr("skill", null);
    runSetupSkill(action).then(
      () => {
        setBusy(null);
        toast(
          action === "install"
            ? "Installed Wheelhouse agent skill"
            : "Removed Wheelhouse agent skill",
        );
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr("skill", e.message);
      },
    );
  };

  const runTailnet = (action: "publish" | "unpublish") => {
    setBusy(`tailnet.${action}`);
    setErr("tailnet", null);
    runSetupTailnet(action).then(
      () => {
        setBusy(null);
        toast(
          action === "publish"
            ? "Published Wheelhouse over Tailscale"
            : "Stopped publishing over Tailscale",
        );
        c.reloadAll();
      },
      (e: ApiError) => {
        setBusy(null);
        setErr("tailnet", e.message);
      },
    );
  };

  const hooksLock = setupActionLockReason(setup?.hooks?.disabled_reason);
  const skillLock = setupActionLockReason(setup?.skill?.disabled_reason);
  const tailnetLock = setupActionLockReason(setup?.tailnet?.disabled_reason);
  const hooksComplete = Boolean(
    setup?.hooks?.claude &&
    setup?.hooks?.agy &&
    (!setup?.hooks?.pi_present || setup?.hooks?.pi),
  );

  return (
    <SectionShell
      id="setup"
      title="Setup"
      lead="Connect external services and local tools."
      lockReason={lockReason}
    >
      <RegistryRows c={c} entries={entries} />

      {setup && (
        <div className="set-setup-grid">
          {/* Agent hooks */}
          <div className="set-card set-setup-card">
            <div className="set-card-head">
              <div className="set-card-title-row">
                <IconHook size={14} />
                <span className="set-card-title">Agent hooks</span>
                <span
                  className={`set-status-pill ${setup.hooks.installed ? "ok" : "off"}`}
                >
                  {setup.hooks.installed ? "Installed" : "Not installed"}
                </span>
              </div>
              <div className="set-inline-wrap">
                {(!setup.hooks.installed || !hooksComplete) && (
                  <button
                    type="button"
                    className="btn btn-small"
                    disabled={!!busy || !!hooksLock}
                    title={hooksLock ?? undefined}
                    onClick={() => runHooks("install")}
                  >
                    {busy === "hooks.install"
                      ? "Installing..."
                      : setup.hooks.installed
                        ? "Reinstall"
                        : "Install"}
                  </button>
                )}
                {setup.hooks.installed && (
                  <button
                    type="button"
                    className="btn btn-small btn-ghost"
                    disabled={!!busy || !!hooksLock}
                    title={hooksLock ?? undefined}
                    onClick={() => runHooks("remove")}
                  >
                    {busy === "hooks.remove" ? "Removing..." : "Remove"}
                  </button>
                )}
              </div>
            </div>
            <div className="set-setup-kv">
              <span>
                Claude Code:{" "}
                {setup.hooks.claude ? "installed" : "not installed"}
              </span>
              <span className="mono-s muted">{setup.hooks.claude_path}</span>
              <span>
                Antigravity: {setup.hooks.agy ? "installed" : "not installed"}
              </span>
              <span className="mono-s muted">{setup.hooks.agy_path}</span>
              {setup.hooks.pi_present && (
                <>
                  <span>
                    Pi: {setup.hooks.pi ? "installed" : "not installed"}
                  </span>
                  <span className="mono-s muted">{setup.hooks.pi_path}</span>
                </>
              )}
            </div>
            {hooksLock && (
              <div className="set-disabled-reason">{hooksLock}</div>
            )}
            {errs.hooks && <div className="set-err">{errs.hooks}</div>}
          </div>

          {/* Agent skill */}
          <div className="set-card set-setup-card">
            <div className="set-card-head">
              <div className="set-card-title-row">
                <span className="set-card-title">Wheelhouse skill</span>
                <span
                  className={`set-status-pill ${setup.skill.installed ? "ok" : "off"}`}
                >
                  {setup.skill.installed ? "Installed" : "Not installed"}
                </span>
              </div>
              <div className="set-inline-wrap">
                {!setup.skill.installed && (
                  <button
                    type="button"
                    className="btn btn-small"
                    disabled={!!busy || !!skillLock}
                    title={skillLock ?? undefined}
                    onClick={() => runSkill("install")}
                  >
                    {busy === "skill.install" ? "Installing..." : "Install"}
                  </button>
                )}
                {setup.skill.installed && (
                  <button
                    type="button"
                    className="btn btn-small btn-ghost"
                    disabled={!!busy || !!skillLock}
                    title={skillLock ?? undefined}
                    onClick={() => runSkill("remove")}
                  >
                    {busy === "skill.remove" ? "Removing..." : "Remove"}
                  </button>
                )}
              </div>
            </div>
            <div className="set-sentence">
              <span className="mono-s">{setup.skill.path}</span>
              {setup.skill.linked.length > 0 &&
                ` · linked in ${setup.skill.linked.join(", ")}`}
            </div>
            {skillLock && (
              <div className="set-disabled-reason">{skillLock}</div>
            )}
            {errs.skill && <div className="set-err">{errs.skill}</div>}
          </div>

          {/* Keep awake: the toggles are power.* in the rows above; this says what the hub holds now. */}
          {setup.power && (
            <div
              className="set-card set-setup-card"
              data-setting-key="power.status"
            >
              <div className="set-card-head">
                <div className="set-card-title-row">
                  <IconMoon size={14} />
                  <span className="set-card-title">Keep awake</span>
                  <span
                    className={`set-status-pill ${powerPill(setup.power).tone}`}
                  >
                    {powerPill(setup.power).text}
                  </span>
                </div>
              </div>
              <div className="set-sentence">{setup.power.note}</div>
              {setup.power.locked_by && (
                <div className="set-disabled-reason">
                  Set by {setup.power.locked_by}: change it there and restart
                  the hub.
                </div>
              )}
            </div>
          )}

          {/* Tailnet */}
          <div className="set-card set-setup-card">
            <div className="set-card-head">
              <div className="set-card-title-row">
                <IconGlobe size={14} />
                <span className="set-card-title">Tailnet access</span>
                <span
                  className={`set-status-pill ${setup.tailnet.published ? "ok" : setup.tailnet.running ? "warn" : "off"}`}
                >
                  {setup.tailnet.published
                    ? "Published"
                    : setup.tailnet.running
                      ? "Not published"
                      : setup.tailnet.installed
                        ? "Tailscale offline"
                        : "Tailscale not installed"}
                </span>
              </div>
              <div className="set-inline-wrap">
                {setup.tailnet.published ? (
                  <button
                    type="button"
                    className="btn btn-small btn-ghost"
                    disabled={!!busy || !!tailnetLock}
                    title={tailnetLock ?? undefined}
                    onClick={() => runTailnet("unpublish")}
                  >
                    {busy === "tailnet.unpublish" ? "Stopping..." : "Unpublish"}
                  </button>
                ) : (
                  <button
                    type="button"
                    className="btn btn-small"
                    disabled={
                      !!busy || !!tailnetLock || !setup.tailnet.installed
                    }
                    title={
                      tailnetLock ??
                      (!setup.tailnet.installed
                        ? "Install Tailscale first"
                        : undefined)
                    }
                    onClick={() => runTailnet("publish")}
                  >
                    {busy === "tailnet.publish" ? "Publishing..." : "Publish"}
                  </button>
                )}
              </div>
            </div>
            <div className="set-sentence">
              {setup.tailnet.url ? (
                <>
                  Phone URL: <span className="mono-s">{setup.tailnet.url}</span>
                  {setup.tailnet.owner ? ` · owner ${setup.tailnet.owner}` : ""}
                </>
              ) : (
                "Serves Wheelhouse over Tailscale HTTPS so you can check work and approve gates from your phone."
              )}
            </div>
            {tailnetLock && (
              <div className="set-disabled-reason">{tailnetLock}</div>
            )}
            {errs.tailnet && <div className="set-err">{errs.tailnet}</div>}
          </div>

          {/* Team */}
          <div className="set-card set-setup-card">
            <div className="set-card-head">
              <div className="set-card-title-row">
                <IconTeam size={14} />
                <span className="set-card-title">Team workspace</span>
                <span
                  className={`set-status-pill ${setup.team.joined ? "ok" : "off"}`}
                >
                  {setup.team.joined ? "Joined" : "Not joined"}
                </span>
              </div>
            </div>
            <div className="set-sentence">
              {setup.team.joined ? (
                <>
                  <strong>{setup.team.name}</strong> as{" "}
                  <span className="mono-s">{setup.team.me}</span>
                  {setup.team.url ? (
                    <>
                      {" "}
                      · <span className="mono-s">{setup.team.url}</span>
                    </>
                  ) : null}
                </>
              ) : (
                "Run wh team create or wh team join from the CLI to connect to a shared team workspace."
              )}
            </div>
          </div>

          {/* Pane names */}
          <div className="set-card set-setup-card">
            <div className="set-card-head">
              <div className="set-card-title-row">
                <IconTerminal size={14} />
                <span className="set-card-title">Live agent panes</span>
                <span className="view-count">{setup.panes.length}</span>
              </div>
            </div>
            {setup.panes.length === 0 ? (
              <div className="set-sentence">No live agent panes right now.</div>
            ) : (
              <div className="set-pane-list">
                {setup.panes.map((p) => (
                  <div key={p.block} className="set-pane-row">
                    <span className="mono-s set-pane-name">{p.name}</span>
                    <span className="muted small">{p.app}</span>
                    <span className="muted small">
                      {p.runtime} · {p.session}
                    </span>
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      )}
    </SectionShell>
  );
}

// ---- Lua & Migration + Where these live ----

export function LuaAndFilesSection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  const { s } = c;
  return (
    <SectionShell
      id="lua"
      title="Lua & files"
      lead="View review.lua and build.lua (edit them directly on disk), or move editable review.lua data into settings.json."
      lockReason={lockReason}
    >
      <RegistryRows c={c} entries={entries} />
      <MigratePanel onMigrated={c.reloadAll} disabledReason={lockReason} />

      <div className="set-files-box">
        <div className="set-sub">Where these live</div>
        <dl className="set-dl">
          <dt>Your settings</dt>
          <dd className="mono-s">{s.file}</dd>
          <dt>build.lua</dt>
          <dd className="mono-s">
            {s.build.lua}
            {!s.build.lua_exists && (
              <span className="muted">
                {" "}
                · not there: Build uses settings.json and defaults
              </span>
            )}
          </dd>
          <dt>review.lua</dt>
          <dd className="mono-s">
            {s.review.lua}
            {!s.review.lua_exists && (
              <span className="muted">
                {" "}
                · not there: Review uses settings.json
              </span>
            )}
          </dd>
          <dt>What you replaced</dt>
          <dd className="mono-s">{s.history}</dd>
        </dl>
      </div>
    </SectionShell>
  );
}

// ---- Hub (Editable settings.json keys + Read-only env vars) ----

export function HubSection({
  c,
  entries,
  lockReason,
}: {
  c: RegistryCtx;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  const { editable, readOnly } = splitHubEntries(entries);
  return (
    <SectionShell
      id="hub"
      title="Hub"
      lead="Hub settings stored in settings.json, plus read-only environment variables for the hub process."
      lockReason={lockReason}
    >
      {entries.length === 0 ? (
        <div className="set-empty">Loading hub settings...</div>
      ) : (
        <>
          {editable.length > 0 && (
            <div className="set-group">
              <div className="set-sub">Hub settings</div>
              <RegistryRows c={c} entries={editable} />
            </div>
          )}
          {readOnly.length > 0 && (
            <div className={editable.length > 0 ? "set-group" : undefined}>
              {editable.length > 0 && <div className="set-sub">Environment variables (read-only)</div>}
              <div className="set-hub-table-wrap">
                <table className="set-hub-table">
                  <thead>
                    <tr>
                      <th>Setting</th>
                      <th>Env var</th>
                      <th>Value</th>
                      <th>Source</th>
                    </tr>
                  </thead>
                  <tbody>
                    {readOnly.map((e) => {
                      const val =
                        e.value === null || e.value === undefined || e.value === ""
                          ? "(not set)"
                          : String(e.value);
                      return (
                        <tr key={e.key} data-setting-key={e.key}>
                          <td>
                            <div className="set-hub-label">{e.label}</div>
                            <div className="set-hub-help">{e.help}</div>
                          </td>
                          <td className="mono-s muted">{e.env ?? ""}</td>
                          <td className="mono-s set-hub-val">{val}</td>
                          <td>
                            <span
                              className={`set-meta-badge ${e.source === "env" ? "env" : ""}`}
                            >
                              {e.source === "env" ? "env" : "default"}
                            </span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </div>
          )}
        </>
      )}
    </SectionShell>
  );
}
