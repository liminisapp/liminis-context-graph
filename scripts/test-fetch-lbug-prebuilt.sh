#!/usr/bin/env bash
# Tests for scripts/fetch-lbug-prebuilt.sh (#690). Offline: file:// URLs and synthetic archives.
#
# Covers the retry contract (SC-001), the fail-fast-naming-the-URL contract (SC-004), the cache
# hit path (SC-002), and the key shape that must match lbug's build.rs prebuilt_cache_key().
# For the Windows .zip it also covers both extractors (#1083): `unzip`, and Windows' bsdtar with
# unzip hidden. Off Windows bsdtar is a stand-in that checks how it is called; only a Windows run
# proves the real one. No zip case is ever skipped. Off Windows the test needs `unzip` installed.
#
# Run: scripts/test-fetch-lbug-prebuilt.sh
# Portable to Linux, macOS (Bash 3.2) and Git Bash on Windows (#1083).

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="$here/fetch-lbug-prebuilt.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

windows=0
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) windows=1 ;; esac

# Git's curl is a native program: it needs file:///C:/... rather than an MSYS /tmp/... path. The
# override list is split on whitespace, so spaces are encoded.
if [ $windows -eq 1 ]; then url_base="file:///$(cygpath -m "$tmp")"; else url_base="file://$tmp"; fi
url_base="${url_base// /%20}"

echo "tools: unzip=$(command -v unzip || echo none) zip=$(command -v zip || echo none)"

# Off Windows the default zip case and the stand-in tar.exe both extract with unzip.
if [ $windows -eq 0 ] && ! command -v unzip >/dev/null 2>&1; then
  echo "FAIL  unzip is required to run this self-test off Windows; install it and re-run" >&2
  exit 1
fi

failures=0
ok() { printf '  ok    %s\n' "$1"; }
bad() { printf '  FAIL  %s\n' "$1"; failures=$((failures + 1)); }

# Synthetic archive with the flat layout the upstream tarballs use.
mkdir "$tmp/src"
printf 'lib' >"$tmp/src/liblbug.a"
printf 'lib' >"$tmp/src/lbug.lib"
printf 'h' >"$tmp/src/lbug.h"
printf 'hpp' >"$tmp/src/lbug.hpp"
tar -czf "$tmp/good.tar.gz" -C "$tmp/src" liblbug.a lbug.h lbug.hpp
mkdir "$tmp/empty-src"
: >"$tmp/empty-src/liblbug.a"
printf 'h' >"$tmp/empty-src/lbug.h"
printf 'hpp' >"$tmp/empty-src/lbug.hpp"
tar -czf "$tmp/empty-lib.tar.gz" -C "$tmp/empty-src" liblbug.a lbug.h lbug.hpp
printf 'not a tarball' >"$tmp/garbage.tar.gz"

cfg="$tmp/config.toml"
printf '# LBUG_VERSION = "9.9.9" in a comment must be ignored\n[env]\nLBUG_VERSION = "1.2.3"\n' >"$cfg"

export LBUG_FETCH_CONFIG="$cfg"
export LBUG_FETCH_BACKOFF_BASE=0
unset GITHUB_ENV LBUG_FETCH_URL_OVERRIDE LBUG_FETCH_ATTEMPTS LBUG_FETCH_UNZIP

# run <triple> <cache> — leaves stdout+stderr in $tmp/out, status in $rc.
run() {
  "$script" "$1" "$2" >"$tmp/out" 2>&1
  rc=$?
}

good="$url_base/good.tar.gz"
missing="$url_base/does-not-exist.tar.gz"

echo "fetch + key shape:"
rm -rf "$tmp/c1"
LBUG_FETCH_URL_OVERRIDE="$good" run aarch64-apple-darwin "$tmp/c1"
if [ $rc -eq 0 ] && [ -s "$tmp/c1/version-1.2.3-macos-aarch64/lib/liblbug.a" ]; then
  ok 'macOS: key is version-<v>-<os>-<arch>, version parsed past the comment'
else bad "macOS fetch (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c2"
LBUG_FETCH_URL_OVERRIDE="$good" run x86_64-unknown-linux-gnu "$tmp/c2"
if [ $rc -eq 0 ] && [ -s "$tmp/c2/version-1.2.3-linux-x86_64-compat/lib/liblbug.a" ] && [ ! -e "$tmp/c2/version-1.2.3-linux-x86_64" ]; then
  ok 'linux x86_64: key carries the -compat suffix'
else bad "linux x86_64 fetch (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c2b"
LBUG_FETCH_URL_OVERRIDE="$good" run aarch64-unknown-linux-gnu "$tmp/c2b"
if [ $rc -eq 0 ] && [ -s "$tmp/c2b/version-1.2.3-linux-aarch64-compat/lib/liblbug.a" ]; then
  ok 'linux aarch64: key carries the -compat suffix'
else bad "linux aarch64 fetch (rc=$rc): $(cat "$tmp/out")"; fi

# Synthetic zip. Windows usually has no `zip`, so build it with the built-in bsdtar there.
wintar="${SYSTEMROOT:-}/System32/tar.exe"
build_zip() { # <out>
  if command -v zip >/dev/null 2>&1; then
    (cd "$tmp/src" && zip -q "$1" lbug.lib lbug.h lbug.hpp)
  elif [ $windows -eq 1 ] && [ -x "$wintar" ]; then
    "$wintar" -a -cf "$(cygpath -w "$1")" -C "$(cygpath -w "$tmp/src")" lbug.lib lbug.h lbug.hpp
  else
    return 1
  fi
}
build_zip "$tmp/good.zip" || bad "cannot build good.zip (need zip, or Windows' System32/tar.exe)"
printf 'not a zip' >"$tmp/garbage.zip"
mkdir "$tmp/empty-root"

# Off Windows, stand in for cygpath and $SYSTEMROOT/System32/tar.exe. The fake tar insists on the
# WIN: prefix, which only a `cygpath -w` conversion adds, and logs its arguments.
if [ $windows -eq 0 ]; then
  mkdir -p "$tmp/fake/bin" "$tmp/fake/root/System32"
  cat >"$tmp/fake/bin/cygpath" <<'EOS'
#!/usr/bin/env bash
case "$1" in
  -w) printf 'WIN:%s\n' "$2" ;;
  -m) printf '%s\n' "$2" ;;
  *) exit 1 ;;
esac
EOS
  cat >"$tmp/fake/root/System32/tar.exe" <<'EOS'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_TAR_LOG"
[ "$1" = -xf ] && [ "$3" = -C ] || exit 2
case "$2" in WIN:*) ;; *) exit 2 ;; esac
case "$4" in WIN:*) ;; *) exit 2 ;; esac
exec unzip -q -o "${2#WIN:}" -d "${4#WIN:}"
EOS
  chmod +x "$tmp/fake/bin/cygpath" "$tmp/fake/root/System32/tar.exe"
fi

# run_nounzip <triple> <cache> — like run, with unzip hidden so the fallback extractor is used.
run_nounzip() {
  if [ $windows -eq 1 ]; then
    LBUG_FETCH_UNZIP=no-such-unzip run "$@"
  else
    : >"$tmp/tar.log"
    LBUG_FETCH_UNZIP=no-such-unzip SYSTEMROOT="$tmp/fake/root" FAKE_TAR_LOG="$tmp/tar.log" \
      PATH="$tmp/fake/bin:$PATH" run "$@"
  fi
}

# run_noextractor <triple> <cache> — neither unzip nor the Windows fallback. The stand-in cygpath
# stays on PATH (on Windows the dir does not exist), so only the missing tar.exe can stop the script.
run_noextractor() {
  LBUG_FETCH_UNZIP=no-such-unzip SYSTEMROOT="$tmp/empty-root" PATH="$tmp/fake/bin:$PATH" run "$@"
}

if command -v unzip >/dev/null 2>&1; then default_extractor="with unzip"; else default_extractor="System32/tar.exe"; fi
rm -rf "$tmp/c2c"
LBUG_FETCH_URL_OVERRIDE="$url_base/good.zip" run x86_64-pc-windows-msvc "$tmp/c2c"
if [ $rc -eq 0 ] && [ -s "$tmp/c2c/version-1.2.3-windows-x86_64/lib/lbug.lib" ] \
   && grep -qF "$default_extractor" "$tmp/out"; then
  ok 'windows: zip extracted, lbug.lib expected, no variant suffix'
else bad "windows fetch (rc=$rc): $(cat "$tmp/out")"; fi

# Both extractors available: unzip wins. On Windows the case above covers this when unzip exists;
# elsewhere the fallback has to be offered through the stand-in.
if [ $windows -eq 0 ]; then
  rm -rf "$tmp/c2d"
  : >"$tmp/tar.log"
  SYSTEMROOT="$tmp/fake/root" FAKE_TAR_LOG="$tmp/tar.log" PATH="$tmp/fake/bin:$PATH" \
    LBUG_FETCH_URL_OVERRIDE="$url_base/good.zip" run x86_64-pc-windows-msvc "$tmp/c2d"
  if [ $rc -eq 0 ] && grep -qF 'with unzip' "$tmp/out" && [ ! -s "$tmp/tar.log" ]; then
    ok 'windows: unzip preferred when the fallback is available too'
  else bad "extractor preference (rc=$rc): $(cat "$tmp/out")"; fi
fi

echo "zip without unzip (#1083):"
# The extraction paths come from TMPDIR, which macOS `mktemp -d` ignores: there only the cache dir
# has spaces. Linux and Git Bash honour it.
mkdir "$tmp/tmp dir"
TMPDIR="$tmp/tmp dir" LBUG_FETCH_URL_OVERRIDE="$url_base/good.zip" \
  run_nounzip x86_64-pc-windows-msvc "$tmp/cache dir"
lib="$tmp/cache dir/version-1.2.3-windows-x86_64/lib"
used="$(sed -n 's/^.* extracting [^ ]* with //p' "$tmp/out" | tail -n1)"
stand_in=""
logged=1
if [ $windows -eq 0 ]; then
  stand_in=" (stand-in)"
  [ -s "$tmp/tar.log" ] || logged=0
fi
if [ $rc -eq 0 ] && [ -s "$lib/lbug.lib" ] && [ -s "$lib/lbug.h" ] && [ -s "$lib/lbug.hpp" ] \
   && grep -qF 'System32/tar.exe' "$tmp/out" && [ $logged -eq 1 ]; then
  ok "no unzip, paths with spaces: extracted with $used$stand_in"
else bad "no unzip (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c10"
LBUG_FETCH_URL_OVERRIDE="$url_base/garbage.zip $url_base/good.zip" run_nounzip x86_64-pc-windows-msvc "$tmp/c10"
if [ $rc -eq 0 ] && [ -s "$tmp/c10/version-1.2.3-windows-x86_64/lib/lbug.lib" ] \
   && grep -q 'attempt 2/5' "$tmp/out" && grep -qF 'System32/tar.exe' "$tmp/out"; then
  ok 'no unzip: corrupt zip on attempt 1 is retried'
else bad "no unzip, retry (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c11"
LBUG_FETCH_URL_OVERRIDE="$url_base/garbage.zip" LBUG_FETCH_ATTEMPTS=2 run_nounzip x86_64-pc-windows-msvc "$tmp/c11"
if [ $rc -ne 0 ] && grep -qF "could not fetch $url_base/garbage.zip after 2 attempts" "$tmp/out" \
   && grep -qF 'System32/tar.exe' "$tmp/out" && [ ! -e "$tmp/c11/version-1.2.3-windows-x86_64/lib" ]; then
  ok 'no unzip: every attempt corrupt, non-zero, leaves no partial lib dir'
else bad "no unzip, all-fail (rc=$rc): $(cat "$tmp/out")"; fi

echo "no extractor at all (#1083):"
rm -rf "$tmp/c12"
LBUG_FETCH_URL_OVERRIDE="$url_base/good.zip" run_noextractor x86_64-pc-windows-msvc "$tmp/c12"
if [ $rc -ne 0 ] && grep -qF "neither unzip nor Windows' \$SYSTEMROOT/System32/tar.exe" "$tmp/out" \
   && ! grep -q 'attempt ' "$tmp/out" && [ ! -e "$tmp/c12/version-1.2.3-windows-x86_64/lib" ]; then
  ok 'dies before downloading, naming both extractors'
else bad "no extractor (rc=$rc): $(cat "$tmp/out")"; fi

LBUG_FETCH_URL_OVERRIDE="$url_base/does-not-exist.zip" LBUG_FETCH_ATTEMPTS=1 \
  run_noextractor x86_64-pc-windows-msvc "$tmp/c10"
if [ $rc -eq 0 ] && grep -q 'cache hit, no download' "$tmp/out"; then
  ok 'complete cache entry needs no extractor'
else bad "no extractor, cache hit (rc=$rc): $(cat "$tmp/out")"; fi

echo "retry (SC-001):"
rm -rf "$tmp/c3"
LBUG_FETCH_URL_OVERRIDE="$missing $good" run aarch64-apple-darwin "$tmp/c3"
if [ $rc -eq 0 ] && [ -s "$tmp/c3/version-1.2.3-macos-aarch64/lib/lbug.h" ] && grep -q 'attempt 2/5' "$tmp/out"; then
  ok 'bad URL on attempt 1, attempt 2 succeeds'
else bad "retry (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c3b"
LBUG_FETCH_URL_OVERRIDE="$url_base/garbage.tar.gz $good" run aarch64-apple-darwin "$tmp/c3b"
if [ $rc -eq 0 ] && grep -q 'attempt 2/5' "$tmp/out"; then
  ok 'corrupt archive on attempt 1 is a failed attempt, not a success'
else bad "corrupt archive (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c3c"
LBUG_FETCH_URL_OVERRIDE="$url_base/empty-lib.tar.gz $good" run aarch64-apple-darwin "$tmp/c3c"
if [ $rc -eq 0 ] && [ -s "$tmp/c3c/version-1.2.3-macos-aarch64/lib/liblbug.a" ]; then
  ok 'zero-byte library on attempt 1 is a failed attempt'
else bad "empty library (rc=$rc): $(cat "$tmp/out")"; fi

echo "fail fast (SC-004):"
rm -rf "$tmp/c4"
LBUG_FETCH_URL_OVERRIDE="$missing" LBUG_FETCH_ATTEMPTS=3 run aarch64-apple-darwin "$tmp/c4"
if [ $rc -ne 0 ] && grep -qF "could not fetch $missing after 3 attempts" "$tmp/out" \
   && [ ! -e "$tmp/c4/version-1.2.3-macos-aarch64/lib" ]; then
  ok 'all attempts fail: non-zero, names the URL, leaves no partial lib dir'
else bad "all-fail (rc=$rc): $(cat "$tmp/out")"; fi

echo "cache (SC-002):"
LBUG_FETCH_URL_OVERRIDE="$missing" LBUG_FETCH_ATTEMPTS=1 run aarch64-apple-darwin "$tmp/c1"
if [ $rc -eq 0 ] && grep -q 'cache hit, no download' "$tmp/out" && ! grep -q 'attempt 1' "$tmp/out"; then
  ok 'complete cache entry short-circuits with no download'
else bad "cache hit (rc=$rc): $(cat "$tmp/out")"; fi

rm -rf "$tmp/c5"
mkdir -p "$tmp/c5/version-1.2.3-macos-aarch64/lib"
: >"$tmp/c5/version-1.2.3-macos-aarch64/lib/liblbug.a"
LBUG_FETCH_URL_OVERRIDE="$good" run aarch64-apple-darwin "$tmp/c5"
if [ $rc -eq 0 ] && [ -s "$tmp/c5/version-1.2.3-macos-aarch64/lib/liblbug.a" ] && grep -q 'incomplete' "$tmp/out"; then
  ok 'truncated cache entry is discarded and re-fetched'
else bad "truncated cache (rc=$rc): $(cat "$tmp/out")"; fi

echo "GITHUB_ENV export:"
rm -rf "$tmp/c6"; : >"$tmp/ghenv"
GITHUB_ENV="$tmp/ghenv" LBUG_FETCH_URL_OVERRIDE="$good" run aarch64-apple-darwin "$tmp/c6"
want="$(cd "$tmp/c6" && pwd)"
if [ $windows -eq 1 ]; then want="$(cygpath -m "$want")"; fi
if [ $rc -eq 0 ] && grep -qxF "LBUG_PREBUILT_CACHE_DIR=$want" "$tmp/ghenv"; then
  ok 'writes an absolute LBUG_PREBUILT_CACHE_DIR'
else bad "GITHUB_ENV (rc=$rc): $(cat "$tmp/ghenv")"; fi

echo "loud failures:"
run riscv64-unknown-linux-gnu "$tmp/c7"
if [ $rc -ne 0 ] && grep -q "no liblbug prebuilt mapping for target 'riscv64" "$tmp/out"; then
  ok 'unmapped triple dies'
else bad "unmapped triple (rc=$rc): $(cat "$tmp/out")"; fi

printf '[env]\nOTHER = "x"\n' >"$tmp/noversion.toml"
LBUG_FETCH_CONFIG="$tmp/noversion.toml" run aarch64-apple-darwin "$tmp/c8"
if [ $rc -ne 0 ] && grep -q 'could not parse LBUG_VERSION' "$tmp/out"; then
  ok 'missing LBUG_VERSION dies instead of fetching latest'
else bad "missing version (rc=$rc): $(cat "$tmp/out")"; fi

echo "the real config parses:"
LBUG_FETCH_CONFIG="$here/../.cargo/config.toml" LBUG_FETCH_URL_OVERRIDE="$missing" LBUG_FETCH_ATTEMPTS=1 \
  run aarch64-apple-darwin "$tmp/c9"
# Same expression as the fetch script, so a CRLF checkout cannot leave a \r in $real.
real="$(sed -n 's/^LBUG_VERSION[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$here/../.cargo/config.toml" | head -n1)"
if [ -n "$real" ] && grep -q "after 1 attempts (target aarch64-apple-darwin, LBUG_VERSION $real)" "$tmp/out"; then
  ok "repo .cargo/config.toml yields LBUG_VERSION $real"
else bad "real config (rc=$rc): $(cat "$tmp/out")"; fi

if [ $failures -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
