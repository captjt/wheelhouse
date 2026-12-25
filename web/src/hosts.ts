// Where an agent starts: a host (this Mac, an enrolled worker, a Herdr machine,
// a Rex host) and a folder on it, as GET /api/hosts, /api/hosts/browse, and
// /api/v1/workers/{worker}/browse answer. Pure, so `npm test` runs it without a browser.

export type HostKind = "local" | "herdr" | "rex" | "worker";
export type HostInfo = { id: string; kind: HostKind; name: string; title: string; state: string; ready: boolean; note?: string | null };
export type Dir = { name: string; path: string; repo: boolean };
export type Listing = { host: string; abs: string; path: string; parent: string | null; home: string; dirs: Dir[]; more: boolean };

/** Whether a host id refers to an enrolled Fleet v2 worker (`worker:<id-or-label>`). */
export const isWorkerHost = (host: string): boolean => host.startsWith("worker:") && host.length > "worker:".length;

/** Extract the worker identifier from a `worker:<id-or-label>` host string. */
export const workerIdFromHost = (host: string): string | null =>
  isWorkerHost(host) ? host.slice("worker:".length).trim() || null : null;

/** The address of one folder's listing on an enrolled owner-trust worker. */
export function workerBrowsePath(worker: string, path: string): string {
  const base = `/api/v1/workers/${encodeURIComponent(worker)}/browse`;
  const trimmed = path.trim();
  if (!trimmed) return base;
  const q = new URLSearchParams({ path: trimmed });
  return `${base}?${q.toString()}`;
}

/** The address of one folder's listing on a host (local, legacy Rex/Herdr, or enrolled worker). */
export function browsePath(host: string, path: string): string {
  const worker = workerIdFromHost(host);
  if (worker) return workerBrowsePath(worker, path);
  const q = new URLSearchParams({ host, path });
  return `/api/hosts/browse?${q.toString()}`;
}

/** A folder's steps, each one to go back to: `~/git/app` is ~, git, app; `/srv/app` is /, srv, app. */
export function crumbs(path: string): { label: string; path: string }[] {
  const p = path.trim().replace(/\/+$/, "") || "/";
  if (p === "~" || p.startsWith("~/")) {
    const parts = p === "~" ? [] : p.slice(2).split("/").filter(Boolean);
    return [{ label: "~", path: "~" }, ...parts.map((part, i) => ({ label: part, path: `~/${parts.slice(0, i + 1).join("/")}` }))];
  }
  const parts = p.split("/").filter(Boolean);
  return [{ label: "/", path: "/" }, ...parts.map((part, i) => ({ label: part, path: `/${parts.slice(0, i + 1).join("/")}` }))];
}

/** The folders whose names have `q` in them, any case; all of them with no `q`. In the order people count: exp-2 before exp-10. */
export function filterDirs(dirs: Dir[], q: string): Dir[] {
  const s = q.trim().toLowerCase();
  const kept = s ? dirs.filter((d) => d.name.toLowerCase().includes(s)) : dirs;
  return [...kept].sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: "base" }));
}

/** What the picker calls a host: "This Mac", or its name. */
export function hostLabel(h: Pick<HostInfo, "kind" | "name">): string {
  return h.kind === "local" ? "This Mac" : h.name;
}

/** The runtime that holds a host's agents, in words: "enrolled worker", "Herdr machine", "Rex host". */
export function hostKind(h: Pick<HostInfo, "kind">): string {
  return h.kind === "worker" ? "enrolled worker" : h.kind === "herdr" ? "Herdr machine" : h.kind === "rex" ? "Rex host" : "this Mac";
}

/** The folders used last on each host, newest first, at most `max`. */
export function remember(recent: Record<string, string[]>, host: string, folder: string, max = 6): Record<string, string[]> {
  const f = folder.trim();
  if (!f) return recent;
  const list = [f, ...(recent[host] ?? []).filter((x) => x !== f)].slice(0, max);
  return { ...recent, [host]: list };
}

/** A folder the hub takes: absolute, or under the home folder. */
export const folderOk = (f: string) => {
  const s = f.trim();
  return s === "~" || s.startsWith("~/") || s.startsWith("/");
};
