# Changelog

What changed in each release of Wheelhouse, newest first. `just bump
X.Y.Z` turns `## Unreleased` into that release's entry, and the release
workflow puts the entry in the GitHub Release's notes (docs/releasing.md).

## Unreleased

The first binary release. Wheelhouse gives every agent running in a Rex
pane a docket: what you asked, what it did, what it's waiting on, and a
signed, hash-chained record of how it ended.

- **Install without building it:** `brew install captjt/tap/wheelhouse`
  or the `curl` installer, then `wh setup` (control-plane hub) or
  `wh setup --worker` (thin worker Mac). It starts the hub or thin worker
  at login, installs hooks for Claude Code, Codex, Antigravity, and Pi
  plus the agent skill, and atomically installs Wheelhouse.app into
  Applications (keeping Wheelhouse Dev.app and `hubAddress` untouched).
  Run `wh setup` again after each upgrade: it preserves hub vs.
  thin-worker mode automatically.
- **Upgrades keep working:** both `dev.wheelhouse.hub` and
  `dev.wheelhouse.worker` LaunchAgents and all four harness hook configs
  point at a path that survives `brew upgrade` (`opt/wheelhouse/bin/wh`
  via `paths::stable_exe`). SQLite records its `SCHEMA_VERSION` covering
  Fleet v2 and ML-DSA-65 (`keys.pubkey`), and an older `wh` refuses a
  database written by a newer `wh` without mutating it.
- **Teams:** a workspace hub reports its team `protocol` and `wh`
  `version` on `GET /team/v1/hello`, and `wh team create` and
  `wh team join` refuse one they can't talk to
  ([docs/teams.md](docs/teams.md), Versions).
- **Role-aware `wh doctor`:** warns when `Wheelhouse.app` and `wh`
  versions diverge across hubs, thin workers, and client-only Macs, and
  recommends `brew upgrade wheelhouse && wh setup` on Homebrew installs.
