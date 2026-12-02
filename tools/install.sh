#!/bin/sh
# Install the CedeGrid command-line tool into ~/.local/bin, for this user only.
#
# One pinned version: its tarball is checked against the release's SHA256SUMS before anything is
# unpacked, and a mismatch, a missing checksum or a missing tool stops the install with nothing
# installed. It needs no root and refuses to run as root. Both files come over https only, and a
# redirect to anything else is refused. The checksums come from the same release as the tarball;
# to check the release itself, download the tarball and run
# `gh attestation verify <tarball> --repo sidcatkr/CedeGrid`.
#
#   curl -fsSL https://github.com/sidcatkr/CedeGrid/releases/latest/download/install.sh | sh
#   curl -fsSL https://github.com/sidcatkr/CedeGrid/releases/download/v<version>/install.sh | sh
#
# Each release's copy has that release's version written in, so the latest release's copy installs
# the newest version, and running it again updates an earlier install in place.
#
# CEDEGRID_VERSION, CEDEGRID_TARGET and CEDEGRID_RELEASE_URL override the version, the target and
# where the files come from; a URL other than https:// is accepted only on this host's loopback.
set -eu

version=${CEDEGRID_VERSION:-@VERSION@}
case $version in
'' | @*) echo "cedegrid install: no version is set; download install.sh from a release" >&2; exit 1 ;;
esac

fail() {
	echo "cedegrid install: $1; nothing was installed" >&2
	exit 1
}

[ "$(id -u)" != 0 ] || fail "it runs as root; run it as your own user, without sudo"

if [ -n "${CEDEGRID_TARGET:-}" ]; then
	target=$CEDEGRID_TARGET
else
	case "$(uname -s)/$(uname -m)" in
	Linux/x86_64 | Linux/amd64) target=linux-x64-gnu ;;
	Linux/aarch64 | Linux/arm64) target=linux-arm64-gnu ;;
	*) fail "there is no prebuilt CLI for $(uname -s) $(uname -m); use Homebrew or cargo install --locked cedegrid" ;;
	esac
fi

base=${CEDEGRID_RELEASE_URL:-https://github.com/sidcatkr/CedeGrid/releases/download/v$version}
# The one protocol the download and every redirect may use: https, or http for a test server on
# this host's loopback.
case $base in
https://*) scheme=https ;;
http://127.0.0.1:* | http://localhost:*) scheme=http ;;
*) fail "the release URL must use https" ;;
esac

if command -v curl >/dev/null 2>&1; then
	fetch() { curl -fsSL --proto "=$scheme" --proto-redir "=$scheme" -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
	# wget has no option that refuses a redirect to another protocol for one file, so it is
	# used only for a test server on this host's loopback.
	[ "$scheme" = http ] || fail "curl is not on PATH; it is needed to download over https"
	fetch() { wget -q -O "$2" "$1"; }
else
	fail "curl is not on PATH"
fi

if command -v sha256sum >/dev/null 2>&1; then
	digest() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
	digest() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
	fail "neither sha256sum nor shasum is on PATH to check the download"
fi

tarball=cedegrid-$version-$target.tar.gz
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT INT TERM

fetch "$base/SHA256SUMS" "$work/SHA256SUMS" || fail "SHA256SUMS could not be downloaded from $base"
fetch "$base/$tarball" "$work/$tarball" || fail "$tarball could not be downloaded from $base"

# The line whose name is exactly the tarball's, compared as text, not as a pattern. Two such
# lines, or a sum that is not hex, count as none.
expected=
while read -r sum name; do
	if [ "$name" = "$tarball" ]; then expected="${expected:+$expected }$sum"; fi
done <"$work/SHA256SUMS"
case $expected in
*[!0-9a-f]*) expected= ;;
esac
[ -n "$expected" ] || fail "SHA256SUMS has no line for $tarball"
actual=$(digest "$work/$tarball")
[ "$actual" = "$expected" ] || fail "$tarball does not match its SHA256SUMS line"

mkdir "$work/unpacked"
tar -xzf "$work/$tarball" -C "$work/unpacked"
binary=$work/unpacked/cedegrid-$version-$target/cedegrid
[ -f "$binary" ] || fail "$tarball holds no cedegrid-$version-$target/cedegrid"

bin=$HOME/.local/bin
mkdir -p "$bin"
updating=
[ ! -e "$bin/cedegrid" ] || updating=1
cp "$binary" "$bin/.cedegrid.$$"
chmod 755 "$bin/.cedegrid.$$"
mv -f "$bin/.cedegrid.$$" "$bin/cedegrid"
if [ -n "$updating" ]; then
	echo "Updated $bin/cedegrid to cedegrid $version."
	# A running local agent keeps the binary it started with; it exits once it has had no runs
	# for local.idle_exit_s.
	echo "A local agent that is already running keeps the earlier version until it has had no runs for local.idle_exit_s (600 s by default)."
else
	echo "Installed cedegrid $version into $bin/cedegrid."
fi

case ":$PATH:" in
*":$bin:"*) ;;
*) echo "$bin is not on PATH; add it, for example with: export PATH=\"\$HOME/.local/bin:\$PATH\"" ;;
esac
