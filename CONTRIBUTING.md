# Contributing to Liminis Context Graph

Thanks for your interest in contributing. This project is pre-1.0 and the maintainer cannot promise active review SLAs, but well-scoped contributions are welcome.

## Filing issues

Use the GitHub issue templates:

- **Bug report** — reproduction steps, expected/actual behaviour, environment.
- **Feature request** — problem statement, proposed solution, acceptance criteria.

Both templates are in [`.github/ISSUE_TEMPLATE/`](.github/ISSUE_TEMPLATE/). The Constitution alignment section in the feature-request template is maintainer-internal; external contributors may skip it.

## Submitting a pull request

For external contributors, the standard fork-branch-PR flow applies:

```bash
# Fork the repo on GitHub, then clone your fork
gh repo fork liminisapp/liminis-context-graph --clone
cd liminis-context-graph

# Create a branch for your change
git checkout -b fix/my-bug-description

# Make your changes, then run the pre-commit gate (see below)
cargo fmt --all && scripts/cargo-test-all.sh && cargo clippy --all-targets -- -D warnings

# Push and open a PR
git push -u origin fix/my-bug-description
gh pr create --fill
```

Keep PRs focused — one logical change per PR. A focused bug fix or small feature is much easier to review than a large refactor bundled with a feature.

## Pre-commit gate

Before pushing, run these three commands from the repo root:

```bash
cargo fmt --all
scripts/cargo-test-all.sh
cargo clippy --all-targets -- -D warnings
```

All three must pass. `scripts/cargo-test-all.sh` is `cargo test` plus the paused-time tests (the ones
using `start_paused`), which need tokio's `test-util` and so live behind the lcg-core feature
`paused-time-tests` (ADR-1021); a plain `cargo test` skips them: the paused-time unit tests in `src/` compile out (one `ignored` stub per module marks where) and `extractor_retry` is not built at all (`required-features`), so it shows nothing. Run one
of them with `cargo test -p lcg-core --features paused-time-tests --lib <name>` (or `--test extractor_retry`).
The paused pass runs only those tests, not the rest of the lib suite: the 25 unit tests sit in a
`#[cfg(feature = "paused-time-tests")] mod paused_time` inside each `mod tests` that has any, and the pass
selects them with the `::paused_time::` filter. **Put a new `start_paused` unit test in that module**;
`scripts/assert-paused-time-coverage.sh` (run by CI's `paused-time` job) fails if the count of
`start_paused` tests in `crates/core/src` differs from the count that ran. `--only=suite` or `--only=paused`
runs one half (CI runs them in separate jobs; no flag runs both, as the gate does). Measured on a worktree with a warm `target/debug` cache: ~8.6 minutes total
(`cargo test` is the dominant cost at ~8.5 min; `fmt` and `clippy` are each under 10s once `test`
has already built the debug artifacts) — inside the ~10-minute foreground-call budget documented
in `CLAUDE.md`. This gate deliberately does **not** include a release build or `cargo bench`: CI's
release-linked test suite and its R-003 dedup-overlap correctness gate (a `cargo bench` target)
are CI's job, not this gate's — see `CLAUDE.md` for why, and see ADR-0316 for how the bench gate
itself was made fast enough to stay PR-blocking.

CI runs additional checks beyond this local gate (the release build/test, the R-003 bench gate,
eval-script guards, an ML-dependency check); a failure in any of them blocks merge. See
[`CLAUDE.md`](CLAUDE.md) for the detailed rationale and CI configuration notes.

### Integration test layout

Integration tests for `lcg-core` and `lcg-service` are compiled into **one test binary per crate**
(`crates/<crate>/tests/it/main.rs`, target name `it`), with one module per former test file. Linking
158 separate binaries against the lbug rlib was ~20 minutes of every CI run (#945, ADR-0945).

- **Add a test:** create `crates/<crate>/tests/it/<name>.rs` and add `mod <name>;` to
  `tests/it/main.rs`. Use the shared helpers via `use crate::common;`. Do not add a new top-level
  `tests/<name>.rs` unless one of the cases below applies.
- **Run one module (a former test file):**
  `cargo test --release -p lcg-core --test it -- <module>::` (likewise `-p lcg-service`).
  A single test: `... --test it -- <module>::<test_name> --exact`.
- **When a test must be its own standalone `tests/<name>.rs` binary:** it mutates process
  environment variables (`set_var`/`remove_var`), relies on other process-global, once-per-process
  state (for example `lcg_core::search_config::install`), or is named by tooling — staged by name in
  `ci.yml`, run with `--test <name>` by the release runbook, or invoked by `windows.yml`
  (`real_corpus_e2e`, `wal_root_migration`, `real_corpus_replay_perf`, the `mcp_real_corpus_*` e2e
  files, `socket_service_e2e`, `windows_checkpoint_719`, `upgrade_after_crash`), or needs a cargo feature that must not unify into the main test
  build (`extractor_retry`, behind `paused-time-tests`, ADR-1021). Standalone files keep their target names.
- **Dev-dependencies:** the test compile must reuse `cargo build --release` (CI's
  `scripts/assert-test-build-reused.sh` fails otherwise, naming the crate). A new dev-dependency that
  switches features on in a shared dependency needs the same features pinned in a normal dependency,
  or must be isolated.
- **No blanket lint allows:** `it/main.rs` carries no crate-level `allow(dead_code, unused_imports)`;
  fix the warning where it arises.

### Checking for leaked test processes

Several integration tests under `crates/service/tests/` spawn the built `liminis-context-graph`
binary as a subprocess (socket mode, MCP-stdio standalone/attached mode, migration, eager
index-build). Every spawn site is expected to guard against leaking that process — see
`ChildGuard` in `crates/service/tests/common/mod.rs` — but if you're touching one of those spawn
sites, or a test run behaved oddly (e.g. a later run picks up a stale workspace socket), check
for survivors after the suite finishes:

```bash
pgrep -af "liminis-context-graph "
```

A clean run prints nothing. Any line printed is a process that outlived the test run — a leak
regression, per [issue #500](https://github.com/verveguy/liminis-context-graph/issues/500). The
tell for an orphan specifically (as opposed to some other still-running instance) is `ppid=1`
(reparented to `launchd`/`init` after its original parent exited); check with
`ps -o pid,ppid,etime,command -p <pid>`. CI runs this same check automatically as a step in the
`test` job, immediately after `cargo test --release`.

## No CLA, no DCO

No contributor license agreement and no Developer Certificate of Origin sign-off are required. Contributions are accepted under the project's [MIT license](LICENSE) by the inbound=outbound convention: by submitting a PR you agree your contribution is licensed under MIT.

## Project conventions

### Architecture decisions

Significant architectural changes should be recorded as an Architecture Decision Record in [`docs/adr/`](docs/adr/). See [`docs/adr/0001-record-architecture-decisions.md`](docs/adr/0001-record-architecture-decisions.md) for the format. If you're unsure whether your change warrants an ADR, err on the side of writing one — a short ADR is better than an undocumented decision.

**Name it after the issue, not the next free number.** A new ADR is `docs/adr/<issue_number>-<slug>.md`, using the GitHub issue number that motivated the decision, zero-padded to four digits — for example `docs/adr/0283-name-index-scan-fallback-for-endpoint-authority.md`. If there is no motivating issue, use your PR number and say so in the ADR's header.

Please **do not take the next sequential number**. `0001`–`0052` are sequential for historical reasons and are immutable, but a shared counter is claimed at branch time, so two contributors working in parallel both pick the same number. That collision does not show up as a conflict in the ADR files — they have different slugs and both apply cleanly — only as a conflict on the one row each adds to [`docs/adr/index.md`](docs/adr/index.md), which surfaces as a branch that simply won't merge. The gap between `0052` and the first issue-numbered ADR is expected, not missing history.

Add your ADR's row to [`docs/adr/index.md`](docs/adr/index.md) in the same PR.

### Feature specifications

Substantial features (anything with user-facing scenarios and acceptance criteria) are specified using Spec Kit format in `specs/<issue-number>-<slug>/spec.md`. This is the maintainer's primary workflow via the Fabrik pipeline. External contributors don't need to use Fabrik — a well-written issue body covering problem, solution, and acceptance criteria is sufficient for a PR conversation.

### Worktree and PR convention (maintainer-side)

The maintainer works in git worktrees and never commits directly to `main`. See [`CLAUDE.md`](CLAUDE.md) for the full convention. External contributors working in forks are not subject to this constraint.

### CI failure issues

If you see an open issue labeled `ci-failure` with a `workflow:<name>` label (e.g. `workflow:real-corpus-e2e`), it was filed automatically by [`.github/workflows/ci-failure-notify.yml`](.github/workflows/ci-failure-notify.yml): one of the repo's non-gating post-merge workflows (`real-corpus-e2e`, `bench`, `eval`, `Release`, `Windows`) failed on `main`. It's assigned to the maintainer, updates in place on repeat failures instead of duplicating, and closes itself automatically on the next passing run — see [ADR-0298](docs/adr/0298-ci-failure-notification.md). (`real-corpus-e2e` also now runs on the PR path as a non-required check — see [ADR-0328](docs/adr/0328-real-corpus-e2e-on-pr-path.md) — but this notifier only ever fires for its post-merge run on `main`.)

## Release runbook (maintainers)

### Milestones are named, not numbered, until the release is cut

**Unreleased milestones carry a symbolic name** — `Temporal`, `lbug 0.20.x upgrade`,
`Chunking hardening` — and the version is decided at cut time, from whatever is actually ready.
**Shipped milestones keep their version number**, because that is a historical fact rather than a
plan. Do not create a `0.N.0` milestone for work that has not been scheduled.

Why: a version number is a statement about *release order*, while a milestone is a bucket of
*scope*. Pre-assigning the number couples the two, so any reordering forces a renumbering cascade.
This is not hypothetical — 0.14.3 was prepared as "0.15.0", then had to be renumbered when the
lbug upgrade was deferred out of it, which meant reopening an already-closed `0.14.3` milestone and
left two unrelated bodies of work sharing one number. Naming the milestone instead makes "what
ships next" a question of what is ready, answered at the moment it matters.

Two rules that follow:

- **Patch or minor is decided by content, not by size.** In this repo a **minor** means a storage
  migration and/or a breaking API change — the things that make a reader need the Upgrading
  section. Everything else is a **patch**, however substantial. 0.14.0 took the minor for a
  one-way migration plus the `facts` -> `edges` rename; 0.14.2 shipped a whole new admin operation
  as a patch; 0.14.3 added Windows as a supported platform as a patch, because it carried neither.
- **A storage migration ships alone.** Make it the only notable change in its release, so a user
  who hits trouble has one variable to consider and rollback is "go back one version".

### Changelog fragments

A PR with a user-visible change records it as **one new file**, `changelog.d/<issue>-<slug>.md`
(the PR number when there is no issue) — it does **not** edit `CHANGELOG.md`. Every PR used to add
to the same `## [Unreleased]` block, so concurrent PRs always overlapped and the merge train landed
them one at a time ([ADR-0904](docs/adr/0904-changelog-fragments-and-generated-llms-full.md)).

A fragment is the text you would have put under `[Unreleased]`, using `### <Section>` headings from
this list, which is also the order they take in the assembled release (the upgrade note leads, as in
every recent release): `Upgrading`, `Upgrade notes`, `Added`, `Fixed`, `Changed`, `Deprecated`,
`Removed`, `Security`, `Response schemas`, `Documentation`, `Internal`, `Known issues`,
`Windows notes`. Each heading needs at least one entry. Nothing else may sit in `changelog.d/`
except `README.md`: a subdirectory, a `.markdown`/`.MD` file or a mis-named file fails the check,
because the assembler would never read it. The format and the assembly are documented in
[`changelog.d/README.md`](changelog.d/README.md); `scripts/assemble-changelog.sh --check` validates
fragments and runs on every PR. The release manager assembles them into `CHANGELOG.md` at release
time (runbook step 4). The entry text still follows the rules below, and the published
`CHANGELOG.md` and release notes are unchanged.

*Transition:* a PR already in flight may keep editing `## [Unreleased]` in `CHANGELOG.md` directly;
those entries stay where they are and are merged with the fragments at assembly.

### CHANGELOG rules for raw-socket clients

These apply to the **text of the changelog fragment** (and to a direct `CHANGELOG.md` entry during
the transition). The socket protocol is a public interface: the Electron app and third-party integrators talk to it
directly, not through a generated client ([ADR-0854](docs/adr/0854-knowledge-capabilities-protocol-version-and-feature-registry.md)).

- A change to a **default scope** or to **response semantics** (a field's meaning, type, default or
  ordering; an error code; what an empty result means) is flagged **BREAKING for raw-socket
  clients** in the changelog entry, even when it is a patch-sized change in the code.
- A breaking change to the socket protocol bumps `PROTOCOL_VERSION` in
  `crates/core/src/capabilities.rs`. Purely additive changes (a new method, a new response field)
  do not.
- An issue that ships a new capability adds its own feature string to `FEATURES` in the same file
  (sorted, `lower_snake_case`, append-only) and a row in the reference's "Feature strings" table.
  Removing a feature string is itself a breaking change. The release runbook's feature-string
  coverage step (step 3 below) audits this before each tag.

The release version lives in `[workspace.package]` in `Cargo.toml`; cargo-dist derives the
release from it and **requires the pushed tag to match that version**, so the bump and the tag
must agree. Per this repo's worktree rule, prepare the release on a branch and land it via a PR —
never commit release prep directly to `main` — then tag the merge commit.

0. **Check non-gating workflow health.** `real-corpus-e2e`, `bench`, `eval`, `Release` and `Windows`
   are not part of the required PR gate (deliberately, for cost reasons) and can go silently red
   for days — see
   [ADR-0298](docs/adr/0298-ci-failure-notification.md). (`real-corpus-e2e` also runs, non-gating,
   on the PR path per [ADR-0328](docs/adr/0328-real-corpus-e2e-on-pr-path.md); `bench` and `eval`
   still don't.) Run
   `gh issue list --label ci-failure --state open` before proceeding. If it's empty, continue. If
   it isn't, either fix the underlying failure first or record in the release PR why the release
   is proceeding anyway — don't ship over a known-broken post-merge check silently the way
   `v0.11.0` did (#298). A `workflow:release` issue means release packaging (four-target build,
   pinned extension hashes, OpenSSL linkage) failed on `main` after merge — it is **not** checked
   per PR (see step 8 and [ADR-0639](docs/adr/0639-post-merge-release-packaging-verification.md)),
   so treat it as a blocker: fix forward before tagging.
1. **Run the sidecar-gated tests, and record their output in the release PR.** Two tests in
   `crates/core/tests/real_corpus_replay_perf.rs` need a live embedding sidecar and **skip silently
   when one is absent** — they print `[SKIP]` and *pass*, so a green board says nothing about
   whether they ran. They are the only checks that measure recompute cost and validate that
   recomputed vectors match what was previously stored; since #526 removed vectors from the WAL,
   there is no stored vector left to fall back on if same-model recompute ever stops being exact.

   Build and start the sidecar per [`native/local-inference/README.md`](native/local-inference/README.md),
   which covers first-time setup including generating the `.mlpackage` (~400 MB, not committed):

   ```sh
   cd native/local-inference && swift build -c release
   LOCAL_INFERENCE_HF_CACHE="$PWD/../../resources/models/tokenizer" \
     .build/release/LocalInference &
   ```

   Then run both, from a worktree, and paste the reported figures into the release PR:

   ```sh
   cargo test --release --test real_corpus_replay_perf -- --ignored --nocapture \
     measure_cold_vs_warm_cache_replay_over_real_corpus_wal
   cargo test --release --test real_corpus_replay_perf -- --ignored --nocapture \
     validate_recompute_matches_stored_vectors_for_real_corpus_wal
   ```

   Run them **one at a time**, or pass `--test-threads=1` if running the whole file. The three
   tests in it contend for CPU and for the single sidecar when run in parallel, which inflates
   every timing — measured at ~20% on the no-recompute baseline. Correctness figures are
   unaffected; only the timings are.

   **Confirm neither printed `[SKIP]`.** Do not verify the sidecar by checking that
   `/tmp/liminis-inference.sock` exists — a stale socket file left by a crashed sidecar still passes
   that check, while `connect_live_embedder()` probes the connection and skips when the probe fails.
   The test output is the only reliable signal that they actually ran.

   What to check, against the figures measured on `29eafe2` (0.14.0 development):

   - **Cold vs warm replay cost** — cold 153.0s, warm 49.1s / 0 real calls.
     **The "real embedder calls" counter reports *batches*, not embeddings** — `batch_call_count()`.
     Measured on `v0.14.0` (`9299252a`), the cold pass made **194** batch calls carrying 4,126
     embeddings. Do not compare that counter against the 4,106 figure in the recompute-drift line
     below: that one counts *distinct texts*, and reading it as a call count makes a healthy run
     look like a 20x regression. (An earlier revision of this step recorded cold as "4,106 real
     embedder calls", conflating the two.)
     The warm figure should land near the no-recompute baseline of ~49.9s, measured by this file's
     third test, `measure_replay_throughput_over_real_corpus_wal` (which needs no sidecar and can be
     run alongside for comparison). A warm figure well above it means the content-addressed cache has
     stopped doing its job; a materially larger cold figure means recompute itself has got more
     expensive.
   - **Recompute drift** — `mean_cosine` and `min_cosine` were both `1.000000` for all three vector
     kinds (1,506 `name_embedding`, 2,392 `fact_embedding`, 228 `content_embedding`). Anything below
     1.0 on the **minimum** means same-model recompute is no longer exact.

   Neither is expected to fail. The point is that "unlikely to fail" and "verified" are different
   claims, and only one of them belongs in a release. If a sidecar genuinely cannot be run for a given
   release, record that in the release PR rather than leaving the omission silent — the same standard
   step 0 applies to a red non-gating workflow.

   Measured on **`v0.14.0` (`9299252a`)**, serially, against a verified-live sidecar — the first
   run of these tests against a shipped tag:

   | | v0.14.0 | `29eafe2` baseline |
   |---|---|---|
   | cold cache | 137.167s, 194 batch calls | 153.0s |
   | warm cache | 47.816s, 0 real calls | 49.1s |
   | no-recompute baseline | 49.514s, 252.1 mutations/s | ~49.9s |
   | recompute drift | 1.000000 mean and min, all three kinds | 1.000000 |

   Background: both tests skipped through every stage of #526 — Specify, Implement and Validate — so
   its SC-001 and SC-005 success criteria shipped unmeasured. #460 was the same failure shape from the
   other direction: an acceptance test that no CI job invoked.

2. **Bump the version.** In a worktree off `main`, set `version` under `[workspace.package]` in
   `Cargo.toml` to `x.y.z` (all workspace crates inherit it via `version.workspace = true`), then run
   `cargo update -p lcg-core -p lcg-service -p lcg-eval` to sync the workspace entries in `Cargo.lock`.
   Add any newly-introduced workspace member to that command — a crate left out keeps a stale version
   in the lockfile. There is nothing to regenerate for the docs: `docs/llms-full.txt` is no longer
   committed — `scripts/generate-docs-llms-full.sh` builds it when the docs site is published, from
   the version in `Cargo.toml` (see [ADR-0904](docs/adr/0904-changelog-fragments-and-generated-llms-full.md)).
   There is no second version to update any more: the docs site reads `Cargo.toml` directly.
3. **Check feature-string coverage.** Confirm that every user-visible change in this release has a
   feature string or a stated reason it doesn't. List what shipped since the last tag
   (`gh pr list --state merged --search "merged:>=<last-release-date>"`) and, for each change a
   raw-socket client could want to detect (a new response field, a changed default or behaviour, an
   operator setting, a run-time mode), check that its string is in `FEATURES` in
   `crates/core/src/capabilities.rs` and in the "Feature strings" table of
   [`docs/ipc-mcp-reference.md`](docs/ipc-mcp-reference.md#feature-strings). A brand-new method
   needs no string, since it is already visible in `methods`. For a change with neither, either add
   the string (sorted, `lower_snake_case`, append-only) before tagging, or record the reason in the
   release PR and under "Changes deliberately not advertised" in the reference. Nothing enforces this
   mechanically; it is how 0.20.0 nearly shipped eight changes without a string (#885).
4. **Assemble the changelog fragments.** First make sure `CHANGELOG.md` has a `## [Unreleased]`
   heading (it should: step 5 of the previous release leaves one; the script exits 3 without it). If
   no entries were maintained anywhere, write the section from the merged PRs since the last tag
   (`gh pr list --state merged --search "merged:>=<last-release-date>"`) now, before assembling.
   Then run `scripts/assemble-changelog.sh` in the release PR, *before* the rename in the next
   step. It merges every `changelog.d/<issue>-<slug>.md` fragment (in issue-number order) into
   `## [Unreleased]` together with any entries already there (one heading per section, in a fixed
   order), then deletes the fragments; it validates all of them first and changes nothing if one is
   malformed or if the existing `[Unreleased]` has an unclosed code fence. Running it again with no
   fragments left is a no-op. Read the assembled section once before continuing. See
   [`changelog.d/README.md`](changelog.d/README.md).
5. **Update `CHANGELOG.md`:** rename `## [Unreleased]` to `## [x.y.z] - YYYY-MM-DD`, then **add a
   fresh, empty `## [Unreleased]` heading above it**. Contributors no longer edit `CHANGELOG.md`, so
   nobody re-adds it by habit, and the next release's assembly exits 3 without it.
6. **Open a PR and merge it** to `main` once CI is green.
7. **Tag the merge commit and push:** `git tag vX.Y.Z <merge-sha> && git push origin vX.Y.Z`.
   The tag (`vX.Y.Z`) must equal the `Cargo.toml` version, or cargo-dist's `plan` step fails.
8. The release workflow builds all four targets and publishes the GitHub Release
   automatically. The same workflow also runs on every push to `main` (build and check only —
   it publishes nothing and never runs on PRs), which is where packaging is verified before
   you tag; only a pushed version tag publishes (~5–10 min in practice; `v0.12.0` took under six). Publishing that
   GitHub Release is followed by `release.yml`'s `dispatch-docs` job, which dispatches
   `.github/workflows/docs-publish.yml` to rebuild the docs site from this tag's `docs/`
   tree and promote it to the site root. (The release is created with `GITHUB_TOKEN`,
   which does not fire `release: published`; that trigger is kept only for releases
   created by hand.) See
   [`docs/release-process.md`](docs/release-process.md#docs-publishing) for what to
   check afterward and how to republish a correction without cutting a new release.
9. **Announce it.** Post to the repository's **Announcements** discussion category once the
   release has published. cargo-dist creates the GitHub Release; nothing posts a discussion.
   Lead with what changed for a user rather than the issue list, and carry the CHANGELOG's
   upgrade note across if there is one. Precedent to match:
   [v0.10.0](https://github.com/verveguy/liminis-context-graph/discussions/200),
   [v0.11.0](https://github.com/verveguy/liminis-context-graph/discussions/338),
   [v0.12.0](https://github.com/verveguy/liminis-context-graph/discussions/337).
10. **Confirm the previous release was announced too.** `v0.11.0` shipped with no announcement
   and the gap went unnoticed for five days — nothing checks, and the release workflow is
   green either way. Before posting, list the Announcements category and confirm the prior
   tag has an entry; if it doesn't, backfill it and say so in the post rather than quietly
   filling the hole. Community reports are usually the substance of a release, and the
   reporters read the discussion, not the changelog.

   ```sh
   gh api graphql -f query='query { repository(owner:"liminisapp",name:"liminis-context-graph"){
     discussions(first:20){ nodes { title category{name} createdAt } } } }'
   ```
11. **Close the community reports the release resolves.** Comment on each with what shipped and
   a concrete reopen condition, then move it to **Shipped** on the OSS triage board (see the
   two-board note above). A report left open after its fix ships reads as unresolved to the
   person who filed it.

If a release build fails: delete the local and remote tags (`git tag --delete vX.Y.Z` and
`git push --delete origin vX.Y.Z`), fix the issue on a branch, merge it, then re-tag the
corrected commit and re-push.

## Published method schemas

**Every** method in the dispatch table has a published JSON Schema for its `params` and its `result`,
and every method that streams progress also has one for its progress frames, shipped with each release
([ADR-0852](docs/adr/0852-published-response-json-schemas.md), extended by
[ADR-0937](docs/adr/0937-publish-params-and-result-schemas-for-every-method.md); consumer docs in the
[IPC & MCP reference](docs/ipc-mcp-reference.md#response-contract-json-schemas-issues-852-and-937)).
`crates/core/tests/it/contract_completeness.rs` fails, naming the method, when one is missing.

**Adding a method** (a new arm in `handlers::handle`) therefore needs, besides the handler and the MCP
tool entry:

1. **A row in `crates/core/src/methods.rs`**: the method name, every top-level param the handler reads
   (aliases included) and whether it streams. This row drives `Method not found`, unknown-param
   warnings and `_strict` rejection. `method_table.rs` fails when the table and the dispatch arms
   disagree, or when a handler body reads a literal param the row does not list.
2. **The params schema**: the MCP registry entry in `crates/service/src/mcp/tools.rs` (its `input_schema`
   properties must equal the row's `params`; `params_contract` tests it) and the regenerated
   `contract/params/<method>.params.schema.json`
   (`LCG_UPDATE_CONTRACT=1 cargo test -p lcg-service params_contract`).
3. **The result schema** and, if it streams, **the progress schema**: a schema-only mirror in
   [`crates/core/src/contract/`](crates/core/src/contract/), registered in its area module's `schemas()`
   (the handlers build responses with `json!`, so the schema types are separate and are *not* used on the
   dispatch path). Required means "always emitted"; use `Option` with `skip_serializing_if` for a field
   that is sometimes omitted, and `Nullable<T>` for one that is always emitted but may be `null`. Do not
   add `deny_unknown_fields`. Use the `ZonelessTimestamp` / `OffsetTimestamp` / `SourceDescription`
   format types for fields whose real output you have checked. `warnings` is added to every result
   schema for you.
4. **Regenerate and commit**: `LCG_UPDATE_CONTRACT=1 cargo test -p lcg-core --lib committed_schemas_match_generated`.
   Never edit `contract/**/*.schema.json` by hand; the drift tests fail on a stale file.
5. **Cover the new shape** in a `crates/core/tests/it/contract_*.rs` file: make a real handler call that
   produces it (a conditional field needs a call that triggers the condition) and, for a new field a
   consumer will read, add a drift check that renames or retypes it and asserts the schema rejects it.
   For progress frames, capture the real frames through a `progress_tx` channel. A response that no
   longer validates fails this suite, naming the method and the JSON path.
6. **Record it in a changelog fragment**, `changelog.d/<issue>-<slug>.md`, under `### Response schemas`
   (see "Changelog fragments" above). CI fails a PR that touches `contract/` without adding or editing
   a fragment (or, during the transition, editing `CHANGELOG.md`).

If you change what an existing method reads or returns, update its table row, registry entry and mirror
the same way.

**What is breaking.** The schemas describe what lcg emits and consumers read it, so judge a change
from the reader's side. Removing or renaming a field, widening a type (`string` to `string|null`,
`integer` to `number`), making an always-present field optional, or adding an alternative to a
`oneOf`/`anyOf` is breaking for consumers: say **BREAKING** in the changelog entry. Adding an
optional field, narrowing a type (`string|null` to `string`) or making an optional field always
present is not. Adding a method is additive.

## Questions

Open an issue or start a GitHub Discussion. The maintainer will respond on a best-effort basis.
