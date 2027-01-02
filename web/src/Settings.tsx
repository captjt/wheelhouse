import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { get, orderRuntimes, post, type ApiError } from "./api";
import { fetchV1, useProviders, useWorkers } from "./book";
import {
  AGENTS,
  CHECK_TIMEOUT,
  PLAN_MODES,
  agentLabel,
  checkProblem,
  checkValue,
  docGroups,
  guideId,
  mergePatches,
  patchAt,
  planValue,
  repoSlugProblem,
  repoSlugs,
  rolePatch,
  setHere,
  timeoutWord,
  usedWord,
  varChanges,
  whenDraft,
  whenValue,
  type CheckSpec,
  type DocText,
  type Path,
  type Settings,
  type SettingsDoc,
  type WhenDraft,
} from "./config";
import { diffCounts, foldDiff, lineDiff } from "./diff";
import { MarkdownEditor, markdownKeys, type EditorHandle } from "./Editor";
import { IconBuild, IconCheck, IconCode, IconFile, IconHistory, IconPR, IconPause, IconPlay, IconPlus, IconSettings, IconShield, IconX } from "./icons";
import { checkState, checkWord, duration, shortSha } from "./evidence";
import { useChanges, useData, useHub } from "./live";
import { LargeTitle } from "./mobile";
import {
  brokenBanner,
  brokenBanners,
  canSaveDraft,
  captureExpect,
  concreteSchemaEntries,
  conflictFrom409,
  controlLockReason,
  docChangedInEvent,
  docConflictFrom409,
  extractExpect,
  fetchHistory,
  fieldConflictOnLiveUpdate,
  keepMineExpect,
  normalizeBroken,
  readHistory,
  renderableSections,
  restoreHistory,
  schemaEntry,
  schemaValue,
  sectionBrokenReason,
  settingsFollow,
  settingsViewFollow,
  unhandledSchemaEntries,
  type BrokenConfig,
  type DocNotice,
  type FieldConflict,
  type HistoryEntry,
  type LuaFileName,
  type SchemaEntry,
  type SettingsSchema,
  type SetupInfo,
} from "./settings/api";
import { LuaEditor } from "./settings/LuaEditor";
import {
  AutoPoolsControl,
  EffortRuleControl,
  PlacementSelectControl,
  RegistryControl,
  RegistryRows,
  RequiresChipsControl,
  type RegistryCtx,
} from "./settings/RegistryControl";
import { fetchTargets, type PlacementTarget } from "./placement";
import {
  CostsSection,
  HubSection,
  LuaAndFilesSection,
  MemorySection,
  NotificationsSection,
  SetupSection,
} from "./settings/SetupSection";
import "./settings/settings.css";
import { PoolsSection } from "./PoolViews";
import { ProvidersSection } from "./Providers";
import { WorkersSection } from "./Workers";
import { InlineMd, Kbd, Modal, useToast } from "./ui";

/**
 * Settings: standing orders, gates, runtimes, workers, providers, pools,
 * execution, agents, repos, Build and Review configuration, guides and briefs,
 * memory, notifications, costs, setup, Lua editor and migration, and hub settings.
 */

const STATIC_SECTIONS: [string, string][] = [
  ["orders", "Standing orders"],
  ["gates", "Gates"],
  ["runtimes", "Runtime"],
  ["workers", "Workers"],
  ["providers", "Providers"],
  ["pools", "Pools"],
  ["execution", "Execution"],
  ["agents", "Agents"],
  ["repos", "Repos"],
  ["build", "Build"],
  ["review", "Review"],
  ["guides", "Guides & briefs"],
  ["memory", "Memory"],
  ["notifications", "Notifications"],
  ["costs", "Costs"],
  ["setup", "Setup"],
  ["lua", "Lua & files"],
  ["hub", "Hub"],
];

const KNOWN_REGISTRY_SECTIONS = new Set([
  "Build",
  "Review",
  "Agents",
  "Guides",
  "Memory",
  "Notifications",
  "Costs",
  "Setup",
  "Lua",
  "Hub",
]);

/** What each part of Settings needs: the view, schema, setup info, live events, and how to change it. */
type Ctl = RegistryCtx & {
  lastEvent: { seq: number; changed: Set<string> };
  sectionLock: (id: string) => string | null;
};

export function SettingsView({ section, target }: { section?: string; target?: string }) {
  const hub = useHub();
  const toast = useToast();
  const { data, error, reload } = useData<Settings>("/api/settings", settingsViewFollow, { gap: 1000 });
  const { data: schema, reload: reloadSchema } = useData<SettingsSchema>("/api/settings/schema", settingsFollow, { gap: 200 });
  const { data: setup, reload: reloadSetup } = useData<SetupInfo>("/api/setup", settingsViewFollow, { gap: 1000 });
  const { workers } = useWorkers();
  const { providers } = useProviders();
  const [targets, setTargets] = useState<PlacementTarget[]>([]);
  const [targetsTick, setTargetsTick] = useState(0);
  const [errs, setErrs] = useState<Record<string, string>>({});
  const [conflicts, setConflicts] = useState<Record<string, FieldConflict>>({});
  const [busy, setBusy] = useState<string | null>(null);
  const [doc, setDoc] = useState<{ id: string; fresh?: string } | null>(null);
  const [luaFile, setLuaFile] = useState<LuaFileName | null>(null);
  const [historyFile, setHistoryFile] = useState<string | null>(null);
  const [lastEvent, setLastEvent] = useState<{ seq: number; changed: Set<string> }>({ seq: 0, changed: new Set() });
  const normalizedSection = section === "files" ? "lua" : section;
  const [here, setHere_] = useState(normalizedSection || "orders");

  useChanges((c) => {
    if (c.types.has("settings") && c.settingsChanged.size > 0) {
      setLastEvent((prev) => ({ seq: prev.seq + 1, changed: new Set(c.settingsChanged) }));
    }
  });

  useEffect(() => {
    let live = true;
    void fetchTargets(fetchV1).then((res) => {
      if (live && res) setTargets(res.targets);
    });
    return () => {
      live = false;
    };
  }, [targetsTick, workers?.length, providers?.length]);

  const reloadAll = () => {
    reload();
    reloadSchema();
    reloadSetup();
    setTargetsTick((n) => n + 1);
    hub.reload();
  };

  // Extra registry sections added in Rust that are not in the static list render automatically.
  const extraSections = useMemo(
    () => renderableSections(schema).filter((sec) => !KNOWN_REGISTRY_SECTIONS.has(sec)),
    [schema],
  );

  const navSections = useMemo<[string, string][]>(
    () => [
      ...STATIC_SECTIONS,
      ...extraSections.map((sec): [string, string] => [`extra-${sec.toLowerCase().replace(/[^a-z0-9]+/g, "-")}`, sec]),
    ],
    [extraSections],
  );

  const scroller = useRef<HTMLDivElement>(null);
  const colRef = useRef<HTMLDivElement>(null);
  const userScrolled = useRef(false);

  const findScrollParent = (el: HTMLElement): HTMLElement | null => {
    let p = el.parentElement;
    while (p) {
      const oy = window.getComputedStyle(p).overflowY;
      if ((oy === "auto" || oy === "scroll") && p.scrollHeight > p.clientHeight + 2) return p;
      p = p.parentElement;
    }
    return scroller.current;
  };

  const alignToSection = (id: string, behavior: ScrollBehavior = "auto"): boolean => {
    const el = document.getElementById(`set-${id}`);
    if (!el) return false;
    const parent = findScrollParent(el);
    if (!parent) {
      el.scrollIntoView({ block: "start", behavior });
      return true;
    }
    const pRect = parent.getBoundingClientRect();
    const eRect = el.getBoundingClientRect();
    const targetTop = Math.max(0, parent.scrollTop + (eRect.top - pRect.top) - 16);
    parent.scrollTo({ top: targetTop, behavior });
    return true;
  };

  const syncScrollSpy = () => {
    const root = scroller.current;
    if (!root) return;
    const parent = findScrollParent(colRef.current ?? root) ?? root;
    const top = parent.getBoundingClientRect().top + 80;
    let at = navSections[0]?.[0] ?? "orders";
    for (const [id] of navSections) {
      const el = document.getElementById(`set-${id}`);
      if (el && el.getBoundingClientRect().top <= top) at = id;
    }
    setHere_(at);
  };

  // Deep links: scroll once data, schema, and setup have rendered the target
  // section, and re-align if layout shifts before the user manually scrolls.
  useEffect(() => {
    userScrolled.current = false;
  }, [normalizedSection]);

  useEffect(() => {
    if (!normalizedSection || !data) return;
    const markUser = () => {
      userScrolled.current = true;
    };
    const root = scroller.current;
    const host = root?.closest(".view") as HTMLElement | null;
    const targets = [root, host].filter(Boolean) as HTMLElement[];
    for (const t of targets) {
      t.addEventListener("wheel", markUser, { passive: true });
      t.addEventListener("touchstart", markUser, { passive: true });
      t.addEventListener("pointerdown", markUser, { passive: true });
    }

    const doAlign = () => {
      if (userScrolled.current) return;
      if (alignToSection(normalizedSection, "auto")) {
        setHere_(normalizedSection);
      }
    };

    doAlign();
    const raf = window.requestAnimationFrame(doAlign);
    const col = colRef.current;
    const ro = col && typeof ResizeObserver !== "undefined" ? new ResizeObserver(doAlign) : null;
    if (col && ro) ro.observe(col);
    const stopTimer = window.setTimeout(() => ro?.disconnect(), 1800);

    return () => {
      window.cancelAnimationFrame(raf);
      window.clearTimeout(stopTimer);
      ro?.disconnect();
      for (const t of targets) {
        t.removeEventListener("wheel", markUser);
        t.removeEventListener("touchstart", markUser);
        t.removeEventListener("pointerdown", markUser);
      }
    };
  }, [normalizedSection, !!data, !!schema, !!setup]);

  const settle = (where: string, err: string | null) =>
    setErrs((e) => {
      const n = { ...e };
      if (err) n[where] = err;
      else delete n[where];
      return n;
    });
  const setConflict = (where: string, c: FieldConflict | null) =>
    setConflicts((prev) => {
      const n = { ...prev };
      if (c) n[where] = c;
      else delete n[where];
      return n;
    });

  const doChange = (
    where: string,
    patch: Record<string, unknown>,
    done?: string | ((s: Settings) => string),
    expectOverride?: Record<string, unknown>,
  ): Promise<Settings | null> => {
    if (!schema && !expectOverride) return Promise.resolve(null);
    setBusy(where);
    const expect = extractExpect(schema, patch, expectOverride);
    const payload = Object.keys(expect).length > 0 ? { ...patch, expect } : patch;
    return post<Settings>("/api/settings", payload).then(
      (s) => {
        setBusy(null);
        settle(where, null);
        setConflict(where, null);
        const msg = typeof done === "function" ? done(s) : done;
        if (msg) toast(msg);
        reloadAll();
        return s;
      },
      (e: ApiError) => {
        setBusy(null);
        const c = conflictFrom409(e, patch, done);
        if (c) {
          settle(where, null);
          setConflict(where, c);
          reload();
          reloadSchema();
        } else {
          settle(where, e.message);
        }
        return null;
      },
    );
  };

  const activeBroken: BrokenConfig[] = (() => {
    const list = normalizeBroken(schema?.broken);
    if (list.length > 0) return list;
    const out: BrokenConfig[] = [];
    if (data?.set_error) out.push({ file: "settings.json", error: data.set_error });
    if (data?.review.error) out.push({ file: "review.lua", error: data.review.error });
    if (data?.build.error) out.push({ file: "build.lua", error: data.build.error });
    return out;
  })();

  // Concrete keys rendered by bespoke UI across Orders, Gates, Agents, Repos, and Guides.
  const handledKeys = useMemo(() => {
    const set = new Set<string>([
      "build.paused",
      "build.gates",
      "review.enabled",
      "review.paused",
      "review.post_override",
      "review.post",
      "docs.guides",
      "docs.briefs.build",
      "docs.briefs.review",
    ]);
    if (data?.build.config) {
      set.add("build.builder");
      set.add("build.checker");
      set.add("build.prereview.reviewers");
      set.add("build.prereview.loops");
      set.add("build.fix_loops");
      set.add("build.max_tasks");
      set.add("build.pr.draft");
    }
    if (data?.review.config) {
      set.add("review.reviewers");
      set.add("review.checker");
      set.add("review.max_rounds");
    }
    if (data) {
      for (const slug of repoSlugs(data)) {
        for (const k of [
          `build.repos.${slug}.checkout`,
          `build.repos.${slug}.notes`,
          `build.repos.${slug}.base`,
          `build.repos.${slug}.plan`,
          `build.repos.${slug}.checks`,
          `build.repos.${slug}.placement`,
          `build.repos.${slug}.prereview_placement`,
          `build.repos.${slug}.builder_placement`,
          `build.repos.${slug}.checker_placement`,
          `build.repos.${slug}.auto_pools`,
          `build.repos.${slug}.requires`,
          `review.repos.${slug}.checkout`,
          `review.repos.${slug}.notes`,
          `review.repos.${slug}.post`,
          `review.repos.${slug}.on_push`,
          `review.repos.${slug}.placement`,
          `review.repos.${slug}.reviewer_placement`,
          `review.repos.${slug}.checker_placement`,
          `review.repos.${slug}.auto_pools`,
          `review.repos.${slug}.requires`,
          `review.repos.${slug}.effort.review`,
          `review.repos.${slug}.effort.check`,
          `review.repos.${slug}.guides.review`,
          `review.repos.${slug}.guides.style`,
          `review.repos.${slug}.guides.merge_risk`,
          `review.repos.${slug}.guides.check`,
        ]) {
          set.add(k);
        }
      }
    }
    // Also mark any repo-scoped schema keys handled by RepoCard
    for (const e of concreteSchemaEntries(schema)) {
      if (e.key.startsWith("build.repos.") || e.key.startsWith("review.repos.")) {
        set.add(e.key);
      }
    }
    return set;
  }, [data, schema]);

  const ctl: Ctl | null = data && {
    s: data,
    schema,
    setup,
    targets,
    workers,
    errs,
    conflicts,
    clearConflict: (where) => setConflict(where, null),
    keepMine: (where) => {
      const c = conflicts[where];
      if (!c?.retryPatch) {
        setConflict(where, null);
        return;
      }
      const ov = keepMineExpect(schema, c);
      if (ov) {
        doChange(where, c.retryPatch, c.done, ov);
        return;
      }
      get<SettingsSchema>("/api/settings/schema").then(
        (fresh) => {
          reloadSchema();
          doChange(where, c.retryPatch!, c.done, extractExpect(fresh, c.retryPatch!));
        },
        () => doChange(where, c.retryPatch!, c.done),
      );
    },
    lastEvent,
    busy,
    lockFor: (key) => controlLockReason(schema, activeBroken, key),
    sectionLock: (id) => sectionBrokenReason(activeBroken, id),
    openDoc: (id, fresh) => setDoc({ id, fresh }),
    openLua: (file) => setLuaFile(file),
    openHistory: (file) => setHistoryFile(file ?? "settings.json"),
    reloadAll,
    change: doChange,
    act: (where, url, body, done) => {
      setBusy(where);
      return post(url, body).then(
        () => {
          setBusy(null);
          settle(where, null);
          toast(done);
          reloadAll();
          return true;
        },
        (e: Error) => {
          setBusy(null);
          settle(where, e.message);
          return false;
        },
      );
    },
  };

  // The list beside follows the page as it scrolls.
  useEffect(() => {
    const root = scroller.current;
    if (!root || !data) return;
    const host = root.closest(".view") as HTMLElement | null;
    const on = () => syncScrollSpy();
    root.addEventListener("scroll", on, { passive: true });
    host?.addEventListener("scroll", on, { passive: true });
    return () => {
      root.removeEventListener("scroll", on);
      host?.removeEventListener("scroll", on);
    };
  }, [!!data, navSections]);

  const jump = (id: string) => {
    userScrolled.current = true;
    setHere_(id);
    alignToSection(id, "smooth");
  };

  const buildEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Build"), [schema, handledKeys]);
  const reviewEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Review"), [schema, handledKeys]);
  const allAgentExtraEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Agents"), [schema, handledKeys]);
  const executionEntries = useMemo(
    () => allAgentExtraEntries.filter((e) => e.key.startsWith("execution.")),
    [allAgentExtraEntries],
  );
  const agentExtraEntries = useMemo(
    () => allAgentExtraEntries.filter((e) => !e.key.startsWith("execution.")),
    [allAgentExtraEntries],
  );
  const guideExtraEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Guides"), [schema, handledKeys]);
  const memoryEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Memory"), [schema, handledKeys]);
  const notifyEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Notifications"), [schema, handledKeys]);
  const costEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Costs"), [schema, handledKeys]);
  const setupEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Setup"), [schema, handledKeys]);
  const luaEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Lua"), [schema, handledKeys]);
  const hubEntries = useMemo(() => unhandledSchemaEntries(schema, handledKeys, "Hub"), [schema, handledKeys]);

  return (
    <div className="view settings">
      <header className="view-head">
        <span className="view-title">
          <IconSettings size={15} /> Settings
        </span>
        <span className="spacer" />
        <span className="muted small m-hide">What Wheelhouse does on its own, and how</span>
      </header>
      <LargeTitle title="Settings" />
      {!data ? (
        <div className="view-empty">{error ? `Can't read the settings: ${error}` : ""}</div>
      ) : (
        <div className="set-body">
          <nav className="set-toc" aria-label="Sections">
            {navSections.map(([id, label]) => (
              <button key={id} className={`set-toc-item${here === id ? " on" : ""}`} onClick={() => jump(id)}>
                {label}
              </button>
            ))}
          </nav>
          <div className="set-scroll" ref={scroller}>
            <div className="set-col" ref={colRef}>
              <BrokenBanner
                schema={schema}
                data={data}
                onOpenHistory={(file) => setHistoryFile(file)}
                onOpenLua={(file) => setLuaFile(file)}
              />
              <Orders c={ctl!} />
              <Gates c={ctl!} />
              <Runtimes c={ctl!} />
              <WorkersSection initialWorker={normalizedSection === "workers" ? target : undefined} />
              <ProvidersSection initialProvider={normalizedSection === "providers" ? target : undefined} />
              <PoolsSection />
              <RegistrySection
                id="execution"
                title="Execution & fleet"
                lead="Worker capacity, agent accounts, priority aging, admission limits, stall timeouts, and publisher settings."
                c={ctl!}
                entries={executionEntries}
                lockReason={ctl!.sectionLock("execution")}
              />
              <Agents c={ctl!} extraEntries={agentExtraEntries} />
              <Repos c={ctl!} />
              <RegistrySection
                id="build"
                title="Build"
                lead="How Build polls issues, names branches, updates worktrees, and runs in its wall."
                c={ctl!}
                entries={buildEntries}
                lockReason={ctl!.sectionLock("build")}
              />
              <RegistrySection
                id="review"
                title="Review"
                lead="Polling, mid-round push handling, PATH, and writable cache folders for Review agents."
                c={ctl!}
                entries={reviewEntries}
                lockReason={ctl!.sectionLock("review")}
              />
              <Guides c={ctl!} extraEntries={guideExtraEntries} />
              <MemorySection c={ctl!} entries={memoryEntries} lockReason={ctl!.sectionLock("memory")} />
              <NotificationsSection c={ctl!} entries={notifyEntries} lockReason={ctl!.sectionLock("notifications")} />
              <CostsSection c={ctl!} entries={costEntries} lockReason={ctl!.sectionLock("costs")} />
              <SetupSection c={ctl!} entries={setupEntries} lockReason={ctl!.sectionLock("setup")} />
              <LuaAndFilesSection c={ctl!} entries={luaEntries} lockReason={ctl!.sectionLock("lua")} />
              <HubSection c={ctl!} entries={hubEntries} lockReason={ctl!.sectionLock("hub")} />
              {extraSections.map((sec) => {
                const id = `extra-${sec.toLowerCase().replace(/[^a-z0-9]+/g, "-")}`;
                const entries = unhandledSchemaEntries(schema, handledKeys, sec);
                return <RegistrySection key={sec} id={id} title={sec} c={ctl!} entries={entries} />;
              })}
            </div>
          </div>
        </div>
      )}
      {doc && ctl && (
        <DocEditor
          id={doc.id}
          fresh={doc.fresh}
          known={data?.docs.find((d) => d.id === doc.id)}
          onClose={() => setDoc(null)}
          onSaved={reloadAll}
        />
      )}
      {luaFile && (
        <LuaEditor
          file={luaFile}
          onClose={() => setLuaFile(null)}
          onSaved={reloadAll}
          onOpenHistory={(f) => setHistoryFile(f)}
        />
      )}
      {historyFile !== null && (
        <HistoryModal
          file={historyFile}
          onClose={() => setHistoryFile(null)}
          onRestored={reloadAll}
        />
      )}
    </div>
  );
}

// ---- small parts ----

function IconSync({ size = 13 }: { size?: number }) {
  return (
    <svg className="set-conflict-icon" width={size} height={size} viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <path d="M13.5 8a5.5 5.5 0 0 1-9.39 3.89M2.5 8a5.5 5.5 0 0 1 9.39-3.89" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
      <path d="M12.2 2.2v2.4H9.8M3.8 13.8v-2.4h2.4" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function LockNote({ reason }: { reason?: string | null }) {
  if (!reason) return null;
  return <div className="set-lock-note">{reason}</div>;
}

function BrokenBanner({
  schema,
  data,
  onOpenHistory,
  onOpenLua,
}: {
  schema: SettingsSchema | null;
  data: Settings;
  onOpenHistory: (file: string) => void;
  onOpenLua: (file: LuaFileName) => void;
}) {
  const fromSchema = brokenBanners(schema?.broken);
  const items =
    fromSchema.length > 0
      ? fromSchema
      : [
          data.set_error ? brokenBanner({ file: "settings.json", error: data.set_error }) : null,
          data.review.error ? brokenBanner({ file: "review.lua", error: data.review.error }) : null,
          data.build.error ? brokenBanner({ file: "build.lua", error: data.build.error }) : null,
        ].filter((b): b is NonNullable<typeof b> => b !== null);
  if (items.length === 0) return null;
  return (
    <>
      {items.map((item) => (
        <div key={item.file} className="set-broken" role="alert">
          <div className="set-broken-main">
            <div className="set-broken-head">{item.heading}</div>
            {item.detail && <div className="set-broken-detail">{item.detail}</div>}
          </div>
          <span className="set-inline-wrap set-broken-action">
            {(item.file === "review.lua" || item.file === "build.lua") && (
              <button className="btn btn-small" onClick={() => onOpenLua(item.file as LuaFileName)}>
                <IconCode size={12} /> Edit {item.file}
              </button>
            )}
            <button className="btn btn-small" onClick={() => onOpenHistory(item.file === "review.lua" || item.file === "build.lua" ? item.file : "settings.json")}>
              Open history
            </button>
          </span>
        </div>
      ))}
    </>
  );
}

function ConflictNotice({ conflict, busy, onKeep, onUse }: { conflict: FieldConflict; busy?: boolean; onKeep: () => void; onUse: () => void }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <div className="set-conflict" role="status">
      <span className="set-conflict-body" title={conflict.fullValue} onClick={() => setExpanded((v) => !v)}>
        <IconSync size={13} />
        <span className={`set-conflict-text${expanded ? " expanded" : ""}`}>{conflict.label}</span>
      </span>
      <span className="set-conflict-acts">
        <button className="btn btn-small" disabled={busy} onClick={onKeep}>
          Keep mine
        </button>
        <button className="btn btn-small" disabled={busy} onClick={onUse}>
          Use theirs
        </button>
      </span>
    </div>
  );
}

function HistoryModal({ file, onClose, onRestored }: { file: string; onClose: () => void; onRestored: () => void }) {
  const toast = useToast();
  const [entries, setEntries] = useState<HistoryEntry[] | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [preview, setPreview] = useState<string>("");
  const [err, setErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    fetchHistory(file).then(
      (list) => {
        setEntries(list);
        if (list.length > 0) setSelected(list[0].id);
      },
      (e: Error) => setErr(e.message),
    );
  }, [file]);

  useEffect(() => {
    if (!selected) {
      setPreview("");
      return;
    }
    readHistory(selected).then(
      (txt) => (setPreview(txt), setErr(null)),
      (e: Error) => setErr(e.message),
    );
  }, [selected]);

  const doRestore = () => {
    if (!selected || busy) return;
    setBusy(true);
    const base = entries?.find((e) => e.id === selected)?.target_hash;
    restoreHistory(selected, base).then(
      (r) => {
        setBusy(false);
        toast(`Restored ${r.file} from backup`);
        onRestored();
        onClose();
      },
      (e: Error) => (setBusy(false), setErr(e.message)),
    );
  };

  return (
    <Modal onClose={onClose} className="hist-modal">
      <div className="hist-head">
        <span className="hist-title">History · {file}</span>
        <button className="btn btn-small btn-ghost" onClick={onClose}>
          Close
        </button>
      </div>
      {entries === null && !err ? (
        <div className="hist-empty">Loading backups...</div>
      ) : entries && entries.length === 0 ? (
        <div className="hist-empty">No backups for {file} yet.</div>
      ) : (
        <div className="hist-body">
          <div className="hist-list">
            {(entries ?? []).map((e) => (
              <button key={e.id} className={`hist-item${selected === e.id ? " on" : ""}`} onClick={() => setSelected(e.id)}>
                <span>{e.at || e.id}</span>
                <span className="hist-item-meta">{e.bytes} bytes</span>
              </button>
            ))}
          </div>
          <pre className="hist-preview">{preview}</pre>
        </div>
      )}
      {err && <div className="set-err doc-err">{err}</div>}
      <div className="hist-foot">
        {file === "review.lua" || file === "build.lua" ? (
          <span className="muted small">Reaches outside the wall: copy backups from ~/.config/wheelhouse/.history/ yourself.</span>
        ) : (
          <>
            <span className="muted small">Restoring keeps the current file in .history first.</span>
            <button className="btn btn-small btn-primary" disabled={!selected || busy} onClick={doRestore}>
              {busy ? "Restoring..." : "Restore selected"}
            </button>
          </>
        )}
      </div>
    </Modal>
  );
}

function Section({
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
      <LockNote reason={lockReason} />
      {children}
    </section>
  );
}

function RegistrySection({
  id,
  title,
  lead,
  c,
  entries,
  lockReason,
}: {
  id: string;
  title: string;
  lead?: ReactNode;
  c: Ctl;
  entries: SchemaEntry[];
  lockReason?: string | null;
}) {
  if (entries.length === 0) return null;
  return (
    <Section id={id} title={title} lead={lead} lockReason={lockReason}>
      <RegistryRows
        c={c}
        entries={entries}
        labelFor={(e) => {
          if (e.key.startsWith("build.sources.linear.teams.")) {
            const team = e.key.slice("build.sources.linear.teams.".length);
            return `Linear team ${team}`;
          }
          return e.label;
        }}
      />
    </Section>
  );
}

function Err({ c, where }: { c: Ctl; where: string }) {
  const conflict = c.conflicts[where];
  const e = c.errs[where];
  return (
    <>
      {conflict && <ConflictNotice conflict={conflict} busy={c.busy === where} onKeep={() => c.keepMine(where)} onUse={() => c.clearConflict(where)} />}
      {e && <div className="set-err">{e}</div>}
    </>
  );
}

/** "Set here", quietly, and the way back to the Lua's. */
function Here({ c, paths, part, where, what }: { c: Ctl; paths: Path[]; part: "build" | "review"; where: string; what: string }) {
  if (!paths.some((p) => setHere(c.s.set, p))) return null;
  const lua = c.s[part].lua_exists ? `${part}.lua's` : "the default";
  const lock = paths.map((p) => c.lockFor(p.join("."))).find(Boolean) ?? null;
  return (
    <span className="set-here">
      Set here
      <span className="act-dot">·</span>
      <button
        className="set-link"
        disabled={c.busy === where || !!lock}
        onClick={() => c.change(where, mergePatches(...paths.filter((p) => setHere(c.s.set, p)).map((p) => patchAt(p, null))), `${what}: back to ${lua}`)}
        title={lock ?? `Take this out of settings.json, so ${part}.lua (or the default) decides`}
      >
        Use {lua}
      </button>
    </span>
  );
}

function Seg<T extends string>({
  value,
  options,
  onPick,
  disabled,
  lockReason,
  label,
}: {
  value: T;
  options: { key: T; label: string; title?: string; disabled?: boolean; note?: string }[];
  onPick: (v: T) => void;
  disabled?: boolean;
  lockReason?: string | null;
  label: string;
}) {
  const locked = !!lockReason;
  return (
    <span className={`seg seg-text set-seg${locked ? " is-disabled" : ""}`} role="radiogroup" aria-label={label} title={lockReason ?? undefined}>
      {options.map((o) => (
        <button
          key={o.key}
          role="radio"
          aria-checked={value === o.key}
          className={value === o.key ? "on" : ""}
          disabled={disabled || locked || o.disabled}
          title={lockReason ?? o.title}
          onClick={() => !(disabled || locked || o.disabled) && value !== o.key && onPick(o.key)}
        >
          {o.label}
          {o.note && <span className="rt-uninstalled">{o.note}</span>}
        </button>
      ))}
    </span>
  );
}

function Stepper({
  value,
  min,
  max,
  onSet,
  disabled,
  lockReason,
  label,
}: {
  value: number;
  min: number;
  max: number;
  onSet: (n: number) => void;
  disabled?: boolean;
  lockReason?: string | null;
  label: string;
}) {
  const locked = !!lockReason;
  return (
    <span className={`set-stepper${locked ? " is-disabled" : ""}`} role="group" aria-label={label} title={lockReason ?? undefined}>
      <button disabled={disabled || locked || value <= min} title={lockReason ?? undefined} onClick={() => onSet(value - 1)} aria-label={`Fewer ${label}`}>
        −
      </button>
      <span className="set-step-n">{value}</span>
      <button disabled={disabled || locked || value >= max} title={lockReason ?? undefined} onClick={() => onSet(value + 1)} aria-label={`More ${label}`}>
        +
      </button>
    </span>
  );
}

function Row({ label, children, note }: { label: string; children: ReactNode; note?: ReactNode }) {
  return (
    <div className="set-row">
      <span className="set-label">{label}</span>
      <div className="set-value">
        {children}
        {note}
      </div>
    </div>
  );
}

const agentOptions = AGENTS.map((a) => ({ key: a.key, label: a.label }));

// ---- standing orders ----

function Orders({ c }: { c: Ctl }) {
  const { s } = c;
  const groups = (["review", "build", "verify"] as const).map((p) => ({ p, orders: s.orders.filter((o) => o.protocol === p) })).filter((g) => g.orders.length);
  const rv = s.review.config;
  return (
    <Section
      id="orders"
      title="Standing orders"
      lead="What Wheelhouse does on its own, without asking first. They follow from the settings below; pause one to stop it starting anything new."
      lockReason={c.sectionLock("orders")}
    >
      {groups.length === 0 && <div className="set-empty">No standing orders yet. Add a repo under Repos to start using Build or Review.</div>}
      {groups.map(({ p, orders }) => {
        const on = orders.some((o) => o.on);
        const paused = orders.some((o) => o.paused);
        const state = !on ? "off" : paused ? "paused" : "on";
        const name = p === "review" ? "Review" : p === "build" ? "Build" : "Verify";
        const where = `orders.${p}`;
        return (
          <div key={p} className="set-order-group">
            <div className="set-order-head">
              <span className="set-order-icon">{p === "review" ? <IconPR size={14} /> : p === "build" ? <IconBuild size={14} /> : <IconShield size={14} />}</span>
              <span className="set-order-name">{name}</span>
              <span className={`rv-pill ${state === "on" ? "on" : state === "paused" ? "paused" : "off"}`}>{state === "on" ? "On" : state === "paused" ? "Paused" : "Off"}</span>
              <span className="spacer" />
              {p === "review" && !on && (
                <button className="btn btn-small" disabled={c.busy === where} onClick={() => c.act(where, "/api/review/settings", { enabled: true }, "Reviews are on, paused until you resume")}>
                  Turn on
                </button>
              )}
              {(p === "review" || p === "build") && on && (
                <button
                  className="btn btn-small"
                  disabled={c.busy === where}
                  onClick={() =>
                    c.act(
                      where,
                      p === "review" ? "/api/review/settings" : "/api/build/settings",
                      { paused: !paused },
                      paused ? (p === "review" ? "Reviews resumed" : "Builds resumed") : p === "review" ? "Reviews paused: no new rounds start" : "Builds paused: nothing new starts",
                    )
                  }
                >
                  {paused ? <IconPlay size={12} /> : <IconPause size={12} />} {paused ? "Resume" : "Pause"}
                </button>
              )}
            </div>
            {orders.map((o) => (
              <div key={o.text} className={`set-order${!o.on || o.paused ? " quiet" : ""}`}>
                <InlineMd text={o.text} />
              </div>
            ))}
            {p === "verify" && <div className="set-order-note">Change which checks run under Repos.</div>}
            {p === "review" && rv && (
              <div className="set-rows set-order-posting">
                <Row label="Posting" note={<span className="set-order-note">For one repo, under Repos.</span>}>
                  <Posting c={c} />
                </Row>
              </div>
            )}
            <Err c={c} where={where} />
          </div>
        );
      })}
    </Section>
  );
}

// ---- gates ----

function Gates({ c }: { c: Ctl }) {
  const b = c.s.build.config;
  if (!b) return null;
  return (
    <Section id="gates" title="Gates" lead="Where a Build stops to ask you, and what it does on its own when it doesn't." lockReason={c.sectionLock("gates")}>
      <div className="set-rows">
        {b.gates.map((g) => {
          const where = `gates.${g.key}`;
          const path = ["build", "gates", g.key];
          return (
            <div key={g.key} className="set-row set-gate">
              <span className="set-label">{g.label}</span>
              <div className="set-value">
                <Seg
                  label={g.label}
                  value={g.value === "auto" ? "auto" : "ask"}
                  disabled={c.busy === where}
                  lockReason={c.lockFor(`build.gates.${g.key}`)}
                  options={[
                    { key: "ask", label: "Ask", title: g.ask },
                    { key: "auto", label: "Auto", title: g.auto },
                  ]}
                  onPick={(v) => c.change(where, patchAt(path, v), `${g.label}: ${v === "ask" ? g.ask : g.auto}`)}
                />
                <span className="set-sentence">{g.value === "auto" ? g.auto : g.ask}</span>
                <Here c={c} paths={[path]} part="build" where={where} what={g.label} />
                <Err c={c} where={where} />
              </div>
            </div>
          );
        })}
      </div>
    </Section>
  );
}

// ---- runtime ----

function Runtimes({ c }: { c: Ctl }) {
  const rt = c.s.runtime;
  if (!rt) return null;
  const runtimes = orderRuntimes(rt.runtimes);
  const state = (r: (typeof runtimes)[number]) =>
    r.connected
      ? `Following, ${r.agents} agent${r.agents === 1 ? "" : "s"}`
      : !r.installed
        ? "Not installed"
        : `${r.error?.trim() || "Connecting"}${r.agents > 0 ? ` · ${r.agents} agent${r.agents === 1 ? "" : "s"}` : ""}`;
  return (
    <Section id="runtimes" title="Runtime" lead="The terminal agents run in. Wheelhouse follows Rex and opens the agents it starts there.">
      <div className="set-rows">
        {runtimes.map((r) => (
          <Row key={r.name} label={r.title}>
            <span className={`set-sentence${r.installed && !r.connected ? " rt-state-warn" : ""}`}>{state(r)}</span>
          </Row>
        ))}
      </div>
    </Section>
  );
}

// ---- agents ----

function Agents({ c, extraEntries }: { c: Ctl; extraEntries: SchemaEntry[] }) {
  const b = c.s.build.config;
  const r = c.s.review.config;
  const [revErr, setRevErr] = useState<string | null>(null);
  if (!b && !r && extraEntries.length === 0) return null;
  const pre = b?.prereview ?? [];
  const togglePre = (a: string) => {
    const next = AGENTS.map((x) => x.key).filter((k) => (k === a ? !pre.includes(k) : pre.includes(k)));
    c.change("agents.prereview", patchAt(["build", "prereview", "reviewers"], next), next.length ? `Pre-review: ${next.map(agentLabel).join(" and ")}` : "No pre-review: the PR opens without a blind review first");
  };

  const reviewAgents = r?.reviewers.map((x) => x.agent) ?? [];
  const toggleReviewer = (a: string) => {
    const has = reviewAgents.includes(a);
    const next = has ? reviewAgents.filter((k) => k !== a) : [...reviewAgents, a];
    if (next.length === 0) {
      setRevErr("Keep at least one reviewer.");
      return;
    }
    setRevErr(null);
    c.change("agents.reviewers", patchAt(["review", "reviewers"], next), `Reviewers: ${next.map(agentLabel).join(" and ")}`);
  };

  const effortEntries = extraEntries.filter((e) => e.type.kind === "effort_rule");
  const agentCfgEntries = extraEntries.filter((e) => e.type.kind === "agent_cfg");
  const otherAgentEntries = extraEntries.filter((e) => e.type.kind !== "effort_rule" && e.type.kind !== "agent_cfg");

  return (
    <Section id="agents" title="Agents" lead="Who does the work, who checks it, their effort rules, and per-agent command overrides." lockReason={c.sectionLock("agents")}>
      {b && (
        <div className="set-group">
          <div className="set-sub">
            <IconBuild size={13} /> Build
          </div>
          <div className="set-rows">
            <Row label="Builder">
              <Seg label="Builder" value={b.builder} options={agentOptions} disabled={c.busy === "agents.builder"} lockReason={c.lockFor("build.builder")} onPick={(v) => c.change("agents.builder", rolePatch("build", "builder", v), `${agentLabel(v)} builds from now on`)} />
              <span className="set-sentence">Plans the work, builds it, and addresses review.</span>
              <Here c={c} paths={[["build", "builder"]]} part="build" where="agents.builder" what="Builder" />
              <Err c={c} where="agents.builder" />
            </Row>
            <Row label="Checker">
              <Seg label="Checker" value={b.checker} options={agentOptions} disabled={c.busy === "agents.checker"} lockReason={c.lockFor("build.checker")} onPick={(v) => c.change("agents.checker", rolePatch("build", "checker", v), `${agentLabel(v)} checks Builds from now on`)} />
              <span className="set-sentence">A fresh session that holds the work to the intent and the plan.</span>
              <Here c={c} paths={[["build", "checker"]]} part="build" where="agents.checker" what="Checker" />
              <Err c={c} where="agents.checker" />
            </Row>
            <Row label="Pre-review">
              {(() => {
                const preLock = c.lockFor("build.prereview.reviewers");
                return (
                  <span className="set-chips" role="group" aria-label="Pre-review" title={preLock ?? undefined}>
                    {AGENTS.map((a) => (
                      <button key={a.key} className={`set-chip${pre.includes(a.key) ? " on" : ""}`} aria-pressed={pre.includes(a.key)} disabled={c.busy === "agents.prereview" || !!preLock} title={preLock ?? undefined} onClick={() => togglePre(a.key)}>
                        {a.label}
                      </button>
                    ))}
                  </span>
                );
              })()}
              <span className="set-sentence">{pre.length ? `${pre.map(agentLabel).join(" and ")} review${pre.length === 1 ? "s" : ""} the branch blind before the PR opens. Nothing is posted.` : "None: the PR opens without a blind review first."}</span>
              <Here c={c} paths={[["build", "prereview", "reviewers"]]} part="build" where="agents.prereview" what="Pre-review" />
              <Err c={c} where="agents.prereview" />
            </Row>
            {(pre.length > 0 || setHere(c.s.set, ["build", "prereview", "loops"])) && (
              <Row label="Pre-review rounds">
                <Stepper label="pre-review rounds" value={b.prereview_loops} min={0} max={5} disabled={c.busy === "agents.prereview_loops"} lockReason={c.lockFor("build.prereview.loops")} onSet={(n) => c.change("agents.prereview_loops", patchAt(["build", "prereview", "loops"], n), `Pre-review: up to ${n} round${n === 1 ? "" : "s"}`)} />
                <span className="set-sentence">Rounds of blind review, and fixes, before the PR opens.</span>
                <Here c={c} paths={[["build", "prereview", "loops"]]} part="build" where="agents.prereview_loops" what="Pre-review rounds" />
                <Err c={c} where="agents.prereview_loops" />
              </Row>
            )}
            <Row label="Fix rounds">
              <Stepper label="fix rounds" value={b.fix_loops} min={0} max={10} disabled={c.busy === "agents.fix_loops"} lockReason={c.lockFor("build.fix_loops")} onSet={(n) => c.change("agents.fix_loops", patchAt(["build", "fix_loops"], n), `Up to ${n} fix round${n === 1 ? "" : "s"}`)} />
              <span className="set-sentence">
                {b.fix_loops ? `Up to ${b.fix_loops} time${b.fix_loops === 1 ? "" : "s"}, the checker's findings go back to the builder before you're asked.` : "The checker's findings come to you, not back to the builder."}
              </span>
              <Here c={c} paths={[["build", "fix_loops"]]} part="build" where="agents.fix_loops" what="Fix rounds" />
              <Err c={c} where="agents.fix_loops" />
            </Row>
            <Row label="At once">
              <Stepper label="Builds at once" value={b.max_tasks} min={1} max={10} disabled={c.busy === "agents.max_tasks"} lockReason={c.lockFor("build.max_tasks")} onSet={(n) => c.change("agents.max_tasks", patchAt(["build", "max_tasks"], n), `Up to ${n} Build${n === 1 ? "" : "s"} at once`)} />
              <span className="set-sentence">Builds that run at the same time; the rest wait their turn.</span>
              <Here c={c} paths={[["build", "max_tasks"]]} part="build" where="agents.max_tasks" what="Builds at once" />
              <Err c={c} where="agents.max_tasks" />
            </Row>
            <Row label="The PR">
              <Seg
                label="The PR"
                value={b.pr.draft ? "draft" : "ready"}
                disabled={c.busy === "agents.draft"}
                lockReason={c.lockFor("build.pr.draft")}
                options={[
                  { key: "draft", label: "Draft" },
                  { key: "ready", label: "Ready" },
                ]}
                onPick={(v) => c.change("agents.draft", patchAt(["build", "pr", "draft"], v === "draft"), v === "draft" ? "PRs open as drafts" : "PRs open ready for review")}
              />
              <span className="set-sentence">{b.pr.draft ? "Opens as a draft, for you to mark ready." : "Opens ready for review."}</span>
              <Here c={c} paths={[["build", "pr", "draft"]]} part="build" where="agents.draft" what="The PR" />
              <Err c={c} where="agents.draft" />
            </Row>
          </div>
        </div>
      )}
      {r && (
        <div className="set-group">
          <div className="set-sub">
            <IconPR size={13} /> Review
          </div>
          <div className="set-rows">
            <Row label="Reviewers">
              {(() => {
                const revLock = c.lockFor("review.reviewers");
                return (
                  <span className="set-chips" role="group" aria-label="Reviewers" title={revLock ?? undefined}>
                    {AGENTS.map((a) => (
                      <button
                        key={a.key}
                        className={`set-chip${reviewAgents.includes(a.key) ? " on" : ""}`}
                        aria-pressed={reviewAgents.includes(a.key)}
                        disabled={c.busy === "agents.reviewers" || !!revLock}
                        title={revLock ?? undefined}
                        onClick={() => toggleReviewer(a.key)}
                      >
                        {a.label}
                      </button>
                    ))}
                  </span>
                );
              })()}
              <span className="set-sentence">Each reviews blind, in its own worktree. Pick 1 to 4 agents.</span>
              {revErr && <div className="set-err">{revErr}</div>}
              <Here c={c} paths={[["review", "reviewers"]]} part="review" where="agents.reviewers" what="Reviewers" />
              <Err c={c} where="agents.reviewers" />
            </Row>
            <Row label="Checker">
              <Seg label="Review's checker" value={r.checker} options={agentOptions} disabled={c.busy === "agents.rchecker"} lockReason={c.lockFor("review.checker")} onPick={(v) => c.change("agents.rchecker", rolePatch("review", "checker", v), `${agentLabel(v)} checks reviews from now on`)} />
              <span className="set-sentence">Merges the drafts into one review, checks every finding, and rates the merge risk.</span>
              <Here c={c} paths={[["review", "checker"]]} part="review" where="agents.rchecker" what="Review's checker" />
              <Err c={c} where="agents.rchecker" />
            </Row>
            <Row label="At once">
              <Stepper label="review rounds at once" value={r.max_rounds} min={1} max={10} disabled={c.busy === "agents.max_rounds"} lockReason={c.lockFor("review.max_rounds")} onSet={(n) => c.change("agents.max_rounds", patchAt(["review", "max_rounds"], n), `Up to ${n} review round${n === 1 ? "" : "s"} at once`)} />
              <span className="set-sentence">Review rounds that run at the same time.</span>
              <Here c={c} paths={[["review", "max_rounds"]]} part="review" where="agents.max_rounds" what="Review rounds at once" />
              <Err c={c} where="agents.max_rounds" />
            </Row>
          </div>
        </div>
      )}
      {effortEntries.length > 0 && (
        <div className="set-group">
          <div className="set-sub">Effort rules</div>
          <RegistryRows c={c} entries={effortEntries} />
        </div>
      )}
      {agentCfgEntries.length > 0 && (
        <div className="set-group">
          <div className="set-sub">Agent commands</div>
          <RegistryRows
            c={c}
            entries={agentCfgEntries}
            labelFor={(e) => {
              const parts = e.key.split(".");
              const scope = parts[0] === "build" ? "Build" : "Review";
              const ag = agentLabel(parts[2] ?? "");
              return `${scope}: ${ag}`;
            }}
          />
        </div>
      )}
      {otherAgentEntries.length > 0 && (
        <div className="set-group">
          <div className="set-sub">More agent settings</div>
          <RegistryRows c={c} entries={otherAgentEntries} />
        </div>
      )}
    </Section>
  );
}

// ---- posting ----

type PostKey = "same" | "ask" | "auto" | "rule";

function Posting({ c, slug }: { c: Ctl; slug?: string }) {
  const r = c.s.review.config;
  const [draft, setDraft] = useState<WhenDraft | null>(null);
  const [ruleBase, setRuleBase] = useState<Record<string, unknown> | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  if (!r) return null;
  const own = slug ? (r.repos[slug]?.post ?? null) : r.post_rule;
  const path: Path = slug ? ["review", "repos", slug, "post"] : ["review", "post"];
  const key = path.join(".");
  const where = slug ? `repo.${slug}.post` : "review.post";
  const value: PostKey = draft ? "rule" : !own ? "same" : own.mode;
  const inRepo = (s: string) => (slug ? `In ${slug}, ${s.charAt(0).toLowerCase()}${s.slice(1)}` : s);
  const save = (v: unknown, done: string | ((s: Settings) => string), expectOverride?: Record<string, unknown>) =>
    c.change(where, patchAt(path, v), done, expectOverride).then((s) => s && (setDraft(null), setRuleBase(null), setProblem(null)));
  const pick = (k: PostKey) => {
    setProblem(null);
    if (k === "rule") {
      setRuleBase(captureExpect(c.schema, [key], null));
      return setDraft(whenDraft(own?.mode === "rule" ? own.auto : null));
    }
    setDraft(null);
    setRuleBase(null);
    if (k === "same") return save(null, (s) => (s.review.config?.repos[slug!]?.post ? `review.lua sets ${slug}'s posting: change it there` : `${slug} posts as every repo does`));
    save(k, inRepo(k === "auto" ? "The checker posts each review" : "You post each review"));
  };
  const saveRule = () => {
    if (!draft || !canSaveDraft(c.conflicts[where])) return;
    const v = whenValue(draft);
    if ("error" in v) return setProblem(v.error);
    save(v.value, inRepo("A checked review posts itself when your rule holds"), ruleBase ?? undefined);
  };
  const options: { key: PostKey; label: string; title: string }[] = [
    ...(slug ? [{ key: "same" as const, label: "Same as all", title: "As Standing orders -> Posting says, for every repo" }] : []),
    { key: "ask", label: "Ask", title: "You post each checked review, or dismiss it" },
    { key: "auto", label: "Auto", title: "The checker posts each review" },
    { key: "rule", label: "When...", title: "It posts itself when every condition holds; otherwise it waits for you" },
  ];
  const sentence = own?.fn
    ? `\`${own.fn}\` in review.lua decides, for each checked review. Pick Ask, Auto or When... to set it here instead.`
    : own
      ? `A checked review ${own.text}.`
      : `As every repo: a checked review ${r.post_rule.text}.`;
  const lock = c.lockFor(path.join("."));
  return (
    <>
      <Seg label={slug ? `${slug}'s posting` : "Review's posting"} value={value} options={options} disabled={c.busy === where} lockReason={lock} onPick={pick} />
      {!draft && <span className="set-sentence">{sentence}</span>}
      {!draft && own?.mode === "rule" && own.auto && (
        <button className="set-link" disabled={!!lock} title={lock ?? undefined} onClick={() => pick("rule")}>
          Edit the rule
        </button>
      )}
      {!slug && r.post_override && (
        <div className="set-note">
          <code>wh review post-mode {r.post_override}</code> is on: every repo {r.post_override === "auto" ? "posts itself" : "waits for you"} until you change posting here.{" "}
          <button className="set-link" disabled={c.busy === where} onClick={() => c.act(where, "/api/review/settings", { post: "config" }, "Posting follows these settings again")}>
            Follow these settings
          </button>
        </div>
      )}
      {draft && (
        <div className="set-check-edit">
          <div className="set-check-fields">
            <div className="set-field">
              <span>Verdict</span>
              <Seg
                label="Verdict"
                value={draft.approve ? "approve" : "any"}
                options={[
                  { key: "approve", label: "Approves", title: "A review that requests changes waits for you" },
                  { key: "any", label: "Any" },
                ]}
                onPick={(v) => (setDraft({ ...draft, approve: v === "approve" }), setProblem(null))}
              />
            </div>
            <div className="set-field">
              <span>Merge risk</span>
              <Seg
                label="Merge risk"
                value={draft.risk || "any"}
                options={[
                  { key: "low", label: "Low" },
                  { key: "medium", label: "Medium or lower" },
                  { key: "any", label: "Any" },
                ]}
                onPick={(v) => (setDraft({ ...draft, risk: v === "any" ? "" : v }), setProblem(null))}
              />
            </div>
            <label className="set-field">
              <span>At most, lines</span>
              <input className="set-input set-num" inputMode="numeric" value={draft.maxLines} placeholder="any" onChange={(e) => (setDraft({ ...draft, maxLines: e.target.value.replace(/[^0-9]/g, "") }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && saveRule()} />
            </label>
          </div>
          <div className="set-check-fields">
            <label className="set-field set-field-grow">
              <span>By one of</span>
              <input className="set-input" value={draft.authors} placeholder="anyone" onChange={(e) => (setDraft({ ...draft, authors: e.target.value }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && saveRule()} />
            </label>
            <label className="set-field set-field-grow">
              <span>Labeled one of</span>
              <input className="set-input" value={draft.labels} placeholder="any labels" onChange={(e) => (setDraft({ ...draft, labels: e.target.value }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && saveRule()} />
            </label>
            <label className="set-field set-field-grow">
              <span>Not touching</span>
              <input className="set-input mono-s" value={draft.notTouching} placeholder="db/migrations/, auth/" onChange={(e) => (setDraft({ ...draft, notTouching: e.target.value }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && saveRule()} />
            </label>
          </div>
          <div className="set-actions">
            <span className="set-sentence">It posts itself only when every condition holds. Otherwise it waits for you, and says why.</span>
            <span className="spacer" />
            <button className="btn btn-small btn-ghost" onClick={() => (setDraft(null), setRuleBase(null), setProblem(null))}>
              Cancel
            </button>
            <button className="btn btn-small btn-primary" disabled={c.busy === where || !!lock || !!c.conflicts[where]} title={lock ?? undefined} onClick={saveRule}>
              Save
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      )}
      <Here c={c} paths={[path]} part="review" where={where} what={slug ? `${slug}'s posting` : "Posting"} />
      <Err c={c} where={where} />
    </>
  );
}

// ---- repos ----

function Repos({ c }: { c: Ctl }) {
  const slugs = repoSlugs(c.s);
  const [adding, setAdding] = useState(false);
  const [slug, setSlug] = useState("");
  const [checkout, setCheckout] = useState("");
  const [scope, setScope] = useState<"both" | "review" | "build">("both");
  const [problem, setProblem] = useState<string | null>(null);
  const lock = c.sectionLock("repos");
  const where = "repos.add";

  const addRepo = () => {
    const p = repoSlugProblem(slug, checkout, slugs);
    if (p) return setProblem(p);
    const s = slug.trim();
    const ch = checkout.trim();
    const patches: Record<string, unknown>[] = [];
    if (scope === "both" || scope === "review") patches.push(patchAt(["review", "repos", s, "checkout"], ch));
    if (scope === "both" || scope === "build") patches.push(patchAt(["build", "repos", s, "checkout"], ch));
    c.change(where, mergePatches(...patches), `Added ${s}`).then((ok) => {
      if (ok) {
        setAdding(false);
        setSlug("");
        setCheckout("");
        setProblem(null);
      }
    });
  };

  return (
    <Section
      id="repos"
      title="Repos"
      lead="Each repo's rules for agents, its branch, its plan, checks, posting, effort, and guides."
      lockReason={lock}
      action={
        !adding && (
          <button className="btn btn-small" disabled={!!lock} title={lock ?? undefined} onClick={() => (setAdding(true), setProblem(null))}>
            <IconPlus size={12} /> Add a repo
          </button>
        )
      }
    >
      {adding && (
        <div className="set-check-edit set-repo-add">
          <div className="set-check-fields">
            <label className="set-field">
              <span>Repository (owner/name)</span>
              <input
                className="set-input mono-s"
                autoFocus
                value={slug}
                placeholder="acme/api"
                onChange={(e) => (setSlug(e.target.value), setProblem(null))}
                onKeyDown={(e) => e.key === "Enter" && addRepo()}
              />
            </label>
            <label className="set-field set-field-grow">
              <span>Local git checkout</span>
              <input
                className="set-input mono-s"
                value={checkout}
                placeholder="~/code/api"
                onChange={(e) => (setCheckout(e.target.value), setProblem(null))}
                onKeyDown={(e) => e.key === "Enter" && addRepo()}
              />
            </label>
          </div>
          <div className="set-actions">
            <Seg
              label="Enable repo for"
              value={scope}
              options={[
                { key: "both", label: "Review & Build" },
                { key: "review", label: "Review only" },
                { key: "build", label: "Build only" },
              ]}
              onPick={setScope}
            />
            <span className="spacer" />
            <button className="btn btn-small btn-ghost" onClick={() => (setAdding(false), setProblem(null))}>
              Cancel
            </button>
            <button className="btn btn-small btn-primary" disabled={c.busy === where || !!lock} onClick={addRepo}>
              {c.busy === where ? "Adding..." : "Add repo"}
            </button>
          </div>
          {problem && <div className="set-err">{problem}</div>}
          <Err c={c} where={where} />
        </div>
      )}
      {slugs.length === 0 && !adding && (
        <div className="set-empty">No repos yet. Click Add a repo above to configure a local git checkout.</div>
      )}
      {slugs.map((s) => (
        <RepoCard key={s} c={c} slug={s} />
      ))}
    </Section>
  );
}

function RepoCard({ c, slug }: { c: Ctl; slug: string }) {
  const b = c.s.build.config?.repos[slug];
  const r = c.s.review.config?.repos[slug];
  const checkout = b?.checkout ?? r?.checkout ?? "";
  const notesNow = b?.notes ?? r?.notes ?? "";
  const baseNow = b?.base ?? "";
  const [notes, setNotes] = useState<string | null>(null);
  const [notesBase, setNotesBase] = useState<Record<string, unknown> | null>(null);
  const [base, setBase] = useState<string | null>(null);
  const [baseBase, setBaseBase] = useState<Record<string, unknown> | null>(null);
  const [notesConflict, setNotesConflict] = useState<FieldConflict | null>(null);
  const [baseConflict, setBaseConflict] = useState<FieldConflict | null>(null);
  const [confirmRemove, setConfirmRemove] = useState(false);
  const prevNotesNow = useRef(notesNow);
  const prevBaseNow = useRef(baseNow);
  const notesPaths: Path[] = [...(b ? [["build", "repos", slug, "notes"]] : []), ...(r ? [["review", "repos", slug, "notes"]] : [])];
  const notesKeys = notesPaths.map((p) => p.join("."));
  const baseKey = `build.repos.${slug}.base`;
  const w = (k: string) => `repo.${slug}.${k}`;

  useEffect(() => {
    if (notesNow !== prevNotesNow.current) {
      prevNotesNow.current = notesNow;
      if (notes !== null && notes !== notesNow) {
        setNotesConflict(fieldConflictOnLiveUpdate(notesKeys, new Set(notesKeys), notes, notesNow));
      } else if (notes === null) {
        setNotesConflict(null);
      }
    }
  }, [notesNow, notes, slug]);

  useEffect(() => {
    if (baseNow !== prevBaseNow.current) {
      prevBaseNow.current = baseNow;
      if (base !== null && base.trim() !== baseNow) {
        setBaseConflict(fieldConflictOnLiveUpdate([baseKey], new Set([baseKey]), base, baseNow));
      } else if (base === null) {
        setBaseConflict(null);
      }
    }
  }, [baseNow, base, slug]);

  const activeNotesConflict = notesConflict ?? c.conflicts[w("notes")] ?? null;
  const activeBaseConflict = baseConflict ?? c.conflicts[w("base")] ?? null;

  const saveNotes = (keepOverride?: Record<string, unknown>) => {
    if (notes === null) return;
    if (!canSaveDraft(activeNotesConflict, keepOverride !== undefined)) return;
    c.change(w("notes"), mergePatches(...notesPaths.map((p) => patchAt(p, notes))), `Saved ${slug}'s notes: agents there read them from now on`, keepOverride ?? notesBase ?? undefined).then((s) => {
      if (s) {
        setNotes(null);
        setNotesBase(null);
        setNotesConflict(null);
      }
    });
  };
  const saveBase = (keepOverride?: Record<string, unknown>) => {
    if (base === null) return;
    if (!canSaveDraft(activeBaseConflict, keepOverride !== undefined)) return;
    const v = base.trim();
    c.change(w("base"), patchAt(["build", "repos", slug, "base"], v || null), v ? `${slug}'s Builds branch from ${v}` : `${slug}'s Builds branch from its default branch`, keepOverride ?? baseBase ?? undefined).then((s) => {
      if (s) {
        setBase(null);
        setBaseBase(null);
        setBaseConflict(null);
      }
    });
  };

  const removeRepo = () => {
    const patches: Record<string, unknown>[] = [];
    if (r) {
      // `false` hides a repo defined in review.lua; `null` deletes one that only lives in settings.json.
      const val = c.s.review.lua_exists ? false : null;
      patches.push(patchAt(["review", "repos", slug], val));
    }
    if (b) {
      const val = c.s.build.lua_exists || c.s.review.lua_exists ? false : null;
      patches.push(patchAt(["build", "repos", slug], val));
    }
    if (patches.length === 0) return;
    c.change(w("remove"), mergePatches(...patches), `Removed ${slug}`).then((ok) => {
      if (ok) setConfirmRemove(false);
    });
  };

  const notesLock = notesKeys.map((k) => c.lockFor(k)).find(Boolean) ?? null;
  const baseLock = c.lockFor(baseKey);
  const removeLock = c.sectionLock("repos");
  const plan = b?.plan ?? "full";

  const onPushEntry = schemaEntry(c.schema, `review.repos.${slug}.on_push`);
  const effortReviewEntry = schemaEntry(c.schema, `review.repos.${slug}.effort.review`);
  const effortCheckEntry = schemaEntry(c.schema, `review.repos.${slug}.effort.check`);
  const extraGuideEntries = [
    schemaEntry(c.schema, `review.repos.${slug}.guides.style`),
    schemaEntry(c.schema, `review.repos.${slug}.guides.merge_risk`),
    schemaEntry(c.schema, `review.repos.${slug}.guides.check`),
  ].filter((e): e is SchemaEntry => e !== null);

  // Placement schema entries (structured pickers & chips rendered inside RepoCard).
  const bPlacementEntry = schemaEntry(c.schema, `build.repos.${slug}.placement`);
  const bPrereviewPlacementEntry = schemaEntry(c.schema, `build.repos.${slug}.prereview_placement`);
  const bBuilderPlacementEntry = schemaEntry(c.schema, `build.repos.${slug}.builder_placement`);
  const bCheckerPlacementEntry = schemaEntry(c.schema, `build.repos.${slug}.checker_placement`);
  const bAutoPoolsEntry = schemaEntry(c.schema, `build.repos.${slug}.auto_pools`);
  const bRequiresEntry = schemaEntry(c.schema, `build.repos.${slug}.requires`);

  const rPlacementEntry = schemaEntry(c.schema, `review.repos.${slug}.placement`);
  const rReviewerPlacementEntry = schemaEntry(c.schema, `review.repos.${slug}.reviewer_placement`);
  const rCheckerPlacementEntry = schemaEntry(c.schema, `review.repos.${slug}.checker_placement`);
  const rAutoPoolsEntry = schemaEntry(c.schema, `review.repos.${slug}.auto_pools`);
  const rRequiresEntry = schemaEntry(c.schema, `review.repos.${slug}.requires`);

  // Any future per-repo key added to REGISTRY renders automatically inside this RepoCard.
  const knownRepoKeys = new Set([
    `build.repos.${slug}.checkout`,
    `build.repos.${slug}.notes`,
    `build.repos.${slug}.base`,
    `build.repos.${slug}.plan`,
    `build.repos.${slug}.checks`,
    `build.repos.${slug}.placement`,
    `build.repos.${slug}.prereview_placement`,
    `build.repos.${slug}.builder_placement`,
    `build.repos.${slug}.checker_placement`,
    `build.repos.${slug}.auto_pools`,
    `build.repos.${slug}.requires`,
    `review.repos.${slug}.checkout`,
    `review.repos.${slug}.notes`,
    `review.repos.${slug}.post`,
    `review.repos.${slug}.on_push`,
    `review.repos.${slug}.placement`,
    `review.repos.${slug}.reviewer_placement`,
    `review.repos.${slug}.checker_placement`,
    `review.repos.${slug}.auto_pools`,
    `review.repos.${slug}.requires`,
    `review.repos.${slug}.effort.review`,
    `review.repos.${slug}.effort.check`,
    `review.repos.${slug}.guides.review`,
    `review.repos.${slug}.guides.style`,
    `review.repos.${slug}.guides.merge_risk`,
    `review.repos.${slug}.guides.check`,
  ]);
  const extraRepoEntries = concreteSchemaEntries(c.schema).filter(
    (e) => (e.key.startsWith(`build.repos.${slug}.`) || e.key.startsWith(`review.repos.${slug}.`)) && !knownRepoKeys.has(e.key),
  );

  return (
    <div className="set-repo">
      <div className="set-repo-head">
        <span className="set-repo-name">{slug}</span>
        <span className="mono-s muted set-repo-path" title="Its checkout, where worktrees come from">
          {checkout}
        </span>
        <span className="spacer" />
        {confirmRemove ? (
          <span className="set-inline-wrap">
            <span className="muted small">Remove {slug}?</span>
            <button className="btn btn-small btn-ghost" onClick={() => setConfirmRemove(false)}>
              Cancel
            </button>
            <button className="btn btn-small" disabled={c.busy === w("remove") || !!removeLock} onClick={removeRepo}>
              {c.busy === w("remove") ? "Removing..." : "Remove"}
            </button>
          </span>
        ) : (
          <button className="set-link" disabled={!!removeLock} title={removeLock ?? `Remove ${slug}`} onClick={() => setConfirmRemove(true)}>
            Remove
          </button>
        )}
      </div>
      <Err c={c} where={w("remove")} />
      <div className="set-rows">
        <Row label="Notes for agents">
          <textarea
            className="set-textarea"
            value={notes ?? notesNow}
            rows={Math.min(14, Math.max(3, (notes ?? notesNow).split("\n").length + 1))}
            disabled={!!notesLock}
            title={notesLock ?? undefined}
            placeholder={"Rules agents in this repo follow, such as:\n- Run `just check` before you commit.\n- Don't touch the generated client in src/gen."}
            onChange={(e) => {
              if (notes === null) setNotesBase(captureExpect(c.schema, notesKeys, notesNow));
              setNotes(e.target.value);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) return (e.preventDefault(), saveNotes());
              if (e.key === "Escape") return (e.preventDefault(), setNotes(null), setNotesBase(null), setNotesConflict(null), c.clearConflict(w("notes")));
              markdownKeys(e);
            }}
          />
          <div className="set-actions">
            <span className="set-sentence">{r && b ? "Builders, checkers and reviewers here read these first." : b ? "Builders and checkers here read these first." : "Reviewers here read these first."}</span>
            <span className="spacer" />
            {notes !== null && notes !== notesNow && (
              <>
                <button className="btn btn-small btn-ghost" onClick={() => (setNotes(null), setNotesBase(null), setNotesConflict(null), c.clearConflict(w("notes")))}>
                  Cancel
                </button>
                <button className="btn btn-small btn-primary" disabled={c.busy === w("notes") || !!notesLock || !!activeNotesConflict} title={notesLock ?? undefined} onClick={() => saveNotes()}>
                  Save <Kbd>⌘↩</Kbd>
                </button>
              </>
            )}
          </div>
          {activeNotesConflict && (
            <ConflictNotice
              conflict={activeNotesConflict}
              busy={c.busy === w("notes")}
              onKeep={() => {
                const exp: Record<string, unknown> = {};
                notesKeys.forEach((k) => (exp[k] = activeNotesConflict.key === k ? activeNotesConflict.now : notesNow));
                saveNotes(exp);
              }}
              onUse={() => (setNotes(null), setNotesBase(null), setNotesConflict(null), c.clearConflict(w("notes")))}
            />
          )}
          <Here c={c} paths={notesPaths} part={b ? "build" : "review"} where={w("notes")} what={`${slug}'s notes`} />
          {c.errs[w("notes")] && <div className="set-err">{c.errs[w("notes")]}</div>}
        </Row>
        {b && (
          <Row label="Base branch">
            <span className="set-inline">
              <input
                className="set-input mono-s"
                value={base ?? baseNow}
                disabled={!!baseLock}
                title={baseLock ?? undefined}
                placeholder="The default branch"
                onChange={(e) => {
                  if (base === null) setBaseBase(captureExpect(c.schema, [baseKey], baseNow || null));
                  setBase(e.target.value);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") (e.preventDefault(), saveBase());
                  if (e.key === "Escape") (e.preventDefault(), setBase(null), setBaseBase(null), setBaseConflict(null), c.clearConflict(w("base")));
                }}
              />
              {base !== null && base.trim() !== baseNow && (
                <button className="btn btn-small btn-primary" disabled={c.busy === w("base") || !!baseLock || !!activeBaseConflict} title={baseLock ?? undefined} onClick={() => saveBase()}>
                  Save
                </button>
              )}
            </span>
            {activeBaseConflict && (
              <ConflictNotice
                conflict={activeBaseConflict}
                busy={c.busy === w("base")}
                onKeep={() => {
                  const val = activeBaseConflict.key === baseKey ? activeBaseConflict.now : (schemaValue(c.schema, baseKey) ?? (baseNow || null));
                  saveBase({ [baseKey]: val });
                }}
                onUse={() => (setBase(null), setBaseBase(null), setBaseConflict(null), c.clearConflict(w("base")))}
              />
            )}
            <span className="set-sentence">Builds branch from it, and their PRs go into it.</span>
            <Here c={c} paths={[["build", "repos", slug, "base"]]} part="build" where={w("base")} what={`${slug}'s base branch`} />
            {c.errs[w("base")] && <div className="set-err">{c.errs[w("base")]}</div>}
          </Row>
        )}
        {b && (
          <Row label="Plan on the PR">
            <Seg
              label="Plan on the PR"
              value={plan as "full" | "summary" | "off"}
              disabled={c.busy === w("plan")}
              lockReason={c.lockFor(`build.repos.${slug}.plan`)}
              options={PLAN_MODES.map((m) => ({ key: m.key, label: m.label, title: m.text }))}
              onPick={(v) => c.change(w("plan"), patchAt(["build", "repos", slug, "plan"], planValue(v)), `${slug}: ${PLAN_MODES.find((m) => m.key === v)!.text}`)}
            />
            <span className="set-sentence">{PLAN_MODES.find((m) => m.key === plan)?.text}</span>
            <Here c={c} paths={[["build", "repos", slug, "plan"]]} part="build" where={w("plan")} what={`${slug}'s plan`} />
            <Err c={c} where={w("plan")} />
          </Row>
        )}
        {b && <Checks c={c} slug={slug} checks={b.checks} />}
        {b && (
          <>
            <Row label="Build placement">
              <PlacementSelectControl
                c={c}
                entryKey={`build.repos.${slug}.placement`}
                path={["build", "repos", slug, "placement"]}
                label={`${slug} Build placement`}
                value={typeof bPlacementEntry?.value === "string" ? bPlacementEntry.value : null}
                help="Default placement for Build roles in this repo."
                source={bPlacementEntry?.source}
                part="build"
              />
            </Row>
            <Row label="Pre-review placement">
              <PlacementSelectControl
                c={c}
                entryKey={`build.repos.${slug}.prereview_placement`}
                path={["build", "repos", slug, "prereview_placement"]}
                label={`${slug} Pre-review placement`}
                value={typeof bPrereviewPlacementEntry?.value === "string" ? bPrereviewPlacementEntry.value : null}
                allowInherit
                help="Override placement for blind pre-reviewers."
                source={bPrereviewPlacementEntry?.source}
                part="build"
              />
            </Row>
            <Row label="Builder placement">
              <PlacementSelectControl
                c={c}
                entryKey={`build.repos.${slug}.builder_placement`}
                path={["build", "repos", slug, "builder_placement"]}
                label={`${slug} Builder placement`}
                value={typeof bBuilderPlacementEntry?.value === "string" ? bBuilderPlacementEntry.value : null}
                allowInherit
                help="Override placement for the builder role."
                source={bBuilderPlacementEntry?.source}
                part="build"
              />
            </Row>
            <Row label="Build checker placement">
              <PlacementSelectControl
                c={c}
                entryKey={`build.repos.${slug}.checker_placement`}
                path={["build", "repos", slug, "checker_placement"]}
                label={`${slug} Build checker placement`}
                value={typeof bCheckerPlacementEntry?.value === "string" ? bCheckerPlacementEntry.value : null}
                allowInherit
                help="Override placement for the Build checker."
                source={bCheckerPlacementEntry?.source}
                part="build"
              />
            </Row>
            <Row label="Build auto pools">
              <AutoPoolsControl
                c={c}
                entryKey={`build.repos.${slug}.auto_pools`}
                path={["build", "repos", slug, "auto_pools"]}
                label={`${slug} Build auto pools`}
                value={bAutoPoolsEntry?.value}
                inherited={bAutoPoolsEntry?.value === null || bAutoPoolsEntry?.value === undefined}
                inheritLabel="Inherit global"
                help="Sandbox pools opted into Auto placement for Build roles in this repo."
                source={bAutoPoolsEntry?.source}
                part="build"
              />
            </Row>
            <Row label="Build requires">
              <RequiresChipsControl
                c={c}
                entryKey={`build.repos.${slug}.requires`}
                path={["build", "repos", slug, "requires"]}
                label={`${slug} Build requires`}
                value={bRequiresEntry?.value}
                help="Capabilities workers need for Build roles in this repo."
                source={bRequiresEntry?.source}
                part="build"
              />
            </Row>
          </>
        )}
        {r && (
          <Row label="Posting">
            <Posting c={c} slug={slug} />
          </Row>
        )}
        {r && onPushEntry && <RegistryControl c={c} entry={onPushEntry} labelOverride="On push" />}
        {r && (
          <>
            <Row label="Review placement">
              <PlacementSelectControl
                c={c}
                entryKey={`review.repos.${slug}.placement`}
                path={["review", "repos", slug, "placement"]}
                label={`${slug} Review placement`}
                value={typeof rPlacementEntry?.value === "string" ? rPlacementEntry.value : null}
                help="Default placement for Review roles in this repo."
                source={rPlacementEntry?.source}
                part="review"
              />
            </Row>
            <Row label="Reviewer placement">
              <PlacementSelectControl
                c={c}
                entryKey={`review.repos.${slug}.reviewer_placement`}
                path={["review", "repos", slug, "reviewer_placement"]}
                label={`${slug} Reviewer placement`}
                value={typeof rReviewerPlacementEntry?.value === "string" ? rReviewerPlacementEntry.value : null}
                allowInherit
                help="Override placement for blind reviewers."
                source={rReviewerPlacementEntry?.source}
                part="review"
              />
            </Row>
            <Row label="Review checker placement">
              <PlacementSelectControl
                c={c}
                entryKey={`review.repos.${slug}.checker_placement`}
                path={["review", "repos", slug, "checker_placement"]}
                label={`${slug} Review checker placement`}
                value={typeof rCheckerPlacementEntry?.value === "string" ? rCheckerPlacementEntry.value : null}
                allowInherit
                help="Override placement for the Review checker."
                source={rCheckerPlacementEntry?.source}
                part="review"
              />
            </Row>
            <Row label="Review auto pools">
              <AutoPoolsControl
                c={c}
                entryKey={`review.repos.${slug}.auto_pools`}
                path={["review", "repos", slug, "auto_pools"]}
                label={`${slug} Review auto pools`}
                value={rAutoPoolsEntry?.value}
                inherited={rAutoPoolsEntry?.value === null || rAutoPoolsEntry?.value === undefined}
                inheritLabel="Inherit global"
                help="Sandbox pools opted into Auto placement for Review roles in this repo."
                source={rAutoPoolsEntry?.source}
                part="review"
              />
            </Row>
            <Row label="Review requires">
              <RequiresChipsControl
                c={c}
                entryKey={`review.repos.${slug}.requires`}
                path={["review", "repos", slug, "requires"]}
                label={`${slug} Review requires`}
                value={rRequiresEntry?.value}
                help="Capabilities workers need for Review roles in this repo."
                source={rRequiresEntry?.source}
                part="review"
              />
            </Row>
          </>
        )}
        {r && effortReviewEntry && (
          <Row label="Reviewer effort">
            <EffortRuleControl
              c={c}
              entryKey={effortReviewEntry.key}
              label={`${slug} reviewer effort`}
              value={effortReviewEntry.value}
              luaFn={effortReviewEntry.lua_fn}
              fnNote={effortReviewEntry.fn_note}
              source={effortReviewEntry.source}
            />
          </Row>
        )}
        {r && effortCheckEntry && (
          <Row label="Checker effort">
            <EffortRuleControl
              c={c}
              entryKey={effortCheckEntry.key}
              label={`${slug} checker effort`}
              value={effortCheckEntry.value}
              luaFn={effortCheckEntry.lua_fn}
              fnNote={effortCheckEntry.fn_note}
              source={effortCheckEntry.source}
            />
          </Row>
        )}
        {r && <ReviewGuide c={c} slug={slug} />}
        {r &&
          extraGuideEntries.map((ge) => (
            <RegistryControl
              key={ge.key}
              c={c}
              entry={ge}
              labelOverride={ge.key.endsWith(".style") ? "Style guide" : ge.key.endsWith(".merge_risk") ? "Merge-risk guide" : "Check guide"}
            />
          ))}
        {extraRepoEntries.map((ee) => (
          <RegistryControl key={ee.key} c={c} entry={ee} />
        ))}
      </div>
    </div>
  );
}

type Draft = { name: string; run: string; required: boolean; timeout: string; old?: string };

type RepoCheckTestItem = {
  name: string;
  command: string;
  required: boolean;
  ok: boolean;
  exit: number | null;
  ms: number;
  output: string;
};

type RepoCheckTestResponse = {
  repo: string;
  dir: string;
  head: string;
  dirty: boolean;
  ok: boolean;
  required_ok: boolean;
  results: RepoCheckTestItem[];
};

function Checks({ c, slug, checks }: { c: Ctl; slug: string; checks: CheckSpec[] }) {
  const [draft, setDraft] = useState<Draft | null>(null);
  const [checkBase, setCheckBase] = useState<Record<string, unknown> | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [testing, setTesting] = useState<string | null>(null);
  const [testErr, setTestErr] = useState<string | null>(null);
  const [testMeta, setTestMeta] = useState<{ head: string; dirty: boolean; dir: string } | null>(null);
  const [testResults, setTestResults] = useState<Record<string, RepoCheckTestItem>>({});
  const [openOut, setOpenOut] = useState<Record<string, boolean>>({});
  const where = `repo.${slug}.checks`;
  const checksKey = `build.repos.${slug}.checks`;
  const lock = c.lockFor(checksKey);
  const path = (name: string): Path => ["build", "repos", slug, "checks", name];
  const clearResult = (name: string) => {
    setTestResults((prev) => {
      if (!(name in prev)) return prev;
      const next = { ...prev };
      delete next[name];
      return next;
    });
    setOpenOut((prev) => {
      if (!(name in prev)) return prev;
      const next = { ...prev };
      delete next[name];
      return next;
    });
  };
  const openDraft = (d: Draft) => {
    setCheckBase(captureExpect(c.schema, [checksKey], {}));
    setDraft(d);
    setProblem(null);
  };
  const save = () => {
    if (!draft || !canSaveDraft(c.conflicts[where])) return;
    const spec = { name: draft.name.trim(), run: draft.run, required: draft.required, timeout: Number(draft.timeout) };
    const p = checkProblem(spec, checks.map((x) => x.name).filter((n) => n !== draft.old));
    setProblem(p);
    if (p) return;
    c.change(where, patchAt(path(spec.name), checkValue(spec)), draft.old ? `Saved ${spec.name}` : `Added ${spec.name}: Wheelhouse runs it in ${slug} from now on`, checkBase ?? undefined).then(
      (s) => s && (clearResult(spec.name), setDraft(null), setCheckBase(null)),
    );
  };
  const remove = (name: string) =>
    c.change(where, patchAt(path(name), null), (s) => (s.build.config?.repos[slug]?.checks.some((x) => x.name === name) ? `${name} is back to build.lua's` : `Removed ${name}`)).then(
      (s) => s && clearResult(name),
    );
  const removeLua = (name: string) =>
    c.change(where, patchAt(path(name), false), `Removed ${name}. build.lua still lists it; Settings keeps it off`).then((s) => s && clearResult(name));
  const runTest = (checkName?: string) => {
    if (testing !== null) return;
    setTesting(checkName ?? "__all__");
    setTestErr(null);
    post<RepoCheckTestResponse>("/api/settings/repos/test-checks", checkName ? { repo: slug, check: checkName } : { repo: slug })
      .then((res) => {
        setTestMeta({ head: res.head, dirty: res.dirty, dir: res.dir });
        setTestResults((prev) => {
          const next = { ...prev };
          for (const r of res.results) next[r.name] = r;
          return next;
        });
        setOpenOut((prev) => {
          const next = { ...prev };
          for (const r of res.results) {
            if (!r.ok && r.output.trim()) next[r.name] = true;
          }
          return next;
        });
      })
      .catch((e: Error) => setTestErr(e.message))
      .finally(() => setTesting(null));
  };
  const editor = draft && (
    <div className="set-check-edit">
      <div className="set-check-fields">
        <label className="set-field">
          <span>Name</span>
          {draft.old ? (
            <span className="set-check-name">{draft.name}</span>
          ) : (
            <input className="set-input mono-s" autoFocus value={draft.name} placeholder="test" onChange={(e) => (setDraft({ ...draft, name: e.target.value }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && save()} />
          )}
        </label>
        <label className="set-field set-field-grow">
          <span>Command</span>
          <input className="set-input mono-s" autoFocus={!!draft.old} value={draft.run} placeholder="cargo test" onChange={(e) => (setDraft({ ...draft, run: e.target.value }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && save()} />
        </label>
        <label className="set-field">
          <span>Timeout</span>
          <span className="set-inline">
            <input className="set-input set-num" inputMode="numeric" value={draft.timeout} onChange={(e) => (setDraft({ ...draft, timeout: e.target.value.replace(/[^0-9]/g, "") }), setProblem(null))} onKeyDown={(e) => e.key === "Enter" && save()} />
            <span className="muted small">s</span>
          </span>
        </label>
      </div>
      <div className="set-actions">
        <Seg
          label="Required"
          value={draft.required ? "required" : "optional"}
          options={[
            { key: "required", label: "Required", title: "A failure holds the PR, the push, and closing the docket" },
            { key: "optional", label: "Optional", title: "It only informs" },
          ]}
          onPick={(v) => setDraft({ ...draft, required: v === "required" })}
        />
        <span className="set-sentence">{draft.required ? "A failure holds the PR or the push until it passes or you approve over it." : "It only informs: a failure holds nothing."}</span>
        <span className="spacer" />
        <button className="btn btn-small btn-ghost" onClick={() => (setDraft(null), setCheckBase(null), setProblem(null))}>
          Cancel
        </button>
        <button className="btn btn-small btn-primary" disabled={c.busy === where || !!lock || !!c.conflicts[where]} title={lock ?? undefined} onClick={save}>
          {draft.old ? "Save" : "Add check"}
        </button>
      </div>
      {problem && <div className="set-err">{problem}</div>}
    </div>
  );
  return (
    <Row label="Checks">
      <div className="set-checks">
        {checks.length === 0 && !draft && <div className="set-empty-line">No checks. Add the commands that show this repo works, like its tests.</div>}
        {checks.map((x) => {
          if (draft?.old === x.name) return <div key={x.name}>{editor}</div>;
          const res = testResults[x.name];
          const isTesting = testing === x.name || testing === "__all__";
          const st = res ? checkState(res) : null;
          return (
            <div key={x.name} className="set-check-item">
              <div className="set-check">
                <span className="set-check-name">{x.name}</span>
                <span className="set-check-cmd mono-s" title={x.run}>
                  {x.run}
                </span>
                <span className={`set-check-req${x.required ? "" : " opt"}`}>{x.required ? "required" : "optional"}</span>
                <span className="set-check-to muted" title={`Stops it after ${x.timeout} seconds`}>
                  {timeoutWord(x.timeout)}
                </span>
                <span className="set-check-src muted">{setHere(c.s.set, path(x.name)) ? "set here" : "build.lua"}</span>
                <span className="set-check-acts">
                  <button
                    className="set-link"
                    disabled={testing !== null || !!lock}
                    title={lock ?? `Dry-run ${x.name} behind Wheelhouse's wall in ${slug}'s checkout`}
                    onClick={() => runTest(x.name)}
                  >
                    {isTesting ? "Testing…" : "Test"}
                  </button>
                  <button className="set-link" disabled={!!lock} title={lock ?? undefined} onClick={() => openDraft({ name: x.name, run: x.run, required: x.required, timeout: String(x.timeout), old: x.name })}>
                    Edit
                  </button>
                  {setHere(c.s.set, path(x.name)) ? (
                    <button className="set-link" disabled={c.busy === where || !!lock} onClick={() => remove(x.name)} title={lock ?? "Take it out of settings.json"}>
                      Remove
                    </button>
                  ) : (
                    <button className="set-link" disabled={c.busy === where || !!lock} onClick={() => removeLua(x.name)} title={lock ?? "build.lua lists it; Settings turns it off"}>
                      Remove
                    </button>
                  )}
                </span>
              </div>
              {res && st && (
                <div className={`set-check-res st-${st}`}>
                  <span className={`vf-icon st-${st}`}>
                    {st === "pass" ? <IconCheck size={12} /> : st === "timeout" ? <IconHistory size={12} /> : <IconX size={12} />}
                  </span>
                  <span className="set-check-res-word">{checkWord(res)}</span>
                  <span className="muted small">
                    {duration(res.ms)}
                    {testMeta?.head ? ` · at ${shortSha(testMeta.head)}${testMeta.dirty ? "+" : ""}` : ""}
                  </span>
                  <span className="spacer" />
                  <button
                    type="button"
                    className="set-link"
                    onClick={() => setOpenOut((prev) => ({ ...prev, [x.name]: !prev[x.name] }))}
                  >
                    {openOut[x.name] ? "Hide output" : "Output"}
                  </button>
                </div>
              )}
              {res && openOut[x.name] && (
                <pre className="set-check-out">{res.output.trim() ? res.output : "(no output)"}</pre>
              )}
            </div>
          );
        })}
        {draft && !draft.old && editor}
        {!draft && (
          <div className="set-check-foot">
            <button className="btn btn-small btn-ghost set-add" disabled={!!lock} title={lock ?? undefined} onClick={() => openDraft({ name: "", run: "", required: true, timeout: String(CHECK_TIMEOUT) })}>
              <IconPlus size={12} /> Add a check
            </button>
            {checks.length > 0 && (
              <button
                className="btn btn-small btn-ghost"
                disabled={testing !== null || !!lock}
                title={lock ?? `Dry-run all ${checks.length} checks behind Wheelhouse's wall in ${slug}'s checkout`}
                onClick={() => runTest()}
              >
                <IconPlay size={12} /> {testing === "__all__" ? "Testing all…" : "Test all"}
              </button>
            )}
          </div>
        )}
      </div>
      {testErr && <div className="set-err">{testErr}</div>}
      {problem && !draft && <div className="set-err">{problem}</div>}
      <span className="set-sentence">Wheelhouse runs these itself, at the commit, before a PR opens or a round pushes, and writes down what it saw.</span>
      <Err c={c} where={where} />
    </Row>
  );
}

function ReviewGuide({ c, slug }: { c: Ctl; slug: string }) {
  const r = c.s.review.config?.repos[slug];
  const own = c.s.docs.filter((d) => d.kind === "guide" && !d.builtin);
  const cur = (r?.guides ?? {})["review"];
  const where = `repo.${slug}.guide`;
  const path: Path = ["review", "repos", slug, "guides", "review"];
  const lock = c.lockFor(path.join("."));
  const value = typeof cur === "string" && cur ? cur : "";
  const known = own.some((d) => d.path === value);
  const curDoc = own.find((d) => d.path === value);
  return (
    <Row label="Review guide">
      <span className="set-inline">
        <select
          className="set-select"
          value={value}
          disabled={c.busy === where || !!lock}
          title={lock ?? undefined}
          onChange={(e) => {
            const v = e.target.value;
            const d = own.find((x) => x.path === v);
            c.change(where, patchAt(path, v || false), v ? `Reviews in ${slug} follow ${d?.title ?? v}` : `Reviews in ${slug} follow no guide of their own`);
          }}
        >
          <option value="">None</option>
          {own.map((d) => (
            <option key={d.id} value={d.path}>
              {d.title}
            </option>
          ))}
          {value && !known && <option value={value}>{value.includes("\n") ? "Instructions in review.lua" : `From review.lua: ${value}`}</option>}
        </select>
        {curDoc && (
          <button className="set-link" onClick={() => c.openDoc(curDoc.id)}>
            Open
          </button>
        )}
      </span>
      <span className="set-sentence">{own.length ? "What reviewers here look for, beyond the usual: one of your guides." : "Write a guide of your own under Guides & briefs, then pick it here."}</span>
      <Here c={c} paths={[path]} part="review" where={where} what={`${slug}'s review guide`} />
      <Err c={c} where={where} />
    </Row>
  );
}

// ---- guides and briefs ----

function Guides({ c, extraEntries }: { c: Ctl; extraEntries: SchemaEntry[] }) {
  const groups = useMemo(() => docGroups(c.s.docs), [c.s.docs]);
  const [naming, setNaming] = useState<string | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const create = () => {
    const g = guideId(naming ?? "");
    if ("error" in g) return setProblem(g.error);
    if (c.s.docs.some((d) => d.id === g.id)) return setProblem(`There's already a guide named ${g.id.slice(6)}: open it below.`);
    const name = g.id.slice(6, -3);
    setNaming(null);
    setProblem(null);
    c.openDoc(g.id, `# ${name.charAt(0).toUpperCase()}${name.slice(1).replace(/-/g, " ")}\n\n`);
  };
  return (
    <Section
      id="guides"
      title="Guides & briefs"
      lead="Guides say how work should look: a review's style, a plan's shape. Briefs are what each agent is told at each step. Yours replace the built-in ones, and whatever a save replaces is kept."
      action={
        naming === null && (
          <button className="btn btn-small" onClick={() => (setNaming(""), setProblem(null))}>
            <IconPlus size={12} /> New guide
          </button>
        )
      }
    >
      {naming !== null && (
        <div className="set-new">
          <span className="set-inline">
            <input
              className="set-input mono-s"
              autoFocus
              value={naming}
              placeholder="api-review"
              onChange={(e) => (setNaming(e.target.value), setProblem(null))}
              onKeyDown={(e) => {
                if (e.key === "Enter") (e.preventDefault(), create());
                if (e.key === "Escape") (e.preventDefault(), setNaming(null));
              }}
            />
            <span className="muted mono-s">.md</span>
          </span>
          <span className="spacer" />
          <button className="btn btn-small btn-ghost" onClick={() => (setNaming(null), setProblem(null))}>
            Cancel
          </button>
          <button className="btn btn-small btn-primary" onClick={create}>
            Write it
          </button>
          {problem && <div className="set-err">{problem}</div>}
        </div>
      )}
      {groups.map((g) => (
        <div key={g.key} className="set-docs">
          <div className="set-sub">
            {g.label} <span className="view-count">{g.docs.length}</span>
          </div>
          {g.key === "build" && (
            <div className="set-note">
              Briefs use <code>{"{{VARIABLES}}"}</code>, which Wheelhouse fills in before an agent reads them. What you change here is what agents are told from then on, so a broken brief changes their work.
            </div>
          )}
          {g.key === "own" && g.docs.length === 0 && <div className="set-empty-line">None yet. A guide of your own can be a repo's review guide.</div>}
          {g.docs.map((d) => (
            <DocRow key={d.id} d={d} onOpen={() => c.openDoc(d.id)} />
          ))}
        </div>
      ))}
      {extraEntries.length > 0 && (
        <div className="set-group">
          <div className="set-sub">Global guide slots</div>
          <RegistryRows c={c} entries={extraEntries} />
        </div>
      )}
    </Section>
  );
}

function DocRow({ d, onOpen }: { d: SettingsDoc; onOpen: () => void }) {
  return (
    <button className="set-doc" onClick={onOpen}>
      <span className="set-doc-icon">
        <IconFile size={14} />
      </span>
      <span className="set-doc-main">
        <span className="set-doc-top">
          <span className="set-doc-title">{d.title}</span>
          <DocBadge d={d} />
        </span>
        {d.about && (
          <span className="set-doc-about">
            <InlineMd text={d.about} links={false} />
          </span>
        )}
        {d.used_by.length > 0 && <span className="set-doc-used">Used as {d.used_by.map(usedWord).join(", ")}</span>}
      </span>
    </button>
  );
}

function DocBadge({ d }: { d: SettingsDoc }) {
  if (!d.builtin) return <span className="set-badge yours">Yours</span>;
  if (d.overridden) return <span className="set-badge changed">Changed</span>;
  return <span className="set-badge">Built in</span>;
}

/** A guide or brief: edit it, compare it with the built-in, save with `base` CAS, or reset. */
function DocEditor({ id, fresh, known, onClose, onSaved }: { id: string; fresh?: string; known?: SettingsDoc; onClose: () => void; onSaved: () => void }) {
  const toast = useToast();
  const isNew = fresh !== undefined && !known;
  const { data, error, reload: reloadDoc } = useData<DocText>(isNew ? null : `/api/settings/doc?id=${encodeURIComponent(id)}`, "none");
  const [text, setText] = useState<string | null>(isNew ? fresh! : null);
  const [view, setView] = useState<"edit" | "compare">("edit");
  const [busy, setBusy] = useState<"save" | "reset" | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [diskNotice, setDiskNotice] = useState<DocNotice | null>(null);
  const [leaving, setLeaving] = useState(false);
  const ownSave = useRef(false);
  const area = useRef<EditorHandle>(null);
  const doc = data ?? known;
  const saved = data?.text ?? "";
  const loadedHash = data?.hash;
  const value = text ?? saved;
  const dirty = isNew ? !!value.trim() : text !== null && text !== saved;
  const original = data?.original ?? null;
  const diff = useMemo(() => (original !== null ? lineDiff(original, value) : []), [original, value]);
  const counts = diffCounts(diff);
  const vars = doc?.kind === "brief" ? varChanges(original ?? saved, value) : { missing: [], unknown: [] };
  const title = doc?.title ?? id.replace(/^guide\//, "");
  const where = known?.path ?? doc?.path ?? `~/.config/wheelhouse/guides/${id.slice(6)}`;

  useEffect(() => {
    if (isNew) window.setTimeout(() => area.current?.focus(), 0);
  }, [isNew]);

  useChanges((c) => {
    if (ownSave.current || isNew) return;
    if (c.types.has("settings") && docChangedInEvent(id, c.settingsChanged)) {
      if (!dirty) {
        reloadDoc();
        setDiskNotice(null);
      } else {
        setDiskNotice({ kind: "event" });
      }
      return;
    }
    if (c.all && loadedHash) {
      get<DocText>(`/api/settings/doc?id=${encodeURIComponent(id)}`).then(
        (latest) => {
          if (latest.hash && latest.hash !== loadedHash) {
            if (dirty) setDiskNotice({ kind: "event" });
            else {
              reloadDoc();
              setDiskNotice(null);
            }
          }
        },
        () => {},
      );
    }
  });

  const save = (overrideBase?: string) => {
    if (busy || !dirty) return;
    setBusy("save");
    ownSave.current = true;
    const base = overrideBase !== undefined ? overrideBase : isNew ? "" : loadedHash;
    post<DocText>("/api/settings/doc", base !== undefined ? { id, text: value, base } : { id, text: value }).then(
      (d) => {
        setBusy(null);
        setDiskNotice(null);
        toast(isNew ? `Wrote ${d.title}: pick it as a repo's review guide under Repos` : `Saved ${d.title}: agents get it from now on`);
        onSaved();
        onClose();
        window.setTimeout(() => {
          ownSave.current = false;
        }, 400);
      },
      (e: ApiError) => {
        setBusy(null);
        ownSave.current = false;
        const c = docConflictFrom409(e);
        if (c) {
          setErr(null);
          setDiskNotice(c);
        } else {
          setErr(e.message);
        }
      },
    );
  };
  const reset = () => {
    if (busy || !doc) return;
    setBusy("reset");
    ownSave.current = true;
    const base = data?.hash;
    post("/api/settings/doc/reset", base !== undefined ? { id, base } : { id }).then(
      () => {
        setBusy(null);
        setDiskNotice(null);
        toast(doc.builtin ? `${doc.title} is back to the built-in one; yours is kept in .history` : `Set ${doc.title} aside; it's kept in .history`);
        onSaved();
        onClose();
        window.setTimeout(() => {
          ownSave.current = false;
        }, 400);
      },
      (e: ApiError) => {
        setBusy(null);
        ownSave.current = false;
        const dc = docConflictFrom409(e);
        if (dc) {
          setErr(null);
          setDiskNotice(dc);
        } else {
          setErr(e.message);
        }
      },
    );
  };
  const reloadFromDisk = () => {
    if (isNew && diskNotice?.kind === "conflict" && diskNotice.text !== undefined) {
      setText(diskNotice.text);
      setDiskNotice(null);
      setErr(null);
      return;
    }
    setText(null);
    setDiskNotice(null);
    setErr(null);
    reloadDoc();
  };
  const tryClose = () => (dirty ? setLeaving(true) : onClose());
  const kind = !doc ? "Guide" : doc.kind === "guide" ? "Guide" : doc.protocol === "build" ? "Build's brief" : "Review's brief";
  const state = isNew ? "New, yours" : !doc ? "" : !doc.builtin ? "Yours" : doc.overridden ? "Yours, in place of the built-in one" : "Built in";

  return (
    <Modal onClose={tryClose} className="doc-modal">
      <div className="art-head doc-head">
        <span className="art-icon k-markdown">
          <IconFile size={18} />
        </span>
        <div className="art-head-main">
          <div className="art-head-title">{title}</div>
          <div className="art-head-meta">
            {kind}
            {state && ` · ${state}`} · <span className="mono-s">{where}</span>
          </div>
        </div>
        {original !== null && (
          <span className="seg seg-text">
            <button className={view === "edit" ? "on" : ""} onClick={() => setView("edit")}>
              Edit
            </button>
            <button className={view === "compare" ? "on" : ""} onClick={() => setView("compare")} title="What's different from the built-in one">
              Compare
            </button>
          </span>
        )}
      </div>
      {diskNotice && (
        <div className="doc-changed" role="status">
          <span className="doc-changed-body">
            <IconSync size={13} />
            <span className="doc-changed-text">This file changed on disk.</span>
          </span>
          <span className="doc-changed-acts">
            <button className="btn btn-small" disabled={!!busy} onClick={reloadFromDisk}>
              Reload
            </button>
            {diskNotice.kind === "conflict" && diskNotice.hash !== undefined ? (
              <button className="btn btn-small" disabled={!!busy} onClick={() => save(diskNotice.hash)}>
                Keep mine
              </button>
            ) : (
              <button className="btn btn-small" disabled={!!busy} onClick={() => setDiskNotice(null)}>
                Keep editing
              </button>
            )}
          </span>
        </div>
      )}
      {(doc?.about || (doc?.used_by.length ?? 0) > 0) && (
        <div className="doc-about">
          {doc?.about && <InlineMd text={doc.about} />}
          {doc && doc.used_by.length > 0 && (
            <span className="muted">
              {doc.about ? " " : ""}Used as {doc.used_by.map(usedWord).join(", ")}
              {!doc.builtin ? ": point that elsewhere to set it aside." : "."}
            </span>
          )}
        </div>
      )}
      {doc?.kind === "brief" && (
        <div className="doc-warn">
          This is what agents are told. Its <code>{"{{VARIABLES}}"}</code> are filled in by Wheelhouse
          {vars.missing.length || vars.unknown.length ? ":" : "; keep them where they are."}
          {vars.missing.length > 0 && (
            <span className="doc-warn-bad">
              {" "}
              it no longer has {vars.missing.map((v) => <code key={v}>{v}</code>).reduce<ReactNode[]>((a, x, i) => (i ? [...a, ", ", x] : [x]), [])}, so what goes there won't reach the agent.
            </span>
          )}
          {vars.unknown.length > 0 && (
            <span className="doc-warn-bad">
              {" "}
              {vars.unknown.map((v) => <code key={v}>{v}</code>).reduce<ReactNode[]>((a, x, i) => (i ? [...a, ", ", x] : [x]), [])} {vars.unknown.length === 1 ? "isn't one" : "aren't ones"} Wheelhouse fills in: agents will read {vars.unknown.length === 1 ? "it" : "them"} as written.
            </span>
          )}
        </div>
      )}
      <div className="doc-body">
        {error && !data ? (
          <div className="art-error">{error}</div>
        ) : !isNew && !data ? (
          <div className="art-loading muted">Loading...</div>
        ) : view === "compare" && original !== null ? (
          <div className="doc-diff">
            <div className="doc-diff-sum muted small">{counts.added || counts.removed ? `Against the built-in one: ${counts.added} line${counts.added === 1 ? "" : "s"} added, ${counts.removed} taken out.` : "The same as the built-in one."}</div>
            <pre className="diff">
              {foldDiff(diff).map((l, n) =>
                l.op === "skip" ? (
                  <div key={n} className="dl dl-skip">
                    <span className="dl-op">...</span>
                    {l.count} unchanged line{l.count === 1 ? "" : "s"}
                  </div>
                ) : (
                  <div key={n} className={`dl dl-${l.op}`}>
                    <span className="dl-op">{l.op === "add" ? "+" : l.op === "del" ? "−" : " "}</span>
                    {l.text || " "}
                  </div>
                ),
              )}
            </pre>
          </div>
        ) : (
          <MarkdownEditor ref={area} value={value} onChange={(v) => (setText(v), setErr(null), setLeaving(false))} onSubmit={save} onCancel={tryClose} minRows={16} maxRows={60} placeholder="Write it in Markdown." />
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
            {doc?.overridden && (
              <button className="btn btn-small btn-ghost" disabled={!!busy} onClick={reset} title="Go back to the built-in text; yours is kept in .history">
                Reset to built-in
              </button>
            )}
            {doc && !doc.builtin && !isNew && (
              <button className="btn btn-small btn-ghost" disabled={!!busy || doc.used_by.length > 0} onClick={reset} title={doc.used_by.length ? `It's used as ${doc.used_by.map(usedWord).join(", ")}: point that elsewhere first` : "Move it out of your guides; it's kept in .history"}>
                Set aside
              </button>
            )}
            <span className="spacer" />
            <span className="muted small m-hide">{doc?.builtin && !doc.overridden ? "Saving puts yours in place of the built-in one." : ""}</span>
            <button className="btn btn-small" onClick={tryClose}>
              {dirty ? "Cancel" : "Close"}
            </button>
            <button className="btn btn-small btn-primary" disabled={!dirty || !!busy} onClick={() => save()}>
              {busy === "save" ? "Saving..." : "Save"} <Kbd>⌘↩</Kbd>
            </button>
          </>
        )}
      </div>
    </Modal>
  );
}
