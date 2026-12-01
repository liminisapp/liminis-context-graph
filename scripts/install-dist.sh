#!/usr/bin/env bash
# install-dist.sh — install the pinned cargo-dist (`dist`) with retries, so one transient GitHub
# download error cannot fail a Release run (#980).
#
# Usage:
#   scripts/install-dist.sh
#
# WHY THIS EXISTS
#
# release.yml installed dist with `curl … cargo-dist-installer.sh | sh`, one attempt. GitHub
# answered that download with HTTP 618 often enough to fail six Release runs on 2026-11-30 and
# 2026-12-01, and the v0.22.0-rc.2 tag run needed three reruns. Two ways it failed:
#   - `plan` (bash, pipefail): curl exits 22 and the step fails.
#   - `build-local-artifacts` (the runner's default `sh`, no pipefail): curl fails, `sh` reads an
#     empty script and exits 0, and the job fails later in "Build artifacts" with
#     `dist: command not found` (exit 127), which hides the cause.
# This script retries the whole install (the installer download and the archive the installer
# fetches) and only succeeds once `dist --version` reports the pinned version.
#
# The version is read from `cargo-dist-version` in Cargo.toml, the same value cargo-dist uses to
# generate its own install command, so the two cannot drift.
#
# Windows runners do not use this script: they install with cargo-dist's PowerShell installer in
# a retry loop of their own in release.yml.
#
# Bash 3.2-safe (macOS /bin/bash): no arrays, no mapfile.
#
# Test-only environment overrides (scripts/test-install-dist.sh):
#   DIST_INSTALL_URL_OVERRIDE   space-separated URLs; attempt N uses the Nth (the last repeats).
#                               file:// URLs are allowed only through this override.
#   DIST_INSTALL_BACKOFF_BASE   seconds; delay before retry k is base * 2^(k-1) (default 2)
#   DIST_INSTALL_ATTEMPTS       attempts before giving up (default 5)
#   DIST_INSTALL_CARGO_TOML     path to the Cargo.toml to read cargo-dist-version from

set -euo pipefail

die() { echo "install-dist.sh: $*" >&2; exit 1; }
note() { echo "install-dist.sh: $*" >&2; }

[[ $# -eq 0 ]] || die "usage: $0 (no arguments)"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
manifest="${DIST_INSTALL_CARGO_TOML:-$here/../Cargo.toml}"
[[ -f "$manifest" ]] || die "Cargo.toml not found: $manifest"

version="$(sed -n 's/^cargo-dist-version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$manifest" | head -n1)"
[[ -n "$version" ]] || die "could not parse cargo-dist-version from $manifest"
case "$version" in
  *[!0-9A-Za-z.+-]*) die "unexpected characters in cargo-dist-version '$version'" ;;
esac

command -v curl >/dev/null 2>&1 || die "curl not found on PATH"

default_url="https://github.com/axodotdev/cargo-dist/releases/download/v${version}/cargo-dist-installer.sh"
urls="${DIST_INSTALL_URL_OVERRIDE:-$default_url}"
proto="=https"
[[ -n "${DIST_INSTALL_URL_OVERRIDE:-}" ]] && proto="=https,file"
attempts="${DIST_INSTALL_ATTEMPTS:-5}"
backoff="${DIST_INSTALL_BACKOFF_BASE:-2}"
bin="${CARGO_HOME:-$HOME/.cargo}/bin/dist"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# nth_url <n> — the nth space-separated URL, or the last one if n is past the end.
nth_url() {
  local n="$1" u last=""
  for u in $urls; do
    last="$u"
    n=$((n - 1))
    [[ $n -le 0 ]] && { echo "$u"; return; }
  done
  echo "$last"
}

# installed — $bin runs and reports the pinned version.
installed() {
  local out
  out="$("$bin" --version 2>&1)" || return 1
  case "$out" in
    *" $version"|*" $version "*) return 0 ;;
  esac
  note "$bin reports '$out', expected version $version"
  return 1
}

last_url=""
attempt=1
while [[ $attempt -le $attempts ]]; do
  url="$(nth_url "$attempt")"
  last_url="$url"
  note "attempt $attempt/$attempts: $url"
  rm -f "$work/installer.sh"
  if curl --proto "$proto" --tlsv1.2 -fsSL --connect-timeout 30 --max-time 300 \
       "$url" -o "$work/installer.sh" \
     && [[ -s "$work/installer.sh" ]] \
     && sh "$work/installer.sh" \
     && installed; then
    note "dist $version installed at $bin"
    exit 0
  fi
  if [[ $attempt -lt $attempts ]]; then
    delay=$((backoff * (1 << (attempt - 1))))
    note "attempt $attempt failed; retrying in ${delay}s"
    sleep "$delay"
  fi
  attempt=$((attempt + 1))
done

die "could not install dist $version after $attempts attempts (last URL: $last_url)"
