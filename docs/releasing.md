# Releasing

A release is a git tag. `just release X.Y.Z` runs every check on your
Mac, then pushes `vX.Y.Z`. The release workflow
([.github/workflows/release.yml](../.github/workflows/release.yml))
builds it and publishes it. Nothing else runs on GitHub: there's no CI
for pull requests or branches, so checks stay local.

## What a release is

| File | What it holds | Who uses it |
| --- | --- | --- |
| `wheelhouse-X.Y.Z-macos-arm64.tar.gz` | `bin/wh` and `Wheelhouse.app`, both signed ad hoc, with `LICENSE`, `README.md` and `CHANGELOG.md`, all in `wheelhouse-X.Y.Z/` | The Homebrew formula and `install.sh` |
| `wheelhouse-X.Y.Z-linux-x86_64.tar.gz` | A static `bin/wh` (musl), for a workspace hub | Anyone running a workspace hub without Docker |
| `install.sh` | The installer ([scripts/install.sh](../scripts/install.sh)) | `curl … \| sh` |
| `SHA256SUMS` | The SHA-256 of the three files above | The installer, and anyone checking by hand |
| `ghcr.io/captjt/wheelhouse-workspace:X.Y.Z` | The workspace hub image, holding that same Linux `wh` | [docs/teams.md](teams.md) |

The workflow attests each of these: a signed statement, kept by GitHub,
that this repo's release workflow built that file at that tag. It also
updates `Formula/wheelhouse.rb` in
[captjt/homebrew-tap](https://github.com/captjt/homebrew-tap).

`wh` and the app always ship together, at one version. `wh setup` copies
the app that came with its `wh` into Applications, so the two never
drift. `wh doctor` warns if they have.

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

## Cutting a release

1. **Bump.** On a branch, run `just bump X.Y.Z`. It sets the version in
   `Cargo.toml`, `Cargo.lock`, `web/package.json` and its lock. It also
   turns `## Unreleased` in [CHANGELOG.md](../CHANGELOG.md) into
   `## X.Y.Z (date)` under a fresh `## Unreleased`. It refuses an empty
   Unreleased section. Commit it as `chore(release): X.Y.Z` and merge the
   PR.
2. **Tag.** On `main`, in step with `origin`, run `just release X.Y.Z`.
   It checks that the tree is clean, at that version, with a CHANGELOG
   entry, and that the tag is free. It runs `just check` and `just e2e`,
   then pushes an annotated `vX.Y.Z`.
3. **Watch.** The workflow runs four jobs:
   - **`preflight`** checks the tag. It must be `vX.Y.Z`, annotated, on
     `main`, and matching the tree's version and CHANGELOG. A tag that
     fails any of these builds nothing.
   - **`macos`** (macos-26) runs
     [dist-macos.sh](../scripts/release/dist-macos.sh). It checks the
     architecture, the version `wh` and the app each report, both
     signatures, and that nothing links outside the OS. It checks all of
     that again after a round trip through the tarball.
   - **`linux`** (ubuntu-24.04) runs
     [dist-linux.sh](../scripts/release/dist-linux.sh). It builds the
     image from
     [examples/workspace/Dockerfile](../examples/workspace/Dockerfile),
     then takes the static `wh` out of it.
   - **`publish`** gathers the files
     ([assemble.sh](../scripts/release/assemble.sh)) and attests them.
     It pushes and attests the image while the release is still a draft.
     Then it publishes the release as the latest
     ([publish.sh](../scripts/release/publish.sh)) and updates the
     formula ([tap.sh](../scripts/release/tap.sh)).
   - A tag older than the latest release builds nothing, so the
     installer never takes users back.
4. **Check** it as a user would. In a fresh macOS user account, run
   `brew install captjt/tap/wheelhouse && wh setup`, then `wh doctor`.

## One-time setup

- **The tap.** Create `captjt/homebrew-tap`, public and empty. `tap.sh`
  writes `Formula/wheelhouse.rb` there.
- **`TAP_TOKEN`.** A fine-grained token with Contents read and write on
  `captjt/homebrew-tap` only. Add it as a secret of the `release`
  environment, under Settings › Environments, which the first release
  creates. Under that environment's deployment branches and tags, allow
  only tags matching `v*`. Without the token, the workflow publishes
  everything else and says the formula was left behind.
- **The image's visibility.** After the first release, make
  `wheelhouse-workspace` public in the package's settings, if GitHub made
  it private.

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
```

The installer does the first two itself. It checks the attestation when
`gh` is installed and signed in, which Wheelhouse needs anyway.

## Versions

Releases follow SemVer, and three things in them have to keep working
across an upgrade:

- **The database.** `wh` records its schema version in SQLite's
  `user_version` (`SCHEMA_VERSION` in [src/store.rs](../src/store.rs)).
  Raise it with every schema change. A `wh` refuses a database newer
  than it knows, before writing anything to it. That covers a downgrade,
  and a backup put back under a newer database.
- **The team protocol.** Members upgrade when they like. Protocol 1 only
  grows, and a change an older hub can't read is protocol 2, in a major
  release ([teams.md](teams.md), Versions).
- **Paths that outlive a version.** The LaunchAgent and the agents'
  hooks name `wh` by a path that survives an upgrade: Homebrew's `opt`
  link, not its versioned Cellar folder (`paths::stable_exe`).
