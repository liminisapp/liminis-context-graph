#!/usr/bin/env bash
# Tests for scripts/install-dist.sh (#980). Offline: file:// URLs and fake installers that write
# a fake `dist` into a temporary CARGO_HOME.
#
# Covers: install on the first attempt, retry after failed downloads, retry when the installer
# exits 0 without installing (the `| sh` failure this replaces), version pinning from Cargo.toml,
# and giving up after the configured attempts with the URL named.
#
# Run: scripts/test-install-dist.sh

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="$here/install-dist.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

failures=0
ok() { printf '  ok    %s\n' "$1"; }
bad() { printf '  FAIL  %s\n' "$1"; failures=$((failures + 1)); }

toml="$tmp/Cargo.toml"
printf '# cargo-dist-version = "9.9.9" in a comment must be ignored\n[workspace.metadata.dist]\ncargo-dist-version = "1.2.3"\n' >"$toml"

# fake_installer <file> <reported-version> — an installer that puts a `dist` printing that version
# into $CARGO_HOME/bin.
fake_installer() {
  cat >"$1" <<EOF
mkdir -p "\$CARGO_HOME/bin"
printf '#!/bin/sh\necho "cargo-dist $2"\n' >"\$CARGO_HOME/bin/dist"
chmod +x "\$CARGO_HOME/bin/dist"
EOF
}
fake_installer "$tmp/good.sh" 1.2.3
fake_installer "$tmp/wrong.sh" 1.2.4
printf 'exit 0\n' >"$tmp/noop.sh"

good="file://$tmp/good.sh"
wrong="file://$tmp/wrong.sh"
noop="file://$tmp/noop.sh"
missing="file://$tmp/does-not-exist.sh"

export DIST_INSTALL_CARGO_TOML="$toml"
export DIST_INSTALL_BACKOFF_BASE=0
unset DIST_INSTALL_URL_OVERRIDE DIST_INSTALL_ATTEMPTS

# run <urls> — fresh CARGO_HOME; leaves output in $tmp/out, status in $rc.
run() {
  rm -rf "$tmp/cargo"
  CARGO_HOME="$tmp/cargo" DIST_INSTALL_URL_OVERRIDE="$1" "$script" >"$tmp/out" 2>&1
  rc=$?
}
attempts_made() { grep -c '^install-dist.sh: attempt [0-9]*/' "$tmp/out"; }

echo "install:"
run "$good"
if [[ $rc -eq 0 && -x "$tmp/cargo/bin/dist" && "$(attempts_made)" -eq 1 ]]; then
  ok "first attempt installs dist"
else
  bad "first attempt (rc=$rc)"; cat "$tmp/out"
fi

echo "retry:"
run "$missing $missing $good"
if [[ $rc -eq 0 && "$(attempts_made)" -eq 3 ]]; then
  ok "two failed downloads, then success on attempt 3"
else
  bad "retry after failed downloads (rc=$rc)"; cat "$tmp/out"
fi

run "$noop $good"
if [[ $rc -eq 0 && "$(attempts_made)" -eq 2 ]]; then
  ok "installer exiting 0 without installing dist is retried"
else
  bad "retry after no-op installer (rc=$rc)"; cat "$tmp/out"
fi

echo "version pin:"
run "$wrong $good"
if [[ $rc -eq 0 && "$(attempts_made)" -eq 2 ]] && grep -q "expected version 1.2.3" "$tmp/out"; then
  ok "a dist reporting another version is not accepted"
else
  bad "version pin (rc=$rc)"; cat "$tmp/out"
fi

echo "give up:"
DIST_INSTALL_ATTEMPTS=3 run "$missing"
if [[ $rc -ne 0 && "$(attempts_made)" -eq 3 ]] && grep -q "after 3 attempts (last URL: $missing)" "$tmp/out"; then
  ok "fails after DIST_INSTALL_ATTEMPTS, naming the URL"
else
  bad "give up (rc=$rc)"; cat "$tmp/out"
fi

printf '[workspace.metadata.dist]\n' >"$tmp/no-version.toml"
DIST_INSTALL_CARGO_TOML="$tmp/no-version.toml" run "$good"
if [[ $rc -ne 0 ]] && grep -q "could not parse cargo-dist-version" "$tmp/out"; then
  ok "missing cargo-dist-version fails before any download"
else
  bad "missing version (rc=$rc)"; cat "$tmp/out"
fi

echo "repo pin:"
repo_version="$(sed -n 's/^cargo-dist-version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$here/../Cargo.toml" | head -n1)"
if [[ -n "$repo_version" ]] && ! grep -n 'cargo-dist/releases/download/v' "$here/../.github/workflows/release.yml" | grep -v "/v${repo_version}/" >/dev/null; then
  ok "release.yml names no cargo-dist version other than Cargo.toml's ($repo_version)"
else
  bad "release.yml and Cargo.toml disagree on the cargo-dist version"
  grep -n 'cargo-dist/releases/download/v' "$here/../.github/workflows/release.yml"
fi

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
