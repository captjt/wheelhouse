#!/bin/sh
# Install Wheelhouse on this Mac, or upgrade it (https://getwheelhouse.dev):
#
#   curl -fsSL https://github.com/captjt/wheelhouse/releases/latest/download/install.sh | sh
#   curl -fsSL …/install.sh | sh -s -- --worker
#   curl -fsSL …/install.sh | sh -s -- --version 0.2.0
#
# It puts wh and Wheelhouse.app in ~/.local/share/wheelhouse, links
# ~/.local/bin/wh to it, and runs `wh setup` (or `wh setup --worker` with
# --worker; upgrading an existing thin worker preserves thin-worker mode
# automatically). Nothing needs sudo. The download is checked against the
# release's SHA256SUMS and, when gh is installed and signed in, against the
# release workflow's build attestation. Run it again to upgrade; Homebrew
# users upgrade with `brew upgrade wheelhouse && wh setup`.
#
# Options:
#   --version X.Y.Z    that release, not the latest
#   --worker           set up this Mac as a thin worker (`wh setup --worker`)
#   --no-setup         install only; run `wh setup` yourself
#   --no-attestation   skip the attestation check (a release built with
#                      `just release-local` has none)
#
# Everything is in main(), called on the last line: a download cut off
# part way runs nothing.

set -eu

REPO=captjt/wheelhouse

say() { printf '%s\n' "$*"; }
die() {
	printf 'install: %s\n' "$*" >&2
	exit 1
}

usage() {
	say "Install or upgrade Wheelhouse: wh and Wheelhouse.app in ~/.local/share/wheelhouse,"
	say "linked from ~/.local/bin/wh, then wh setup (preserving thin-worker mode if installed)."
	say ""
	say "  --version X.Y.Z    that release, not the latest"
	say "  --worker           set up this Mac as a thin worker (wh setup --worker)"
	say "  --no-setup         install only; run wh setup yourself"
	say "  --no-attestation   skip the attestation check (a release built with"
	say "                     just release-local has none)"
}

is_version() {
	printf '%s' "$1" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}

fetch() {
	curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 --retry 3 "$@"
}

main() {
	version=""
	worker=""
	setup=1
	attest=1
	while [ $# -gt 0 ]; do
		case $1 in
		--version)
			[ $# -ge 2 ] || die "--version needs X.Y.Z"
			version=$2
			shift 2
			;;
		--version=*)
			version=${1#*=}
			shift
			;;
		--worker)
			worker=1
			shift
			;;
		--no-setup)
			setup=""
			shift
			;;
		--no-attestation)
			attest=""
			shift
			;;
		-h | --help)
			usage
			exit 0
			;;
		*) die "unknown option $1 (--help says what it takes)" ;;
		esac
	done

	[ "$(uname -s)" = Darwin ] || die "Wheelhouse runs on macOS. On Linux, a workspace hub: see docs/teams.md"
	[ "$(id -u)" -ne 0 ] || die "run it as yourself, not root: it installs into your home folder"
	[ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] || die "Wheelhouse needs an Apple silicon Mac"
	major=$(sw_vers -productVersion | cut -d. -f1)
	[ "$major" -ge 14 ] 2>/dev/null || die "Wheelhouse needs macOS 14 or later (this is $(sw_vers -productVersion))"
	[ -n "${HOME:-}" ] && [ -d "$HOME" ] || die "HOME isn't a folder"

	# A folder standing in for the release's downloads, for
	# scripts/release/test-install.sh. Never set it otherwise.
	from=${WH_INSTALL_FROM:-}
	if [ -z "$version" ] && [ -n "$from" ]; then
		die "WH_INSTALL_FROM needs --version"
	fi
	if [ -z "$version" ]; then
		latest=$(fetch -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest") || die "couldn't reach GitHub to find the latest release"
		version=${latest##*/v}
	fi
	is_version "$version" || die "$version isn't a release version (X.Y.Z)"

	tmp=$(mktemp -d "${TMPDIR:-/tmp}/wheelhouse-install.XXXXXX")
	trap 'rm -rf "$tmp"' EXIT
	trap 'exit 130' INT TERM

	file="wheelhouse-$version-macos-arm64.tar.gz"
	base="https://github.com/$REPO/releases/download/v$version"
	say "Downloading Wheelhouse $version"
	for f in "$file" SHA256SUMS; do
		if [ -n "$from" ]; then
			cp "$from/$f" "$tmp/$f" || die "$from/$f isn't there"
		else
			fetch -o "$tmp/$f" "$base/$f" || die "couldn't download $base/$f"
		fi
	done

	want=$(awk -v f="$file" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
	got=$(shasum -a 256 "$tmp/$file" | awk '{ print $1 }')
	printf '%s' "$want" | grep -Eq '^[0-9a-f]{64}$' || die "SHA256SUMS has no line for $file"
	[ "$want" = "$got" ] || die "$file doesn't match SHA256SUMS: it was changed or cut off on the way"
	say "  SHA-256 matches"

	if [ -z "$attest" ]; then
		say "  attestation not checked (--no-attestation)"
	elif command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
		gh attestation verify "$tmp/$file" --repo "$REPO" \
			--signer-workflow "$REPO/.github/workflows/release.yml" --source-ref "refs/tags/v$version" >"$tmp/attestation.log" 2>&1 ||
			die "$file has no build attestation from $REPO's release workflow (gh attestation verify failed; --no-attestation skips this for a release built on a Mac)"
		say "  built by $REPO's release workflow (attestation verified)"
	else
		say "  attestation not checked: gh isn't installed and signed in (Wheelhouse needs it anyway on a hub: brew install gh && gh auth login)"
	fi

	mkdir "$tmp/x"
	tar -xzf "$tmp/$file" -C "$tmp/x"
	src="$tmp/x/wheelhouse-$version"
	[ -x "$src/bin/wh" ] && [ -f "$src/Wheelhouse.app/Contents/Info.plist" ] || die "$file isn't laid out as a release is"
	[ "$("$src/bin/wh" --version)" = "wh $version" ] || die "its wh doesn't say it's $version"

	share="$HOME/.local/share"
	dest="$share/wheelhouse"
	bin="$HOME/.local/bin"
	link="$bin/wh"
	if [ -e "$link" ] && [ ! -L "$link" ]; then
		die "$link is a file of its own, not the installer's link: move it, then run this again"
	fi
	if [ -L "$link" ] && [ "$(readlink "$link")" != "$dest/bin/wh" ]; then
		die "$link links to $(readlink "$link"), not the installer's wh: remove it, then run this again"
	fi
	mkdir -p "$share" "$bin"
	staged="$share/.wheelhouse.new.$$"
	old="$share/.wheelhouse.old.$$"
	rm -rf "$staged"
	ditto "$src" "$staged"
	if [ -e "$dest" ]; then
		mv "$dest" "$old"
	fi
	if ! mv "$staged" "$dest"; then
		[ ! -e "$old" ] || mv "$old" "$dest"
		rm -rf "$staged"
		die "couldn't put Wheelhouse at $dest; the one there is as it was"
	fi
	rm -rf "$old"
	ln -sfn "$dest/bin/wh" "$link"
	say "Installed wh $version at $dest, linked from $link"

	case ":$PATH:" in
	*":$bin:"*) ;;
	*) say "Add ~/.local/bin to your PATH: echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc" ;;
	esac
	other=$(command -v wh 2>/dev/null || true)
	if [ -n "$other" ] && [ "$other" != "$link" ]; then
		say "Note: your shell finds $other first. Remove it, or put ~/.local/bin ahead of it on PATH."
	fi
	if [ -z "$worker" ]; then
		for tool in gh luajit; do
			command -v "$tool" >/dev/null 2>&1 || say "Wheelhouse also wants $tool (on a hub): brew install $tool"
		done
	fi

	if [ -n "$setup" ]; then
		say ""
		if [ -n "$worker" ]; then
			"$dest/bin/wh" setup --worker
		else
			"$dest/bin/wh" setup
		fi
	elif [ -n "$worker" ]; then
		say "Next: wh setup --worker"
	else
		say "Next: wh setup"
	fi
}

main "$@"
