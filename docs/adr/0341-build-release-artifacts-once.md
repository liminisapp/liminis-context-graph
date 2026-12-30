# ADR-0341: Build Release Artifacts Once and Share Across the Test and E2E Jobs

**Status**: Accepted
**Date**: 2026-08-04
**Issues**: #341
**Amended by**: [ADR-1021](1021-one-feature-set-for-release-and-test-builds.md) — the test compile now reuses the release build (same feature set), the `test` job's post-suite checks moved to a sibling `post-test-checks` job, and the shipped binary is hash-checked end to end. `build-release` is still the only builder.

## Context

On a code-touching PR, six CI jobs each ran a full `cargo build --release` of the same
workspace at the same commit: `ci.yml`'s `test` job, plus the five jobs in
`real-corpus-e2e.yml` (`real-corpus-e2e`, `mcp-real-corpus-e2e`, `mcp-write-mutation-e2e`,
`mcp-admin-data-e2e`, `mcp-admin-lifecycle-e2e`). A seventh job, `ci.yml`'s `build-lbug`,
ran a narrower `cargo build --release -p lcg-core`, package-scoped and skipped outright
on a cache hit — not a full workspace build, and not counted among the six. ADR-0328 put
the five e2e jobs on the PR path, running in parallel with `test` specifically so they'd
add no latency to a PR's time-to-mergeable — but it also made them five more concurrent
readers of the shared `lbug-cache-*` key that `build-lbug` writes.

Issue #336 (2026-08-04, `main`) failed `mcp_real_corpus_e2e` with a `duplicate symbol:
antlr4::atn::ATNConfig::ATNConfig(...)` link error — the exact race `ci.yml`'s own header
comment already documented from an earlier incident (two jobs racing on the same cache
key, one linking against a half-written archive set). A re-run of the identical commit
went green. This is the empirical answer to ADR-0328's own FR-005 open question: yes,
adding five more concurrent cache readers aggravated the race, at least once.

Both problems (six redundant builds; five more racers on one cache key) share a root
cause: every one of those six jobs independently invoked `cargo build --release`,
producing near-identical, uncoordinated output.

## Decision

### 1. `build-release` is the workspace's one and only `cargo build --release` per run

A single job (replacing the old `build-lbug`) now performs `cargo build --release`
followed by `cargo test --release --no-run --message-format=json` — compiling every
integration test target, including the five e2e test binaries, without executing them.
This is the sole full-workspace compile in the entire CI run (FR-001/SC-001). It is also
now the *only* writer of the `lbug-cache-*` key (FR-003) — every job downstream of it
only restores build outputs, never builds them.

### 2. One mechanism (same-run artifacts), two different scopes

Both hand-offs use `actions/upload-artifact`/`download-artifact`, scoped differently to
what each consumer actually needs:

- **`test`** needs the *entire* compiled `target/release` tree — clippy and the R-003
  bench gate both operate over more than the six e2e binaries (`cargo fmt --check` does
  not need it, but runs in the same job). It downloads the whole tree from a same-run
  artifact (`release-build`) that `build-release` uploads.
- **The five e2e jobs** need exactly six binaries: their own compiled test executable
  plus the `liminis-context-graph` service binary. They get these from a separate,
  smaller same-run artifact (`e2e-artifacts`), scoped to a `target/release/e2e-artifacts/`
  staging directory that `build-release` populates by locating each test binary's
  cargo-hashed path via `cargo test --no-run`'s `--message-format=json` stream and
  copying it to a fixed name.

**Why not scope both hand-offs the same way?** Forcing everything through the same
six-binary scope means either transferring the full ~2.7GB tree to five jobs that only
need six binaries (violates FR-004, which explicitly forbids this), or giving `test`
only six binaries and making it recompile everything else (violates FR-001). FR-004's
own text names exactly the six binaries FR-002 lists as what the e2e jobs need — reading
it as scoped to those five jobs, not to `test`'s hand-off, is the only interpretation
under which FR-001 and FR-004 are simultaneously satisfiable.

**Why `actions/cache` was rejected for the `test` hand-off.** An earlier version of this
design used a run-scoped `actions/cache` key (`target-release-${{ github.run_id }}`) for
this specific transfer, reasoning that `github.run_id` makes it a strict
single-writer/single-reader pair within the run. That reasoning is correct as far as it
goes, but review caught a real cost it missed: this ~2.7GB payload is genuinely
single-use, yet a cache entry still counts against this repo's shared 10GB total
`actions/cache` quota — the same quota `lbug-cache-*` depends on staying warm. Enough
concurrent PR activity risks evicting `lbug-cache-*` ahead of its own schedule, or
evicting this very entry before `test` restores it (previously a hard failure, since the
restore used `fail-on-cache-miss: true`). Same-run artifacts don't share that quota and
expire on their own (`retention-days: 1`), so this hand-off can't contend with lbug's
cache regardless of concurrent CI volume, and needs no explicit cleanup step.

**Cross-job mtime normalization, required for the `test` hand-off to actually avoid
recompilation.** Cargo's freshness check for path-dependency crates (every crate in this
workspace) is mtime-based, not content-hash-based: a unit is stale if any source file's
mtime differs from what was recorded when its fingerprint was written. `actions/checkout`
does not preserve git commit timestamps — each job's checkout stamps files with that
job's own wall-clock checkout time. Since `test` checks out independently and strictly
*after* `build-release` finishes building, its sources would always read as newer than
the fingerprints recorded during `build-release`'s build, making cargo recompile the
entire workspace on every run regardless of how `target/release` was restored — silently
defeating FR-001 and tripping the FR-006 guard every time. Both `build-release` and
`test` run an identical `git ls-files -z | xargs -0 touch -d "@$(git log -1
--format=%ct)"` step right after checkout, stamping every tracked file to the commit's
own timestamp — a value that's identical and deterministic across both jobs' independent
checkouts, so the mtime comparison lines up and the restored build is recognized as
fresh. This requirement is unrelated to the cache-vs-artifact choice above; it applies
identically either way.

*(Amended, #657: this section is necessary but not sufficient, and its claim that the
normalization yields a cache hit was never verified by a working guard — see the #657
amendment below.)*

### 3. Bodily merge into `ci.yml`, not a `workflow_call` orchestrator

GitHub Actions' `needs:` and job-level artifact/cache dependencies only work between
jobs declared in the same workflow YAML file. A `workflow_call`-based orchestrator can
express `needs:` only at the *call* level — waiting for an entire called workflow, not
one job inside it. An orchestrator calling `ci.yml` and (the former) `real-corpus-e2e.yml`
separately could not let the five e2e jobs depend on just `build-release` without also
waiting on `test`'s full clippy/bench/fmt tail, which would delay the e2e signal well
past its current landing time — reintroducing exactly the regression FR-008 warns
against. Merging the job *definitions* bodily into one file is the only way to get
job-level dependency granularity, so `real-corpus-e2e.yml` is deleted and its five jobs
now live in `ci.yml`.

### 4. Every job gets the same log-grep recompile guard (FR-006/Story 4)

Each e2e job now only checks out the repo, downloads its two binaries, and runs the test
binary directly (e.g. `./target/release/e2e-artifacts/real_corpus_e2e --ignored`,
equivalent to what `cargo test ... -- --ignored` did before — everything after `--` was
already passed straight through to the same binary). Unlike `build-release`/`test`,
these jobs don't add an explicit `dtolnay/rust-toolchain@stable` step — but that alone is
*not* the structural guarantee an earlier version of this ADR claimed. `ubuntu-latest`
runner images ship a preinstalled Rust toolchain regardless of whether a workflow asks
for one, so `cargo`/`rustc` are on PATH in these jobs whether or not this workflow
installs them; a future change could still invoke `cargo build` here and it would run.

The actual guard is the same mechanism `test` already used, generalized from the
original FR-008 check (`grep -q "Compiling lbug "`, written when `test` did its own
`cargo build --release`) to `grep -q "Compiling "` against *any* crate: each of the six
jobs (`test` and the five e2e jobs) captures its own output to a log file and fails
loudly if a `Compiling` line appears anywhere in it. Since none of the six jobs builds
anything itself anymore, any `Compiling` line in that captured output means something —
a future change, a misconfigured step — recompiled workspace code after the shared
artifact was supposed to be the only source of binaries, not specifically lbug.

`RUST_TEST_THREADS=4` (set via `.cargo/config.toml`'s `[env]`, applied by cargo when it
spawns a process) does not apply when a test binary is invoked directly. Each e2e job
sets it explicitly as a step-level environment variable instead.

### 5. `build-lbug` is absorbed into `build-release`, not run alongside it

`build-lbug`'s only purpose was to populate the lbug cache ahead of `test`. Once
`build-release` runs `cargo build --release` unconditionally, it populates the same
cache as a side effect — running a separate `build-lbug` job concurrently would
reintroduce a second writer to the same key, exactly the race this ADR exists to
eliminate.

### 6. One shared classifier output, not two

`ci.yml`'s `changes` job now always applies the WAL-fixture `extra-deny-pattern` that
used to be `real-corpus-e2e.yml`-only, so a single `code_changed` output gates `test`,
`build-release`, and all five e2e jobs. This is a minor accepted inefficiency (a
WAL-fixture-only PR change now also runs `test`, which it doesn't strictly need) traded
for not threading two independently-computed classifier outputs through six downstream
jobs' `if:` conditions.

### 7. `workflow_dispatch` gains an `e2e_only` input

`real-corpus-e2e.yml` previously supported a standalone `workflow_dispatch` with no
`ci.yml` run to pair with. That capability is preserved via a new boolean
`e2e_only` input on `ci.yml`'s `workflow_dispatch`: when true, `test`'s `if:` adds
`!(github.event_name == 'workflow_dispatch' && inputs.e2e_only)`, so a manual
"e2e only" run still executes `build-release` (the e2e jobs depend on it) but skips
`test`'s own release-verification/clippy/fmt/bench tail.

### 8. `ci-failure-notify.yml`'s listener moves from "Real-Corpus E2E" to "CI"

The five e2e jobs used to live in their own top-level workflow specifically so they had
a distinct `workflow_run` identity independent of `ci.yml`'s required `test` job — a
`workflow_run` listener can't see through the bodily merge decided above. With
"Real-Corpus E2E" gone, the `workflows:` list is updated to `"CI"`. This is a deliberate
broadening, not just a rename: this listener now also fires for a post-merge failure of
`test` itself (release build, clippy, fmt, R-003 bench), which it never did before. A
`test` failure on `main` going unnoticed is arguably worse than the gap this widens, but
it is a real behavior change worth naming explicitly rather than treating as incidental.

## Consequences

- Exactly one full `cargo build --release` (plus one `cargo test --release --no-run`)
  runs per CI run, down from six independent `cargo build --release` invocations
  (FR-001/SC-001).
- The `lbug-cache-*` key retains its pre-existing single-writer-per-run property
  (`build-release`, like `build-lbug` before it, is the only job in a given run that
  writes it) — this PR does not change that write pattern, and FR-003/SC-002 is
  satisfied for the same reason it already was. What changes is the number of concurrent
  *readers* touching that key per run: previously `test` plus the five e2e jobs (six)
  all restored it; now only `build-release` itself does (one), since the e2e jobs get
  their binaries from `build-release`'s artifact instead and never touch the lbug cache.
  This shrinks the window in which a run's own restore could observe a different run's
  concurrent write, but the key itself is not run-scoped — a genuine cross-run
  write-write race (two different runs' `build-release` jobs cache-missing and writing
  the same key at once, the actual mechanism behind #336's observed overlap of the
  release build, a release PR's CI, and post-merge e2e) is not structurally eliminated by
  this change; it predates and survives it.
- The e2e jobs' pass/fail signal continues to land in parallel with `test`, not after it
  — `build-release`'s own compile cost is the same work `test` used to do itself, just
  relocated to run once instead of six times, so it does not add sequential latency
  ahead of the e2e jobs starting.
- `real-corpus-e2e.yml` no longer exists as a file; its five jobs are `ci.yml` jobs now.
  Anyone looking for that workflow by name (Actions UI, `workflow_run` listeners, local
  muscle memory) needs to look at "CI" instead.
- `ci-failure-notify.yml` now also opens/updates a tracking issue for a post-merge
  `test`-job failure on `main`, which it did not do before (see Decision 8).
- The exact measured artifact-transfer size (FR-004), `build-release`'s wall-clock
  duration, and the PR's own before/after time-to-mergeable delta (FR-007/SC-003) are
  recorded in this implementing PR's description from its own CI run, following the
  same pattern ADR-0328 used for its own timing claims.

## Alternatives Considered

- **(A) Make `test` the sole producer; `needs: test` on the five e2e jobs.** Literally
  satisfies "compiled at most once" with the smallest diff, but delays the e2e signal
  until after `test`'s full ~17-20 minute run (build + execution + eval guards + R-003
  bench + clippy + fmt) completes — landing the e2e signal *after* the PR is already
  mergeable instead of ~9 minutes *before*, as it does today. Rejected: violates FR-008's
  explicit instruction not to delay the e2e signal past its current landing time.
- **(B) A dedicated producer job feeding both `test` and the e2e jobs via one mechanism.**
  Runs into the same tension resolved in Decision 2: `test` needs the full tree, the e2e
  jobs need six binaries, and no single transfer mechanism serves both without violating
  either FR-001 or FR-004. Superseded by the two-mechanism split actually implemented.
- **(C) A restore-only `build-e2e-binaries` job compiling only what the e2e tests need,
  running in parallel with `test`'s own unchanged independent full build.** Preserves
  timing and eliminates the write-write race (same restore-only reasoning ADR-0328
  Decision 4 already validated), and would have been a legitimate reading of "compiled
  at most once" if two full-ish compiles were acceptable — but two compiles is not one,
  so it does not achieve FR-001/SC-001 the way the adopted design does. Rejected in
  favor of true single-build once the two-mechanism split (Decision 2) showed FR-001 and
  FR-004 could both be satisfied without it.
- **FR-009's fallback (distinct cache keys per writer, keep all six builds)**: not taken.
  Artifact/cache reuse across the merged workflow turned out feasible without the cost
  FR-009 anticipates paying for — see Decision 1-2. SC-005 (the fallback's success
  criterion) does not apply.

## References

- Issue #341
- #336 — the observed duplicate-symbol CI failure motivating this issue
- #328 / ADR-0328 — added the `pull_request` trigger and the five parallel e2e jobs this
  issue restructures; its FR-005 open question ("verify whether this aggravates the
  cache race") is answered by #336
- #322 / ADR-0322 — the docs-only fast path and shared `classify-changes` composite
  action, reused unchanged by the merged workflow
- ADR-0316 — confirms the R-003 bench step, not the release build, was the historical
  dominant CI cost; this change is not expected to move that number
- #298 / ADR-0298 — the post-merge failure notifier updated in Decision 8
- `.github/workflows/ci.yml` — the merged workflow implementing this decision

## Amendment (2026-09-30, issue #640)

The build job's display name changed from `build release artifacts` to `build (release profile)`;
its id `build-release` and role as the run's single release-profile build are unchanged. It now
`needs:` a cheap `lint` pre-gate, and `test` plus the six e2e jobs fail fast (cancel the run on
their own failure) while remaining parallel. The fmt, eval script guard and ML-deps steps moved
from `test` to `lint`. See ADR-0640.

## Amendment (2026-10-01, issue #657)

The `test` job was recompiling the whole workspace (~233 crates, ~9 of its ~11 minutes) on
every run, and the FR-006 guard reported "full cache hit" anyway. Two independent defects in the
guard/hand-off, and (found after the first fix) a second cause of the recompile itself.

**First cause of the missed reuse: the artifact had no `.fingerprint/`.** The
`release-build` upload did not set `include-hidden-files`, whose default in
`actions/upload-artifact@v7` is `false` (CI run 36911444513 logs it). That silently drops every
dot-prefixed path, which for `target/release/` means `.fingerprint/` — cargo's per-unit
freshness records — and `.cargo-lock`. With no fingerprints cargo treats every unit as dirty.
The fix is `include-hidden-files: true` on that upload, the same flag the
`lbug-extension-bundle` upload already needed (ADR-0559). The mtime-normalization section
above was an incomplete theory: it covers workspace path crates, but registry crates such as
`proc-macro2` and `libc` are not mtime-checked at all and could never have been rescued by it.
The normalization steps stay; they are necessary, not sufficient.

**Second cause: artifact extraction scrambles mtimes.** `include-hidden-files: true` alone did
not reach zero `Compiling` lines: with it in place the colour-safe guard still failed `test`
(131 `Compiling` lines, starting `proc-macro2`, `quote`). The `cargo test --release --no-run -v`
diagnostic (CI run 36936445915) printed the reason for each dirty unit, and every leading one
is `StaleDependency`:

```
Dirty proc-macro2 v1.0.106: the dependency `proc-macro2` was rebuilt (…190.260s, 9ms after last build at …190.251s)
Dirty syn v2.0.117: the dependency `proc-macro2` was rebuilt
Dirty cc v1.2.62: the dependency `shlex` was rebuilt (…212.502s, 5s after last build at …207.883s)
```

`actions/download-artifact` does not preserve mtimes: every file is stamped with the moment it
was extracted, so a dependency's output and its dependents' fingerprint files differ by
milliseconds to seconds, in whatever order they were unpacked. Cargo treats a dependency whose
output is newer than the dependent's as rebuilt and cascades that through the whole graph, so
one unlucky pair at the bottom (`proc-macro2`, `libc`) dirties everything above it. The fix is a
`test` step after the download that stamps every file under `target/release` with one identical
mtime (`find target/release -exec touch -h -d "@$ts" {} +`): nothing is then newer than
anything else, while it is still newer than the commit-time-stamped workspace sources and the
registry sources, so `rerun-if-changed` and dep-info source comparisons stay fresh. This was
the contingency the Plan named for an extraction-mtime effect. **Status: confirmed.** CI run
36940116660 (commit `8c650a2f`, with `.fingerprint/` restored and this step, and nothing
else): `test`'s `cargo test --release` printed **0 `Compiling` lines**, `Finished release
profile in 0.13s`, the step took **2m 23s** (about 11 min before), the colour-safe guard passed,
the diagnostic read `Compiling lines: 0  Dirty lines: 0`, and every job succeeded with none
cancelled.

**A falsified hypothesis, recorded so it is not retried.** The first attempt at this second
cause was that build-script `rerun-if-changed` paths into a freshly unpacked `~/.cargo/registry`
were newer than the restored build-script outputs, and `test` was made to `cargo fetch` and stamp
`registry/src` to the commit time. Run 36936445915, which had that stamp, still recompiled 131
units, and it showed the registry sources were never the problem: `proc-macro2`'s `build.rs`
already carried mtime 2006 (crates.io tarballs preserve their own), older than the restored
output both before and after the stamp, and the dirty reasons are dependency rebuilds, not
build-script reruns. The step was removed, and the confirming run above ran without it, so
the registry stamp is not needed.

**Diagnosing a recompile.** `CARGO_LOG=cargo::core::compiler::fingerprint=info` printed zero
lines on the CI toolchain (rustc/cargo 1.99) in a step that recompiled 130+ crates, while it
works on cargo 1.95, so do not rely on it. Run `cargo test --release --no-run -v` and read the
`Dirty <unit>: <reason>` status lines, which are stable CLI output; and treat "recompiled but
no reason captured" as an error, because a silent zero must never read as "no dirty units".
The temporary step that did this (`TEMP #657`) was removed before merge.

**Latent coupling.** Fingerprints embed absolute paths. The reuse works because `build-release`
and `test` both run on `ubuntu-latest` with the same `/home/runner/work/<repo>/<repo>` checkout
and the same `CARGO_HOME`. Changing either runner layout would silently bring the recompile back
— the (now working) guard is what would show it.

**Why the guard was blind: ANSI colour.** `dtolnay/rust-toolchain` exports
`CARGO_TERM_COLOR=always` via `$GITHUB_ENV`, so cargo's output in CI is coloured, and cargo
styles the status word separately from the rest of the line:
`ESC[1mESC[92m   CompilingESC[0m proc-macro2`. A colour **reset sits between `Compiling` and the
following space**, so `grep -q "Compiling "` could never match real output. Its only matches in
that run were the runner echoing the step's own script text. A guard that cannot fail is worse
than none, so it is now `scripts/assert-no-compiling.sh <log>`: it strips CSI sequences, then
matches `^[[:space:]]*Compiling([[:space:]]|$)` — independent of colour settings and of a
trailing space, and anchored so echoed script text cannot false-match. It is used by `test` and
all six e2e jobs (whose guards were vacuous rather than wrong: they run prebuilt binaries), and
`scripts/test-assert-no-compiling.sh` (run in the `lint` job) asserts it on synthetic coloured,
plain and clean logs, plus a negative control showing the old pattern misses the coloured one.
`test`'s `cargo test --release` also sets `CARGO_TERM_COLOR=never` so its log stays greppable
by humans; the guard does not depend on that.

**FR-005 demonstration.** The workflow uses `cancel-in-progress`, so a deliberately red
pre-fix run cannot be relied on to survive to `test`'s guard step, and a stage must not wait on
CI. The equivalent demonstration is the self-test's coloured-log and negative-control cases
(byte-for-byte the sequence from run 36911444513), which run on every push.

**Unchanged:** `build-release` remains the only full compile and only `lbug-cache-*` writer; the
e2e artifact is still six binaries; the same tests, clippy, R-003 gate and linkage assertion run.

**Amendment (#1058, ADR-1021).** One job now builds without restoring `build-release`'s output: the
`paused-time` job compiles lcg-core and tokio's closure with the `paused-time-tests` feature in the debug
profile. That is a different feature set, so nothing in `target/release` could be reused by it, and
keeping the build in `build-release` put it on the critical path. It runs in parallel with `build-release`
(it does not wait for it), uses no cached `target/`, and fetches the lbug prebuilt with retries (ADR-0690).
Every other job still takes its binaries from `build-release`.
