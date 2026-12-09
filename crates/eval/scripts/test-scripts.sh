#!/usr/bin/env bash
# Tests for the benchmark scripts' decision logic. Runs in seconds, needs no network, no
# API key, no local model server, and no built binary.
#
# WHY THIS EXISTS
#
#   These scripts gate a multi-hour, ~$92 run, and their guards had accumulated real logic
#   — completeness thresholds, per-leg replay decisions, cassette diagnosis, filename
#   contracts — with no automated coverage at all. Every check was verified by hand and the
#   scaffolding thrown away, so reviewers ended up functioning as the test suite: #278 took
#   seven review rounds, and roughly half the findings were introduced by the previous
#   round's fix. Rounding down a threshold, conflating "corrupt" with "duplicated", two
#   separate cases of DRY_RUN previewing something the run would not do, and an unvalidated
#   mode name are all things a test would have caught in seconds.
#
#   So the rule this file encodes: any guard that decides whether to spend money, or that
#   claims to preview what a run will do, gets a test here.
#
# Usage: crates/eval/scripts/test-scripts.sh

set -uo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PASS=0
FAIL=0

ok()   { PASS=$((PASS + 1)); printf '  \033[32mok\033[0m   %s\n' "$1"; }
bad()  { FAIL=$((FAIL + 1)); printf '  \033[31mFAIL\033[0m %s\n' "$1"; [ -n "${2:-}" ] && printf '       %s\n' "$2"; }

assert_eq() {
  local want="$1" got="$2" what="$3"
  if [ "$want" = "$got" ]; then ok "$what"; else bad "$what" "wanted [$want], got [$got]"; fi
}

assert_rc() {
  local want="$1" got="$2" what="$3"
  if [ "$want" = "$got" ]; then ok "$what"; else bad "$what" "wanted exit $want, got $got"; fi
}

assert_contains() {
  local needle="$1" hay="$2" what="$3"
  case "$hay" in
    *"$needle"*) ok "$what" ;;
    *) bad "$what" "expected to contain [$needle]" ;;
  esac
}

assert_not_contains() {
  local needle="$1" hay="$2" what="$3"
  case "$hay" in
    *"$needle"*) bad "$what" "should NOT contain [$needle]" ;;
    *) ok "$what" ;;
  esac
}

# --- fixtures ---------------------------------------------------------------------

WORKROOT="$(mktemp -d)"
trap 'chmod -R u+rwX "$WORKROOT" 2>/dev/null; rm -rf "$WORKROOT"' EXIT

# A cassette with n records, keys prefixed so two files can be made to differ or match.
make_cassette() {
  local path="$1" n="$2" prefix="${3:-k}"
  python3 -c "
import sys
p, n, pre = sys.argv[1], int(sys.argv[2]), sys.argv[3]
with open(p, 'w') as f:
    for i in range(n):
        f.write('{\"key\": \"%s%d\"}\n' % (pre, i))
" "$path" "$n" "$prefix"
}

# A repo-shaped directory: stub binary (so require_release_binary passes), ontology fixture.
make_fake_repo() {
  local root="$1"
  mkdir -p "$root/target/release" "$root/crates/core/tests/fixtures/real_corpus_wal"
  # Records its argv so tests can assert the binary was actually REACHED, and with which
  # flags. A stub that merely exits 0 lets an "this error is absent" assertion pass even when
  # the script crashed before invoking it — which is how a bash 3.2 empty-array crash on the
  # freeform and all-replay paths shipped past a green suite.
  cat > "$root/target/release/lcg-eval" <<'STUB'
#!/bin/sh
echo "STUB-INVOKED $*" >> "$(dirname "$0")/../../stub-argv.log"
# STUB_RC lets a test simulate lcg-eval refusing (nonzero exit); STUB_RECORDS=N makes the stub
# write N records to its --record-cassette path, as a real recording run would.
if [ -n "${STUB_RECORDS:-}" ]; then
  while [ $# -gt 0 ]; do
    case "$1" in
      --record-cassette)
        path="${2#*=}"; i=0
        while [ "$i" -lt "$STUB_RECORDS" ]; do
          printf '{"key": "r%d"}\n' "$i" >> "$path"; i=$((i + 1))
        done
        shift ;;
    esac
    shift
  done
fi
exit "${STUB_RC:-0}"
STUB
  chmod +x "$root/target/release/lcg-eval"
  echo "mode: strict" > "$root/crates/core/tests/fixtures/real_corpus_wal/ontology.yaml"
}

# Run 06 with a scratch WORK dir so the shared preamble's ownership check is satisfied and
# nothing leaks into /tmp/eval248.
run06() {
  local repo="$1"; shift
  env LCG_EVAL_REPO="$repo" LCG_EVAL_WORK="$WORKROOT/work" "$@" \
    "$HERE/06-ontology-matrix.sh" 2>&1
}

run04() {
  local repo="$1"; shift
  env LCG_EVAL_REPO="$repo" LCG_EVAL_WORK="$WORKROOT/work" "$@" \
    "$HERE/04-full-run.sh" 2>&1
}

run03b() {
  local repo="$1"; shift
  env LCG_EVAL_REPO="$repo" LCG_EVAL_WORK="$WORKROOT/work" "$@" \
    "$HERE/03b-record-baseline.sh" 2>&1
}

# shellcheck source=/dev/null
source "$HERE/_common.sh" >/dev/null 2>&1 || true

echo "== _common.sh: cassette_complete threshold =="
D="$WORKROOT/complete"; mkdir -p "$D"
make_cassette "$D/full.jsonl" 228
make_cassette "$D/at.jsonl" 206      # 206/228 = 90.4% -> pass
make_cassette "$D/below.jsonl" 205   # 205/228 = 89.9% -> must FAIL (this rounded through once)
make_cassette "$D/tiny.jsonl" 12
: > "$D/empty.jsonl"
cassette_complete "$D/full.jsonl";  assert_rc 0 $? "228/228 is complete"
cassette_complete "$D/at.jsonl";    assert_rc 0 $? "206/228 (90.4%) is complete"
cassette_complete "$D/below.jsonl"; assert_rc 1 $? "205/228 (89.9%) is NOT complete — no rounding down"
cassette_complete "$D/tiny.jsonl";  assert_rc 1 $? "12/228 is not complete"
cassette_complete "$D/empty.jsonl"; assert_rc 1 $? "empty file is not complete"
cassette_complete "$D/absent.jsonl"; assert_rc 1 $? "missing file is not complete"
assert_eq 228 "$(cassette_records "$D/full.jsonl")" "cassette_records counts records"
assert_eq 0 "$(cassette_records "$D/absent.jsonl")" "cassette_records on a missing file is 0"

# The corrupt-vs-duplicated cassette diagnosis formerly tested here via _common.sh's
# cassette_key_check now lives in lcg-eval itself (crates/core/src/cassette.rs's
# load_records, #279 FR-002/FR-003) — see its own unit tests (load_records_*) and
# crates/eval/src/plan.rs's tests for the guard-violation-level coverage.

echo "== _common.sh: backup_if_present =="
# sha256_of and the byte-identical-cassette-pair check it backed (both the pre-run guard
# formerly in this file's identity-check tests and 06's post-run "hosted cassettes came out
# identical" check) now live in lcg-eval itself (crates/eval/src/plan.rs's FR-004 guard for
# pre-existing cassette: backends, crates/eval/src/report.rs's
# validate_recorded_cassettes_distinct for freshly --record-cassette'd ones, #279) — see
# those modules' own unit tests for the guard-violation-level coverage.
B="$WORKROOT/bk"; mkdir -p "$B"; printf 'orig\n' > "$B/c.jsonl"
( cd "$B" && backup_if_present "c.jsonl" >/dev/null )
[ ! -e "$B/c.jsonl" ] && ok "backup_if_present moves the original aside" \
  || bad "backup_if_present moves the original aside"
assert_eq 1 "$(find "$B" -name 'c.jsonl.*.bak' | wc -l | tr -d ' ')" "backup lands under a .bak name"

echo "== 06: MODES contract =="
REPO1="$WORKROOT/repo1"; make_fake_repo "$REPO1"
out="$(run06 "$REPO1" MODES="" )"
assert_contains "MODES is empty" "$out" "explicit empty MODES is a no-op, not the default matrix"
assert_not_contains "capturing live" "$out" "empty MODES starts nothing"
out="$(run06 "$REPO1" MODES="Open strict" DRY_RUN=1)"
assert_contains "unknown mode 'Open'" "$out" "a typo'd mode is rejected"
assert_not_contains "REPLAY" "$out" "a typo'd mode prints no plan"
out="$(run06 "$REPO1" MODES="open" DRY_RUN=1)"
assert_contains "DRY_RUN: nothing executed" "$out" "a valid mode reaches the DRY_RUN summary"

echo "== 06: DRY_RUN needs no binary and no key =="
BARE="$WORKROOT/bare"; mkdir -p "$BARE"
out="$(run06 "$BARE" MODES="open" DRY_RUN=1)"
assert_contains "DRY_RUN: nothing executed" "$out" "DRY_RUN works with no release binary"
assert_not_contains "not found. Build it first" "$out" "DRY_RUN does not demand the binary"
out="$(run06 "$BARE" MODES="open")"
assert_contains "not found. Build it first" "$out" "a real run DOES demand the binary"

echo "== 06: report naming, incl. the empty-vs-unset contract =="
out="$(run06 "$REPO1" MODES="open" DRY_RUN=1)"
assert_contains "eval_report_266_noisefloor_open.json" "$out" "default report prefix"
assert_not_contains "eval_report_266_open.json " "$out" "does not use run_mode_matrix.sh's colliding name"
out="$(run06 "$REPO1" MODES="open" REPORT_PREFIX=myrun DRY_RUN=1)"
assert_contains "myrun_open.json" "$out" "custom REPORT_PREFIX is honoured"
out="$(run06 "$REPO1" MODES="open" REPORT_PREFIX= DRY_RUN=1)"
assert_contains "-> open.json" "$out" "explicitly-empty REPORT_PREFIX means unprefixed"

echo "== 06: per-leg resume decisions =="
REPO2="$WORKROOT/repo2"; make_fake_repo "$REPO2"
H="claude-haiku-4-5-20251001"
make_cassette "$REPO2/anthropic-open-baseline-$H.jsonl" 228 b
make_cassette "$REPO2/anthropic-open-candidate-$H.jsonl" 228 c
make_cassette "$REPO2/qwen3.6-27b-open.jsonl" 12 q      # truncated: the likeliest failure
out="$(run06 "$REPO2" MODES="open" DRY_RUN=1)"
assert_contains "baseline: REPLAY" "$out" "complete hosted leg replays"
assert_contains "candidate: REPLAY" "$out" "complete second hosted leg replays"
assert_contains "qwen: LIVE" "$out" "truncated leg is re-captured, not replayed as whole"
assert_not_contains "baseline: LIVE" "$out" "a truncated qwen leg does not discard the hosted legs"

echo "== 06: freeform reuses the #248 cassette names =="
REPO3="$WORKROOT/repo3"; make_fake_repo "$REPO3"
make_cassette "$REPO3/anthropic-$H.jsonl" 226 b
make_cassette "$REPO3/anthropic-$H.candidate.jsonl" 228 c
make_cassette "$REPO3/qwen3.6-27b.jsonl" 223 q
out="$(run06 "$REPO3" MODES="freeform" DRY_RUN=1)"
assert_eq 3 "$(printf '%s\n' "$out" | grep -c 'REPLAY')" "freeform replays all three legs"
assert_not_contains "anthropic-freeform-baseline" "$out" "freeform does not invent mode-segmented names"

# The identity/duplicate/corrupt-cassette abort-preview cases formerly tested here
# (identical hosted cassettes, a duplicate-keyed cassette, a corrupt cassette — each both
# in DRY_RUN and on a real invocation) moved to lcg-eval itself (#279 FR-002..FR-004) and
# are no longer previewable or enforceable by this script's stub binary; see
# crates/eval/src/plan.rs's test module for the Rust-side equivalents.

echo "== 06: ontology fixture required only when a mode needs it =="
REPO7="$WORKROOT/repo7"; make_fake_repo "$REPO7"
rm -f "$REPO7/crates/core/tests/fixtures/real_corpus_wal/ontology.yaml"
out="$(run06 "$REPO7" MODES="open" ANTHROPIC_API_KEY=dummy)"
assert_contains "ontology fixture not found" "$out" "a non-freeform mode requires the fixture"
out="$(run06 "$REPO7" MODES="freeform" ANTHROPIC_API_KEY=dummy)"
assert_not_contains "ontology fixture not found" "$out" "freeform does not require the fixture"

echo "== 06: LIMIT smoke path =="
REPO8="$WORKROOT/repo8"; make_fake_repo "$REPO8"
out="$(run06 "$REPO8" MODES="open" LIMIT=3 DRY_RUN=1)"
assert_contains "SMOKE RUN: first 3 chunks" "$out" "LIMIT announces itself as a smoke run"
assert_contains ".limit3" "$out" "smoke artifacts are suffixed so they cannot pass as full captures"
out="$(run06 "$REPO8" MODES="open" LIMIT=abc DRY_RUN=1)"
assert_contains "LIMIT must be a positive integer" "$out" "non-numeric LIMIT is rejected"
out="$(run06 "$REPO8" MODES="open" LIMIT=0 DRY_RUN=1)"
assert_contains "greater than 0" "$out" "LIMIT=0 is rejected"

# A smoke cassette must satisfy completeness against the LIMIT, not against 228 — and must
# never be read by a full run.
make_cassette "$REPO8/anthropic-open-baseline-$H.limit3.jsonl" 3 b
make_cassette "$REPO8/anthropic-open-candidate-$H.limit3.jsonl" 3 c
make_cassette "$REPO8/qwen3.6-27b-open.limit3.jsonl" 3 q
out="$(run06 "$REPO8" MODES="open" LIMIT=3 DRY_RUN=1)"
assert_eq 3 "$(printf '%s\n' "$out" | grep -c 'REPLAY')" "3-record cassettes are complete for LIMIT=3"
out="$(run06 "$REPO8" MODES="open" DRY_RUN=1)"
assert_not_contains "REPLAY" "$out" "a full run ignores smoke cassettes entirely"

# Freeform must not touch the #248 cassettes under LIMIT.
REPO9="$WORKROOT/repo9"; make_fake_repo "$REPO9"
make_cassette "$REPO9/anthropic-$H.jsonl" 226 b
make_cassette "$REPO9/anthropic-$H.candidate.jsonl" 228 c
make_cassette "$REPO9/qwen3.6-27b.jsonl" 223 q
out="$(run06 "$REPO9" MODES="freeform" LIMIT=3 DRY_RUN=1)"
assert_not_contains "anthropic-$H.jsonl " "$out" "a freeform smoke run does not read the #248 cassettes"
assert_contains ".limit3" "$out" "a freeform smoke run uses suffixed names"

echo "== 06: judge-mode cost is stated, not implied =="
out="$(run06 "$REPO1" MODES="open" DRY_RUN=1)"
assert_contains "04/05 default to 'reference'" "$out" "the differing judge-mode default is called out"
out="$(run06 "$REPO1" MODES="open" LCG_EVAL_JUDGE_MODE=reference DRY_RUN=1)"
assert_not_contains "includes pairwise" "$out" "no pairwise cost warning when reference is chosen"

echo "== 06: the binary is actually reached (bash 3.2 empty-array regression) =="
# macOS ships bash 3.2, where expanding an EMPTY array as "${arr[@]}" is an unbound-variable
# error under set -u (fixed in 4.4) — so it fails where the script is run and never on CI.
# ONT_ARGS is empty for freeform; RECORD is empty when every leg replays. Both crashed before
# invoking the binary, and nothing noticed because every reachability assertion here was
# "this error message is absent", which passes when the script dies of something else.
#
# These drive the REPLAY path deliberately: it needs no model server, so they are hermetic
# and behave identically on CI. It is also the only way to reach an empty RECORD at all (a
# live leg always records), while freeform gives an empty ONT_ARGS either way.
REPO_R1="$WORKROOT/reach1"; make_fake_repo "$REPO_R1"
make_cassette "$REPO_R1/anthropic-$H.jsonl" 228 b
make_cassette "$REPO_R1/anthropic-$H.candidate.jsonl" 228 c
make_cassette "$REPO_R1/qwen3.6-27b.jsonl" 228 q
rm -f "$REPO_R1/stub-argv.log"
out="$(run06 "$REPO_R1" MODES="freeform" ANTHROPIC_API_KEY=dummy)"
argv="$(cat "$REPO_R1/stub-argv.log" 2>/dev/null)"
assert_contains "STUB-INVOKED" "$argv" "freeform all-replay REACHES the binary (empty ONT_ARGS and RECORD)"
assert_not_contains "unbound variable" "$out" "no unbound-variable crash on freeform"
assert_not_contains "--ontology" "$argv" "freeform passes no --ontology flag"
assert_contains "--all" "$argv" "freeform passes the full-corpus scope"
assert_not_contains "--record-cassette" "$argv" "an all-replay run records nothing (empty RECORD)"

REPO_R2="$WORKROOT/reach2"; make_fake_repo "$REPO_R2"
make_cassette "$REPO_R2/anthropic-strict-baseline-$H.jsonl" 228 b
make_cassette "$REPO_R2/anthropic-strict-candidate-$H.jsonl" 228 c
make_cassette "$REPO_R2/qwen3.6-27b-strict.jsonl" 228 q
rm -f "$REPO_R2/stub-argv.log"
out="$(run06 "$REPO_R2" MODES="strict" ANTHROPIC_API_KEY=dummy)"
argv="$(cat "$REPO_R2/stub-argv.log" 2>/dev/null)"
assert_contains "--ontology-mode strict" "$argv" "strict passes its ontology mode"
assert_not_contains "unbound variable" "$out" "no unbound-variable crash on strict"

# The LIVE path additionally needs a reachable model server, which CI does not have. Run it
# when one is present so the dev machine still covers it; skip visibly rather than silently.
if curl -fsS --max-time 3 "http://127.0.0.1:${LCG_EVAL_PORT:-8765}/v1/models" >/dev/null 2>&1; then
  REPO_R3="$WORKROOT/reach3"; make_fake_repo "$REPO_R3"
  rm -f "$REPO_R3/stub-argv.log"
  out="$(run06 "$REPO_R3" MODES="freeform" ANTHROPIC_API_KEY=dummy)"
  argv="$(cat "$REPO_R3/stub-argv.log" 2>/dev/null)"
  assert_contains "STUB-INVOKED" "$argv" "freeform LIVE run reaches the binary"
  assert_contains "--record-cassette" "$argv" "a live run records its cassettes"
else
  ok "freeform LIVE run reaches the binary (skipped: no model server on this host)"
fi

echo "== 07-retrieval-eval.sh: guards =="
REPO_R7="$WORKROOT/retr7"
mkdir -p "$REPO_R7/target/release"
cat > "$REPO_R7/target/release/lcg-eval" <<'STUB'
#!/bin/sh
echo "STUB-INVOKED $*" >> "$(dirname "$0")/../../retr-argv.log"
exit 0
STUB
chmod +x "$REPO_R7/target/release/lcg-eval"

out="$(env LCG_EVAL_REPO="$REPO_R7" "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 1 "$rc" "07 refuses without a real embedder"
assert_contains "LCG_EVAL_EMBEDDER_HTTP" "$out" "07 names the missing embedder variable"
assert_not_contains "STUB-INVOKED" "$(cat "$REPO_R7/retr-argv.log" 2>/dev/null)" "07 does not reach the binary without an embedder"

out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 DRY_RUN needs no embedder"
argv="$(cat "$REPO_R7/retr-argv.log" 2>/dev/null)"
assert_contains "retrieval" "$argv" "07 DRY_RUN reaches the retrieval subcommand"
assert_contains "--dry-run" "$argv" "07 DRY_RUN passes --dry-run"
assert_not_contains "--embedder-http" "$argv" "07 DRY_RUN never starts anything needing an embedder"

out="$(env LCG_EVAL_REPO="$WORKROOT/nobin" "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 1 "$rc" "07 refuses when the lcg-eval binary is absent"

# --corpus selects a fixture (#788): v1 stays the default, v2 and any explicit directory work,
# an invalid path fails with exit 2 naming it, and nothing reaches the binary in that case.
for fx in retrieval retrieval-v2; do
  mkdir -p "$REPO_R7/crates/eval/fixtures/$fx"
  : > "$REPO_R7/crates/eval/fixtures/$fx/manifest.json"
  : > "$REPO_R7/crates/eval/fixtures/$fx/questions.jsonl"
done
: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 default corpus run succeeds"
argv="$(cat "$REPO_R7/retr-argv.log")"
assert_contains "--corpus $REPO_R7/crates/eval/fixtures/retrieval " "$argv" "07 without --corpus uses v1 (unchanged behaviour)"

: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "$REPO_R7/crates/eval/fixtures/retrieval-v2" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 --corpus <v2> dry run succeeds"
argv="$(cat "$REPO_R7/retr-argv.log")"
assert_contains "--corpus $REPO_R7/crates/eval/fixtures/retrieval-v2 " "$argv" "07 --corpus selects v2"
assert_contains "--dry-run" "$argv" "07 --corpus keeps the dry-run switch"

: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus="$REPO_R7/crates/eval/fixtures/retrieval-v2" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 --corpus=DIR form works"
: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_CORPUS="$REPO_R7/crates/eval/fixtures/retrieval-v2" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 LCG_EVAL_CORPUS works"
assert_contains "fixtures/retrieval-v2 " "$(cat "$REPO_R7/retr-argv.log")" "07 LCG_EVAL_CORPUS selects v2"
: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_CORPUS="$REPO_R7/nope" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "$REPO_R7/crates/eval/fixtures/retrieval" 2>&1)"; rc=$?
assert_rc 0 "$rc" "07 the --corpus flag wins over LCG_EVAL_CORPUS"

: > "$REPO_R7/retr-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "$REPO_R7/no/such/dir" 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 invalid --corpus fails with exit 2"
assert_contains "$REPO_R7/no/such/dir" "$out" "07 invalid --corpus names the path"
assert_not_contains "STUB-INVOKED" "$(cat "$REPO_R7/retr-argv.log")" "07 invalid --corpus spends nothing"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 --corpus without a value fails"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "" 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 --corpus with an empty value fails instead of selecting v1"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus= 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 --corpus= (empty) fails instead of selecting v1"
out="$(env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_CORPUS="" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 an empty LCG_EVAL_CORPUS fails instead of selecting v1"
out="$(env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --bogus 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 unknown argument fails"
assert_contains "--bogus" "$out" "07 unknown argument is named"

# A corpus that ships cassette.jsonl replays it by default; recording is opt-in; the two never mix.
: > "$REPO_R7/crates/eval/fixtures/retrieval-v2/cassette.jsonl"
: > "$REPO_R7/retr-argv.log"
env LCG_EVAL_REPO="$REPO_R7" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "$REPO_R7/crates/eval/fixtures/retrieval-v2" >/dev/null 2>&1
assert_contains "--replay-cassette $REPO_R7/crates/eval/fixtures/retrieval-v2/cassette.jsonl" "$(cat "$REPO_R7/retr-argv.log")" "07 replays the corpus's cassette sidecar by default"
: > "$REPO_R7/retr-argv.log"
env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_RECORD_CASSETTE="$WORKROOT/rec.jsonl" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" --corpus "$REPO_R7/crates/eval/fixtures/retrieval-v2" >/dev/null 2>&1
argv="$(cat "$REPO_R7/retr-argv.log")"
assert_contains "--record-cassette $WORKROOT/rec.jsonl" "$argv" "07 LCG_EVAL_RECORD_CASSETTE records"
assert_not_contains "--replay-cassette" "$argv" "07 recording never also replays the sidecar"
rm -f "$REPO_R7/crates/eval/fixtures/retrieval-v2/cassette.jsonl"

# Private mode needs an explicit output directory.
out="$(env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_PRIVATE=1 DRY_RUN=1 "$HERE/07-retrieval-eval.sh" 2>&1)"; rc=$?
assert_rc 2 "$rc" "07 LCG_EVAL_PRIVATE=1 requires LCG_EVAL_OUT"
assert_contains "LCG_EVAL_OUT" "$out" "07 private mode names the missing variable"
: > "$REPO_R7/retr-argv.log"
env LCG_EVAL_REPO="$REPO_R7" LCG_EVAL_PRIVATE=1 LCG_EVAL_OUT="$WORKROOT/priv-out" LCG_EVAL_JUDGE_CACHE="$WORKROOT/priv-cache.jsonl" DRY_RUN=1 "$HERE/07-retrieval-eval.sh" >/dev/null 2>&1
argv="$(cat "$REPO_R7/retr-argv.log")"
assert_contains "--private" "$argv" "07 private mode passes --private"
assert_contains "--judge-cache $WORKROOT/priv-cache.jsonl" "$argv" "07 private mode passes the judge cache"

echo "== 04: cassette coverage guard (#1031) =="
H=claude-haiku-4-5-20251001
REPO_C1="$WORKROOT/c1"; make_fake_repo "$REPO_C1"
make_cassette "$REPO_C1/anthropic-$H.jsonl" 228 b
make_cassette "$REPO_C1/qwen3.6-27b.jsonl" 25 q
out="$(run04 "$REPO_C1" ANTHROPIC_API_KEY=x)"; rc=$?
assert_rc 0 "$rc" "04 reaches lcg-eval with a partial cassette on disk (the key check is lcg-eval's)"
argv="$(cat "$REPO_C1/stub-argv.log")"
assert_contains "--min-coverage 90" "$argv" "04 asks lcg-eval to enforce 90% coverage by default"
assert_contains "--all" "$argv" "04 still requests the full corpus"

: > "$REPO_C1/stub-argv.log"
out="$(run04 "$REPO_C1" ANTHROPIC_API_KEY=x STUB_RC=1)"; rc=$?
assert_rc 1 "$rc" "04 fails when lcg-eval refuses"
assert_contains "03-capture-qwen.sh" "$out" "04 refusal points at the qwen step"
assert_contains "03b-record-baseline.sh" "$out" "04 refusal points at the baseline step"
assert_contains "LCG_EVAL_ALLOW_PARTIAL=1" "$out" "04 refusal names the override"

: > "$REPO_C1/stub-argv.log"
out="$(run04 "$REPO_C1" ANTHROPIC_API_KEY=x LCG_EVAL_ALLOW_PARTIAL=1)"; rc=$?
assert_rc 0 "$rc" "04 proceeds with LCG_EVAL_ALLOW_PARTIAL=1"
assert_not_contains "--min-coverage" "$(cat "$REPO_C1/stub-argv.log")" "04 override drops the coverage enforcement"
assert_contains "NOTE" "$out" "04 override says the shortfall is reported, not silenced"

# Pre-existing guards are unchanged: no key, and an empty cassette, both stop before the binary.
: > "$REPO_C1/stub-argv.log"
out="$(run04 "$REPO_C1" ANTHROPIC_API_KEY=)"; rc=$?
assert_rc 1 "$rc" "04 without ANTHROPIC_API_KEY fails"
: > "$REPO_C1/qwen3.6-27b.jsonl"
out="$(run04 "$REPO_C1" ANTHROPIC_API_KEY=x)"; rc=$?
assert_rc 1 "$rc" "04 with an empty cassette fails"
assert_contains "03b-record-baseline.sh" "$out" "04 empty-cassette message points at 03b"
assert_eq "" "$(cat "$REPO_C1/stub-argv.log")" "04 never reaches lcg-eval on those failures"

echo "== 03b: baseline recorder (#1031) =="
REPO_B1="$WORKROOT/b1"; make_fake_repo "$REPO_B1"
out="$(run03b "$REPO_B1" ANTHROPIC_API_KEY=)"; rc=$?
assert_rc 1 "$rc" "03b without ANTHROPIC_API_KEY fails fast"
assert_contains "ANTHROPIC_API_KEY" "$out" "03b names the missing key"
assert_eq "" "$(cat "$REPO_B1/stub-argv.log" 2>/dev/null)" "03b without a key never reaches lcg-eval"

REPO_B0="$WORKROOT/b0"; mkdir -p "$REPO_B0"
out="$(run03b "$REPO_B0" ANTHROPIC_API_KEY=x)"; rc=$?
assert_rc 1 "$rc" "03b without the release binary fails fast"

out="$(run03b "$REPO_B1" ANTHROPIC_API_KEY=x STUB_RECORDS=228)"; rc=$?
assert_rc 0 "$rc" "03b full recording succeeds"
argv="$(cat "$REPO_B1/stub-argv.log")"
assert_contains "--record-cassette baseline=anthropic-$H.jsonl" "$argv" "03b writes the name 04 reads"
assert_contains "--all" "$argv" "03b records the full corpus by default"
assert_not_contains "--judge-cache" "$argv" "03b passes no judge cache"
assert_not_contains "--output" "$argv" "03b writes no report"
assert_not_contains "--judge-mode" "$argv" "03b requests no judging"
assert_eq "1" "$(grep -c STUB-INVOKED "$REPO_B1/stub-argv.log")" "03b runs exactly one lcg-eval invocation"
assert_eq "1" "$(grep -o -- '--backend' "$REPO_B1/stub-argv.log" | wc -l | tr -d ' ')" "03b runs a single backend"
assert_eq "228" "$(cassette_records "$REPO_B1/anthropic-$H.jsonl")" "03b produced the cassette 04 expects"

# Re-running moves the existing cassette aside rather than appending to it.
out="$(run03b "$REPO_B1" ANTHROPIC_API_KEY=x STUB_RECORDS=228)"; rc=$?
assert_rc 0 "$rc" "03b re-run succeeds"
assert_contains "moved existing file aside" "$out" "03b backs up an existing baseline"
assert_eq "228" "$(cassette_records "$REPO_B1/anthropic-$H.jsonl")" "03b re-run did not double the cassette"
assert_eq "1" "$(ls "$REPO_B1"/anthropic-$H.jsonl.*.bak | wc -l | tr -d ' ')" "03b kept exactly one backup"

# A limited recording uses a distinct name, so 04 can never read it.
: > "$REPO_B1/stub-argv.log"
out="$(env LCG_EVAL_REPO="$REPO_B1" LCG_EVAL_WORK="$WORKROOT/work" ANTHROPIC_API_KEY=x STUB_RECORDS=5 "$HERE/03b-record-baseline.sh" 5 2>&1)"; rc=$?
assert_rc 0 "$rc" "03b LIMIT recording succeeds"
argv="$(cat "$REPO_B1/stub-argv.log")"
assert_contains "--limit 5" "$argv" "03b LIMIT passes --limit"
assert_contains "baseline=anthropic-$H.limit5.jsonl" "$argv" "03b LIMIT writes a .limitN name"
assert_eq "228" "$(cassette_records "$REPO_B1/anthropic-$H.jsonl")" "03b LIMIT leaves the full baseline untouched"
out="$(env LCG_EVAL_REPO="$REPO_B1" LCG_EVAL_WORK="$WORKROOT/work" ANTHROPIC_API_KEY=x "$HERE/03b-record-baseline.sh" abc 2>&1)"; rc=$?
assert_rc 1 "$rc" "03b rejects a non-numeric LIMIT"

# A recording that stops short is caught, not blessed.
REPO_B2="$WORKROOT/b2"; make_fake_repo "$REPO_B2"
out="$(run03b "$REPO_B2" ANTHROPIC_API_KEY=x STUB_RECORDS=20)"; rc=$?
assert_rc 1 "$rc" "03b fails a truncated full recording"

# The identity/duplicate-key-under-LIMIT guard cases formerly tested here, and the
# validate_report.py report-accounting cases, both moved to lcg-eval itself (#279
# FR-002..FR-006) — see crates/eval/src/plan.rs's and crates/eval/src/report.rs's test
# modules for the Rust-side equivalents (including the exact LIMIT=3/33%-error-rate case
# that used to falsely fail under the old proportion-based heuristic).

echo
if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mall %d checks passed\033[0m\n' "$PASS"
  exit 0
fi
printf '\033[31m%d of %d checks FAILED\033[0m\n' "$FAIL" "$((PASS + FAIL))"
exit 1
