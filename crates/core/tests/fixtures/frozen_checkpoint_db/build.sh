#!/bin/sh
# Runs inside a Linux aarch64 container. See README.md.
#   /fx  this directory (read-only)
#   /rel the unpacked lcg-service-aarch64-unknown-linux-gnu directory of release v0.25.0 (read-only)
#   /out where the two tarballs are written
set -eu
apt-get update -qq >/dev/null
apt-get install -y -qq gcc libc6-dev python3 libssl3 >/dev/null 2>&1 || apt-get install -y -qq gcc libc6-dev python3 libssl3t64 >/dev/null
mkdir -p /w2/bin /w2/old-ext
cp /rel/liminis-context-graph /w2/bin/
cp -R /rel/.lbdb /w2/old-ext/
gcc -shared -fPIC -O2 -o /w2/kill_on_remove.so /fx/kill_on_remove.c -ldl
python3 -B /fx/build.py /w2/bin/liminis-context-graph /w2/old-ext /w2/kill_on_remove.so /out
