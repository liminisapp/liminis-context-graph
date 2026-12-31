#!/usr/bin/env bash
# fetch-previous-release.sh — download, verify and unpack the published 0.25.0 lcg-service
# release, for the upgrade-after-crash test (issue #1087, ADR-1087).
#
# Usage:
#   scripts/fetch-previous-release.sh <target-triple> <new-or-empty-dir>
#
# Prints the directory holding the unpacked binary (and its .lbdb extension bundle), in Windows
# form under Git Bash, to pass as LCG_OLD_RELEASE_DIR:
#
#   export LCG_OLD_RELEASE_DIR="$(scripts/fetch-previous-release.sh x86_64-unknown-linux-gnu "$dir")"
#   LCG_REQUIRE_UPGRADE_TEST=1 cargo test -p lcg-service --test upgrade_after_crash
#
# 0.25.0 is the last release on lbug 0.21.2, whose log and extension files the test needs.
# The archive is pinned by SHA-256.
#
# Bash 3.2-safe (macOS /bin/bash): no arrays, no mapfile.
set -euo pipefail

die() { echo "fetch-previous-release.sh: $*" >&2; exit 1; }

[[ $# -eq 2 ]] || die "usage: $0 <target-triple> <new-or-empty-dir>"
triple="$1"
dest="$2"

version="0.25.0"
case "$triple" in
  aarch64-apple-darwin)
    archive="lcg-service-$triple.tar.xz"
    sha256="a549a6e55e7a7f933b362d115f29527209773f8db500f21e0ba3bba6dfa0e654" ;;
  x86_64-unknown-linux-gnu)
    archive="lcg-service-$triple.tar.xz"
    sha256="9d554b0001cf5b6a792965fa59a3dfa121788c8d89ce836c736045c74b0a6024" ;;
  x86_64-pc-windows-msvc)
    archive="lcg-service-$triple.zip"
    sha256="f9c23abd8aef39783f4c8e7921ced285be86f83ba782438f8532aea197b655a7" ;;
  *) die "no pinned $version archive for target '$triple'" ;;
esac
url="https://github.com/liminisapp/liminis-context-graph/releases/download/v$version/$archive"

mkdir -p "$dest"
[[ -z "$(ls -A "$dest")" ]] || die "$dest is not empty"
dest="$(cd "$dest" && pwd)"

curl -fsSL --retry 5 --retry-all-errors --connect-timeout 30 --max-time 600 \
  "$url" -o "$dest/$archive" || die "could not download $url"

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$dest/$archive" | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 "$dest/$archive" | cut -d' ' -f1)"
fi
[[ "$actual" == "$sha256" ]] || die "SHA-256 of $archive is $actual, expected $sha256"

mkdir "$dest/release"
case "$archive" in
  *.zip)
    # Git for Windows may have no unzip (#1083); Windows' bsdtar reads zip files. It must be
    # called by full path, because Git Bash's `tar` is GNU tar.
    if command -v unzip >/dev/null 2>&1; then
      unzip -q "$dest/$archive" -d "$dest/release"
    else
      "${SYSTEMROOT:?}/System32/tar.exe" -xf "$(cygpath -w "$dest/$archive")" \
        -C "$(cygpath -w "$dest/release")"
    fi
    binary="liminis-context-graph.exe"
    ;;
  *)
    tar -xJf "$dest/$archive" -C "$dest/release"
    binary="liminis-context-graph"
    ;;
esac

found="$(find "$dest/release" -type f -name "$binary" | head -n1)"
[[ -n "$found" ]] || die "no $binary in $archive"
dir="$(dirname "$found")"
if command -v cygpath >/dev/null 2>&1; then
  dir="$(cygpath -w "$dir")"
fi
echo "$dir"
