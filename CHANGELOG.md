# Changelog

What changed in each release of Wheelhouse, newest first. `just bump
X.Y.Z` turns `## Unreleased` into that release's entry, and the release
workflow puts the entry in the GitHub Release's notes (docs/releasing.md).

## Unreleased

The first release. Wheelhouse gives every agent running in a Rex pane or
a Herdr terminal a docket: what you asked, what it did, what it's waiting
on, and a signed, hash-chained record of how it ended.

- **Install without building it:** `brew install captjt/tap/wheelhouse`
  or the `curl` installer, then `wh setup`. It starts the hub at login,
  installs the agents' hooks and skill, and puts Wheelhouse.app in
  Applications. Run `wh setup` again after each upgrade.
- **Upgrades keep working:** the LaunchAgent and the hooks point at a
  path that survives `brew upgrade`. The database records its schema
  version, and a `wh` refuses one written by a newer `wh`.
- **Teams:** a workspace hub says its team protocol and version, and
  `wh team create` and `wh team join` refuse one they can't talk to
  (docs/teams.md, Versions).
- **`wh doctor`** warns when Wheelhouse.app and `wh` are different
  versions.
