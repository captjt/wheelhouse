import assert from "node:assert/strict";
import { test } from "node:test";
import { browsePath, crumbs, filterDirs, folderOk, hostKind, hostLabel, remember } from "../src/hosts.ts";

test("a folder's steps go back to home or to the root", () => {
  assert.deepEqual(crumbs("~/git/app"), [
    { label: "~", path: "~" },
    { label: "git", path: "~/git" },
    { label: "app", path: "~/git/app" },
  ]);
  assert.deepEqual(crumbs("~"), [{ label: "~", path: "~" }]);
  assert.deepEqual(crumbs("/srv/app/"), [
    { label: "/", path: "/" },
    { label: "srv", path: "/srv" },
    { label: "app", path: "/srv/app" },
  ]);
  assert.deepEqual(crumbs("/"), [{ label: "/", path: "/" }]);
});

test("a listing's address carries the host and the folder, encoded", () => {
  assert.equal(browsePath("rex:studio", "~/my code"), "/api/hosts/browse?host=rex%3Astudio&path=%7E%2Fmy+code");
});

test("folders filter by name, and a host is named for people", () => {
  const dirs = [
    { name: "Wheelhouse", path: "~/git/Wheelhouse", repo: true },
    { name: "notes", path: "~/git/notes", repo: false },
  ];
  assert.deepEqual(filterDirs(dirs, "WHEEL").map((d) => d.name), ["Wheelhouse"]);
  assert.equal(filterDirs(dirs, " ").length, 2);
  const exp = ["exp-10", "exp-2", "Exp-1"].map((name) => ({ name, path: name, repo: false }));
  assert.deepEqual(filterDirs(exp, "").map((d) => d.name), ["Exp-1", "exp-2", "exp-10"]);
  assert.equal(hostLabel({ kind: "local", name: "This Mac" }), "This Mac");
  assert.equal(hostLabel({ kind: "rex", name: "studio" }), "studio");
  assert.equal(hostLabel({ kind: "worker", name: "mbp" }), "mbp");
  assert.equal(hostKind({ kind: "rex" }), "Rex host");
  assert.equal(hostKind({ kind: "worker" }), "enrolled worker");
  assert.equal(hostKind({ kind: "local" }), "this Mac");
});

test("the folders used last are kept per host, newest first, each once", () => {
  let r: Record<string, string[]> = {};
  r = remember(r, "local", "~/a");
  r = remember(r, "local", "~/b");
  r = remember(r, "local", "~/a");
  r = remember(r, "rex:studio", "~/x");
  r = remember(r, "local", "  ");
  assert.deepEqual(r, { local: ["~/a", "~/b"], "rex:studio": ["~/x"] });
  for (let i = 0; i < 10; i++) r = remember(r, "local", `~/${i}`, 3);
  assert.deepEqual(r.local, ["~/9", "~/8", "~/7"]);
});

test("only a folder the hub takes is offered", () => {
  for (const ok of ["~", "~/git", "/srv"]) assert.ok(folderOk(ok), ok);
  for (const bad of ["", "git", "./x", "~root"]) assert.ok(!folderOk(bad), bad);
});
