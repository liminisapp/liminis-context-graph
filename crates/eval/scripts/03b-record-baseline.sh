#!/usr/bin/env bash
# Record the BASELINE cassette that 04-full-run.sh replays as its reference (#1031).
#
# COSTS REAL MONEY (one live hosted pass over the corpus) but makes NO judge calls: lcg-eval
# does not judge the reference against itself, and with a single backend there is nothing
# else to judge, so no judge cache or report is produced as a side effect.
#
# Order of the workflow:  03-capture-qwen.sh -> 03b-record-baseline.sh -> 04-full-run.sh
#
# Usage:
#   03b-record-baseline.sh          # full corpus -> anthropic-$HAIKU.jsonl (what 04 reads)
#   03b-record-baseline.sh 25       # first 25 chunks -> anthropic-$HAIKU.limit25.jsonl
#
# A LIMITED recording is written under a distinct .limitN name so it can never be mistaken
# for the full baseline -- the same convention 06-ontology-matrix.sh uses. (03 writes a
# smoke capture to the same name as a full one, which is how 04 once replayed a 25-chunk
# cassette over the whole corpus; 04 now refuses that, but a distinct name avoids it.)
#
# An existing cassette at the target name is moved aside first (append-never-truncate).
#
# NOT VALID FOR ONTOLOGY RUNS: no --ontology is passed, so the keys are the freeform ones
# 04 replays.

set -euo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/_common.sh"

HAIKU="${LCG_EVAL_HAIKU:-claude-haiku-4-5-20251001}"
LIMIT="${1:-}"

cd "$REPO"
require_release_binary

[ -n "${ANTHROPIC_API_KEY:-}" ] || die "ANTHROPIC_API_KEY is not set. Recording the
       hosted baseline needs it."

if [ -n "$LIMIT" ]; then
  case "$LIMIT" in
    ''|*[!0-9]*|0) die "LIMIT must be a positive integer, got '$LIMIT'" ;;
  esac
  CASSETTE="anthropic-$HAIKU.limit$LIMIT.jsonl"
  SCOPE=(--limit "$LIMIT")
  EXPECTED_CHUNKS="$LIMIT"
  echo "==> recording FIRST $LIMIT chunks -> $CASSETTE (smoke: 04 will not read this name)"
else
  CASSETTE="anthropic-$HAIKU.jsonl"
  SCOPE=(--all)
  EXPECTED_CHUNKS=228
  echo "==> recording FULL corpus -> $CASSETTE"
fi

backup_if_present "$CASSETTE"

echo "==> started $(date +%H:%M:%S); watch progress with:"
echo "    wc -l $CASSETTE"
echo

# One backend, so --reference defaults to it and nothing is judged. The JSON report goes to
# /dev/null: the cassette is the deliverable, and no --output / --judge-cache is passed.
"$BIN" \
  --backend "baseline=anthropic:model=$HAIKU" \
  --reference baseline \
  "${SCOPE[@]}" \
  --record-cassette "baseline=$CASSETTE" \
  > /dev/null

echo
echo "==> lcg-eval exited $(date +%H:%M:%S); validating the recording"

n="$(cassette_records "$CASSETTE")"
echo "    records: $n/$EXPECTED_CHUNKS"
[ "$n" -gt 0 ] || die "cassette is empty -- every call failed. Check the API key and model id."
cassette_complete "$CASSETTE" "$EXPECTED_CHUNKS" \
  || die "only $n of $EXPECTED_CHUNKS chunks recorded (<90%) -- do not use this cassette."

echo "    recording looks usable."
echo
echo "    cassette: $CASSETTE"
if [ -z "$LIMIT" ]; then
  echo "    next: 04-full-run.sh"
fi
