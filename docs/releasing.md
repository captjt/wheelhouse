# Releasing

A release is a git tag. `just release X.Y.Z` runs every check on your
Mac, then pushes `vX.Y.Z`. The release workflow
([.github/workflows/release.yml](../.github/workflows/release.yml))
builds it and publishes it. Nothing else runs on GitHub: there's no CI
for pull requests or branches, so checks stay local.

## What a release is

| File | What it holds | Who uses it |
| --- | --- | --- |
| `wheelhouse-X.Y.Z-macos-arm64.tar.gz` | `bin/wh` (with Ghostty-enabled web assets and `WH_COMMIT` baked in) and `Wheelhouse.app` (with `WHBuild` stamped), both signed ad hoc, with `LICENSE`, `README.md` and `CHANGELOG.md`, all in `wheelhouse-X.Y.Z/` | The Homebrew formula and `install.sh` |
| `wheelhouse-X.Y.Z-linux-x86_64.tar.gz` | Debian Trixie glibc/`libstdc++` `bin/wh` (`amd64`), for a workspace hub | Anyone running a workspace hub on x86_64 Linux without Docker |
| `wheelhouse-X.Y.Z-linux-aarch64.tar.gz` | Debian Trixie glibc/`libstdc++` `bin/wh` (`arm64`), for a workspace hub | Anyone running a workspace hub on arm64 Linux without Docker |
| `install.sh` | The installer ([scripts/install.sh](../scripts/install.sh)) | `curl … \| sh` (pass `--worker` for a thin worker) |
| `SHA256SUMS` | The SHA-256 of the tarballs and `install.sh` above | The installer, and anyone checking by hand |
| `ghcr.io/captjt/wheelhouse-workspace:X.Y.Z` | Multi-arch (`amd64`, `arm64`) `distroless/cc-debian13:nonroot` workspace hub image holding that same Linux `wh` | [docs/teams.md](teams.md) |
| `ghcr.io/captjt/wh-yard-connector:X.Y.Z` | Multi-arch (`amd64`, `arm64`) `distroless/cc-debian13:nonroot` Yard provider connector (`wh yard serve`) | [docs/fleet.md](fleet.md) |
| `ghcr.io/captjt/wh-sandbox-worker:X.Y.Z` | Multi-arch (`amd64`, `arm64`) Debian Trixie sandbox worker sidecar (`wh worker serve --sandbox`) | [docs/fleet.md](fleet.md) |
| `ghcr.io/captjt/wh-sandbox-rex:X.Y.Z` | Multi-arch (`amd64`, `arm64`) Yard sandbox image (`yard-base` + Codex CLI + checksum-pinned `agy` + `wh`) | [docs/fleet.md](fleet.md) |
| `oci://ghcr.io/captjt/charts/wheelhouse-yard` (`--version X.Y.Z`) | OCI Helm chart for deploying `charts/wheelhouse-yard` (SemVer tag only, never `:latest`) | [docs/fleet.md](fleet.md) |

The workflow attests each of these (every file in `dist/`, all four
multi-arch OCI image index digests, and the OCI Helm chart digest): a
signed statement, kept by GitHub and pushed alongside OCI artifacts,
that this repo's release workflow built that artifact at that tag. It
also updates `Formula/wheelhouse.rb` in
[captjt/homebrew-tap](https://github.com/captjt/homebrew-tap).

`wh` and `Wheelhouse.app` always ship together, at one version.
`wh setup` copies the app that came with its `wh` into Applications
atomically (leaving `Wheelhouse Dev.app` and `hubAddress` untouched), so
the two never drift. On a thin worker Mac (`dev.wheelhouse.worker.plist`),
`wh setup` preserves thin-worker mode (`wh up --worker`) rather than
installing a hub; for a fresh thin worker, run `wh setup --worker`.
`wh doctor` warns on hubs, thin workers, and client-only Macs when
`Wheelhouse.app` and `wh` diverge.

## Installing and upgrading hubs and thin workers

- **Control-plane hub (first install):**
  ```sh
  brew install captjt/tap/wheelhouse
  wh setup
  ```
- **Thin worker Mac (first install):**
  ```sh
  brew install captjt/tap/wheelhouse
  wh setup --worker
  wh worker enroll --server https://studio.<tailnet>.ts.net:7500
  ```
  (Without Homebrew: `curl -fsSL https://github.com/captjt/wheelhouse/releases/latest/download/install.sh | sh -s -- --worker`.)
- **Upgrading either role:**
  ```sh
  brew upgrade wheelhouse && wh setup
  ```
  Or re-run `install.sh`. `wh setup` auto-detects `dev.wheelhouse.worker.plist`
  vs. `dev.wheelhouse.hub.plist`, restarts the matching LaunchAgent,
  refreshes hooks for Claude Code, Codex, Antigravity, and Pi plus the
  skill, and atomically swaps `Wheelhouse.app` while preserving
  `Wheelhouse Dev.app` and `hubAddress`.

## Why it isn't notarized

Notarization needs an Apple Developer ID ($99 a year). macOS checks
notarization only for files marked as quarantined, which browsers do for
everything they download. Homebrew doesn't mark a formula's download, and
`curl` doesn't mark anything. So an app signed ad hoc, installed either
of those ways, opens without a prompt.

That's also why Wheelhouse is a formula, not a cask. Homebrew quarantines
casks, and since 2026-09-01 its official cask repo no longer takes any
that fail Gatekeeper. A Mac managed to run only notarized software won't
run Wheelhouse. A Developer ID can be added later without changing
anything else here.

## One-time setup checklist

Complete these one-time steps on GitHub before pushing the first release
tag (`v0.1.0` / `v0.2.0`):

1. **Create the public Homebrew tap repo:** create an empty public
   repository `captjt/homebrew-tap`. `scripts/release/tap.sh` writes and
   updates `Formula/wheelhouse.rb` there via the GitHub Contents API.
2. **Create a scoped `TAP_TOKEN`:** mint a fine-grained personal access
   token scoped **only** to `captjt/homebrew-tap` with **Contents: Read
   and write** permission (no other repositories or scopes).
3. **Configure the `release` GitHub Environment:** in `captjt/wheelhouse`
   under **Settings › Environments**, create an environment named
   `release`:
   - Add `TAP_TOKEN` as an **Environment secret** (not a repo-wide secret).
   - Under **Deployment branches and tags**, select **Selected branches
     and tags** and add a tag rule matching `v*`.
   - Without `TAP_TOKEN`, the workflow still publishes the GitHub Release,
     attestations, and GHCR image, and logs that the tap formula was left
     at its previous version.
4. **Verify GHCR package visibility:** after the first release pushes
   the OCI packages to GHCR, confirm all five packages are set to
   **Public** in GitHub Packages settings if GitHub created them private:
   - `ghcr.io/captjt/wheelhouse-workspace`
   - `ghcr.io/captjt/wh-yard-connector`
   - `ghcr.io/captjt/wh-sandbox-worker`
   - `ghcr.io/captjt/wh-sandbox-rex`
   - `ghcr.io/captjt/charts/wheelhouse-yard`
5. **Smoke-test the first tag:** in a fresh macOS account, run
   `brew install captjt/tap/wheelhouse && wh setup` (and on a worker Mac,
   `wh setup --worker`), then run `wh doctor`.

## Cutting a release

1. **Bump.** On a branch, run `just bump X.Y.Z`. It sets the version in
   `Cargo.toml`, `Cargo.lock`, `web/package.json` and its lock,
   `charts/wheelhouse-yard/Chart.yaml` (`version` and `appVersion`),
   `charts/wheelhouse-yard/values.yaml`, and
   `deploy/k8s/values-cloud-example.yaml` (leaving
   `deploy/k8s/values-mbp-kind.yaml` at `tag: dev`). It also turns
   `## Unreleased` in [CHANGELOG.md](../CHANGELOG.md) into
   `## X.Y.Z (date)` under a fresh `## Unreleased`. It refuses an empty
   Unreleased section. Commit it as `chore(release): X.Y.Z` and merge the
   PR.
2. **Tag.** On `main`, in step with `origin`, run `just release X.Y.Z`.
   It checks that the tree is clean, at that version, with a CHANGELOG
   entry, and that the tag is free. It runs `just check` and `just e2e`,
   then pushes an annotated `vX.Y.Z`.
3. **Watch.** The workflow runs four jobs:
   - **`preflight`** checks the tag. It must be `vX.Y.Z`, annotated, on
     `main`, and matching the tree's version (Cargo, web, Helm chart and
     values) and CHANGELOG. A tag that fails any of these builds nothing.
   - **`macos`** (`macos-26`) runs
     [dist-macos.sh](../scripts/release/dist-macos.sh). It builds the web
     app with Ghostty WASM (`--ignore-scripts`), builds `wh` (`--locked`
     with `WH_COMMIT`), builds `Wheelhouse.app` (with `WHBuild`), checks
     the architecture, version, embedded commit, ad-hoc signatures, and
     that nothing links outside `/usr/lib/` and `/System/Library/`, then
     re-checks everything after a round trip through the tarball.
   - **`linux`** (native read-only matrix: `ubuntu-24.04` for `amd64`
     and `ubuntu-24.04-arm` for `arm64`) runs
     [dist-linux.sh](../scripts/release/dist-linux.sh) against
     [examples/workspace/Dockerfile](../examples/workspace/Dockerfile)
     (Debian Trixie + `distroless/cc-debian13:nonroot`, checking `wh`'s
     shared-library allowlist via `readelf` and extracting the Linux
     tarball) and [dist-k8s.sh](../scripts/release/dist-k8s.sh) against
     [deploy/k8s/Dockerfile.wh](../deploy/k8s/Dockerfile.wh) (building
     `wh-yard-connector`, `wh-sandbox-worker`, and `wh-sandbox-rex`).
   - **`publish`** (`environment: release`, the only job with write
     permissions) gathers the files
     ([assemble.sh](../scripts/release/assemble.sh)) and attests them.
     It assembles and pushes true multi-arch OCI manifest lists for all
     four images ([push-multiarch.sh](../scripts/release/push-multiarch.sh)),
     packages and pushes the OCI Helm chart
     (`oci://ghcr.io/captjt/charts/wheelhouse-yard`, SemVer tag only),
     and attests every OCI image index and chart digest while the release
     is still a draft. Then it publishes the release as the latest
     ([publish.sh](../scripts/release/publish.sh)) and updates the
     formula ([tap.sh](../scripts/release/tap.sh)).
   - A tag older than the latest release builds nothing, so the
     installer never takes users back.
4. **Check** it as a user would. In a fresh macOS user account, run
   `brew install captjt/tap/wheelhouse && wh setup`, then `wh doctor`.

## When something fails

- **A build fails.** Fix it on `main`, bump to the next patch version,
  and release that. A tag is never moved.
- **`publish` fails part way.** Use **Re-run failed jobs**. It reuses
  the run's builds: a draft is filled in again, and a release that's
  published already is left as it is, so the run goes on to the formula.
  (**Re-run all jobs** builds nothing for a published release.)
- **Only the formula failed.** Run `TAP_TOKEN=… scripts/release/tap.sh
  X.Y.Z`. It takes the checksum from the published release's
  `SHA256SUMS`, never from a local build.

## Without GitHub Actions

`just release-local X.Y.Z` does the whole release from your Mac: the
checks, both builds (Linux under Docker), the tag, the GitHub Release and
the formula (with `TAP_TOKEN` set). Its tag carries `Release-Build:
local`, so the workflow builds nothing for it. Such a release has no
attestations, so the installer needs `--no-attestation` for it. The image
is pushed only with `WH_RELEASE_PUSH_IMAGE=1`, after
`docker login ghcr.io`.

`just dist X.Y.Z` builds only the macOS tarball, into `dist/`.

## Checking a release

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify wheelhouse-X.Y.Z-macos-arm64.tar.gz --repo captjt/wheelhouse
gh attestation verify oci://ghcr.io/captjt/wheelhouse-workspace:X.Y.Z --repo captjt/wheelhouse
gh attestation verify oci://ghcr.io/captjt/wh-yard-connector:X.Y.Z --repo captjt/wheelhouse
gh attestation verify oci://ghcr.io/captjt/wh-sandbox-worker:X.Y.Z --repo captjt/wheelhouse
gh attestation verify oci://ghcr.io/captjt/wh-sandbox-rex:X.Y.Z --repo captjt/wheelhouse
gh attestation verify oci://ghcr.io/captjt/charts/wheelhouse-yard:X.Y.Z --repo captjt/wheelhouse
```

The installer does the first two itself. It checks the attestation when
`gh` is installed and signed in.

## Versions

Releases follow SemVer, and three things in them have to keep working
across an upgrade:

- **The database.** `wh` records its schema version in SQLite's
  `user_version` (`SCHEMA_VERSION` in [src/store.rs](../src/store.rs),
  covering the Fleet v2 `exec_*` tables, strands, `usage.worker`, and
  ML-DSA-65 `keys.pubkey`). Raise it with every schema change. A `wh`
  refuses a database newer than it knows before writing anything to it,
  both on open and on `wh store restore`.
- **The team protocol.** Members upgrade when they like. Protocol 1 only
  grows, and a change an older hub can't read is protocol 2, in a major
  release ([teams.md](teams.md), Versions).
- **Paths that outlive a version.** Both LaunchAgents
  (`dev.wheelhouse.hub` and `dev.wheelhouse.worker`, plus
  `dev.wheelhouse.workspace`) and all four harness hook configs
  (`claude-code`, `codex`, `agy`, `pi`) name `wh` by a path that survives
  an upgrade: Homebrew's `opt/wheelhouse/bin/wh` link, not its versioned
  Cellar folder (`paths::stable_exe`).
