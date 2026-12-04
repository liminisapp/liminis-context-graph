---
layout: default
title: Release Process
---

# Release process

This is the maintainer procedure for verifying CI status before cutting a release. It
exists because reading a job's pass/fail *conclusion* alone is not a trustworthy signal
in this repository: issue #430 found that a `2>&1 | tee <log>` pattern in six `ci.yml`
jobs (the required `test (ubuntu-latest)` gate plus all five real-corpus e2e jobs) and
three `bench.yml` steps ran under GitHub Actions' implicit default shell, which has no
`pipefail` — so each step's exit status was `tee`'s, not the piped test/bench command's.
Three consecutive `main` runs were found with `test result: FAILED` in the job log while
reporting a passing conclusion, and the masked gate let a real regression (#428) ship in
releases 0.13.0, 0.13.1, and 0.13.2, each "verified" only by reading job conclusions. See
[ADR-0430](adr/0430-ci-tee-pipefail.md) for the fix.

The fix (a workflow-level `shell: bash` default, restoring `pipefail`) makes conclusions
trustworthy going forward, but grepping the log is still the documented step here as
defense in depth: the whole point of #430 is that "the conclusion looked right" was
already true of the runs that turned out to be broken.

The page also covers the release's schema assets, post-merge packaging verification and docs
publishing. The cut sequence itself (version bump, changelog assembly, tag, announcement) is the
[release runbook in CONTRIBUTING.md](https://github.com/liminisapp/liminis-context-graph/blob/main/CONTRIBUTING.md#release-runbook-maintainers).

## Before cutting a release

For the release commit's CI run on `main`, check **both** of the following — a passing
conclusion alone is not sufficient. Set `RELEASE_SHA` to the exact commit being released
(e.g. `RELEASE_SHA=$(git rev-parse HEAD)`) before running either command below.

1. **Job conclusions, bound to the release commit.** `gh run list --json conclusion`
   reports the *workflow run's* overall conclusion, not each job's — and with several
   workflows (`CI`, `Release`, `Docs drift check`, ...) triggering on the same push, an
   unfiltered `--limit 1` isn't even guaranteed to return the `CI` run, nor the run for
   the specific commit being released (a later push to `main` after the release commit
   would shift `--limit 1` off it). Pin the lookup to the release commit's SHA and to a
   completed run, then check the six jobs by name — `test (ubuntu-latest)` and the five
   real-corpus e2e jobs (`real_corpus_e2e`, `mcp_real_corpus_e2e`,
   `mcp_real_corpus_mutation_e2e`, `mcp_real_corpus_admin_data_e2e`,
   `mcp_real_corpus_admin_lifecycle_e2e`, each reported with an ` (ubuntu-latest)` suffix)
   must each show `conclusion: success`:

   ```bash
   run_id=$(gh run list --workflow ci.yml --commit "$RELEASE_SHA" --status completed \
     --limit 1 --json databaseId --jq '.[0].databaseId')
   gh run view "$run_id" --json jobs --jq '.jobs[] | {name, conclusion}'
   ```

2. **Log grep for the actual test result, with retrieval failing closed.** Using that
   same `$run_id`, confirm the run's log contains no `test result: FAILED` line. Capture
   the log to a file and check `gh`'s own exit status first — piping `gh run view --log`
   straight into `grep` would make a failed log fetch (rate limit, expired log, network
   error) look identical to "no match found", which is exactly the kind of masked
   failure this document exists to avoid:

   ```bash
   gh run view "$run_id" --log > /tmp/ci-run.log   # fails loudly if retrieval fails
   grep -a "test result: FAILED" /tmp/ci-run.log
   ```

   No output from the `grep` means no failing test was masked. Any match — even
   alongside a "success" conclusion — means do not cut the release; investigate first.

Do not treat step 1 alone as sufficient evidence that "full e2e passed." Step 2 is the
one that actually verifies it.

## Method schemas are release assets

Each release carries the JSON Schemas for every method — results (`contract/*.schema.json`), params
(`contract/params/*.params.schema.json`) and progress frames (`contract/progress/*.progress.schema.json`),
flattened into the release — and a generated `contract-manifest.json` (`lcg_version`, `tag`, `draft`, and
`method` and a sha256 per file; result schemas only, unchanged since #852) and `contract-manifest-v2.json`
(the same plus `kind`, listing results, params and progress) as release assets, beside the binaries (#852,
[ADR-0852](adr/0852-published-response-json-schemas.md); #937,
[ADR-0937](adr/0937-publish-params-and-result-schemas-for-every-method.md)). Consumers fetch them at the
tag they pin; see the [response contract](ipc-mcp-reference.md#response-contract-json-schemas-issues-852-and-937).

- **Nothing to do by hand.** The `host` job in `release.yml` runs
  `scripts/stage-contract-assets.sh <tag> artifacts` just before `gh release create`, which attaches
  everything in `artifacts/`. The script fails the job if `contract/` holds no result, params or
  progress schemas (a missing `params/` or `progress/` directory included) or one is
  malformed, so a release cannot silently ship without its contract.
- **The committed schemas are already in sync.** CI's `committed_schemas_match_generated` test fails
  when `contract/**/*.schema.json` differ from what the source types generate, and a PR that changes a
  schema must also add a `changelog.d/` fragment (or, during the transition, edit `CHANGELOG.md`;
  `scripts/assert-contract-changelog.sh`). Before tagging, run `scripts/assemble-changelog.sh` so the
  fragments are in `## [Unreleased]`, confirm the entries for any schema change mark breaking changes
  (removed or renamed fields, widened types, required fields made optional) as **BREAKING**, and that
  the section is renamed to the version being released, with a fresh empty `## [Unreleased]` added above it.
- **First check after a release publishes.** `release.yml` does not run on pull requests (ADR-0639), so
  the asset step is first exercised on a tag. Confirm the release lists the `*.schema.json`,
  `*.params.schema.json` and `*.progress.schema.json` files (one result and one params file per dispatched
  method, one progress file per streaming method) `contract-manifest.json` and `contract-manifest-v2.json`, and that `jq -r .lcg_version contract-manifest-v2.json`
  matches the tag. If it does not, fix forward; the files can be attached to the existing release with
  `scripts/stage-contract-assets.sh <tag> <dir>` followed by `gh release upload <tag> <dir>/*.json --clobber`.

## Release packaging is verified post-merge

`release.yml` does **not** run on pull requests. Release packaging — the four-target build
(`aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`x86_64-pc-windows-msvc`), the pinned lbug extension-hash check
([ADR-0593](adr/0593-pin-lbug-extension-bytes.md)) and the OpenSSL linkage guards
([ADR-0550](adr/0550-openssl-dynamic-linkage-via-rpath.md),
[ADR-0581](adr/0581-windows-static-openssl.md)) — is verified once per merge, by the
`Release` run on the push to `main`. That run builds and checks but publishes nothing (no
GitHub Release, no announcement, no docs dispatch); only a pushed version tag publishes. See
[ADR-0639](adr/0639-post-merge-release-packaging-verification.md).

A PR that breaks packaging is therefore caught after merge and fixed forward. Before
tagging, with `RELEASE_SHA` set as above:

```bash
gh issue list --label ci-failure --label workflow:release --state open
gh run list --workflow release.yml --commit "$RELEASE_SHA" --limit 5
```

A failed `Release` run on `main` files (or updates) a `ci-failure` + `workflow:release`
issue via `ci-failure-notify.yml`, and the issue closes itself on the next green run. Treat
an open one as a blocker: fix forward, or record in the release PR why the release proceeds
anyway. Failed tag-triggered runs are not reported by the listener — watch the run you just
triggered.

### Plan output lost (run red at `verify-plan`)

On a tag run, `release.yml`'s `verify-plan` job fails if the plan output reached the build jobs
empty or without a build matrix, and `host` refuses to publish unless both build jobs
succeeded ([ADR-0725](adr/0725-release-plan-output-guard.md)). The usual cause is **secret
masking**: the runner silently drops a job output that looks like a credential (for example
`Authorization: Bearer <key>` in the CHANGELOG section, which is embedded in the plan manifest;
fragment text under `changelog.d/` ends up in that section, so the same hazard applies to it).
Before this guard, that skipped the builds and published a release holding only
`dist-manifest.json` from a green run (`v0.18.0`).

If `verify-plan` is red: no release, announcement or docs dispatch happened. Find the log line
"Skip output 'val' since it may contain secret" in the `plan` job, reword the offending CHANGELOG
text, and re-cut the tag.

To verify the guard without a real release:

1. Run `scripts/test-assert-plan-output.sh` (offline; also run by CI's `lint` job).
2. End to end: on a scratch branch put credential-looking text in the CHANGELOG section for a
   throwaway pre-release version, push a tag such as `v0.0.0-guardtest.1`, and confirm
   `verify-plan` is red and `host`, `announce` and `dispatch-docs` are skipped with no release
   created. Then delete the tag. A push to `main` must still show `verify-plan` skipped and the
   builds running.

## Docs publishing

The docs site is **not published from `main`**. A pull request runs the docs checks in
`.github/workflows/docs-drift.yml` (the `llms-full.txt` generator, and the site build and
internal-link check at the root and under a versioned base), but merging it does not change
the live site. Publishing happens only when a release is cut, via
`.github/workflows/docs-publish.yml`. See
[ADR-0477](adr/0477-tag-based-versioned-docs-publishing.md) for the full design. GitHub Pages
serves the site from the `gh-pages` branch at `/` (`build_type` `legacy`, which is why the build
script writes a `.nojekyll` file).

### What happens automatically when you cut a release

`release.yml` (cargo-dist) creates the GitHub Release once artifact builds finish. It
does so with `GITHUB_TOKEN`, and GitHub does not start workflow runs from events created
by `GITHUB_TOKEN` (the exceptions are `workflow_dispatch` and `repository_dispatch`), so
the `release: published` event **never triggers** `docs-publish.yml` for these releases.
Instead, `release.yml`'s hand-added `dispatch-docs` job runs after the release is created
and dispatches `docs-publish.yml` with `version=<X.Y.Z>` and `ref=refs/tags/v<X.Y.Z>`
(skipping quietly for a tag that isn't `vX.Y.Z[-pre]`). The `release: published` trigger
is retained for releases created by hand (UI, or a non-`GITHUB_TOKEN` credential).
Either way, `docs-publish.yml`:

1. Skips entirely if the release's tag doesn't match the `vX.Y.Z` version-tag
   scheme (e.g. a non-version release like `eval-artifacts-2026-07`) — no docs
   action is taken.
2. Recomputes "latest stable release" fresh from the GitHub Releases API
   (`scripts/docs-publish-latest-stable-version.sh`) — never trusting the
   triggering event alone.
3. Runs `scripts/docs-publish-build.sh` on that tag's checkout. The script first
   generates `docs/llms-full.txt` from that checkout's `docs/` (the file is
   generated at publish time and never committed —
   [ADR-0904](adr/0904-changelog-fragments-and-generated-llms-full.md)), then builds the
   Astro site in `site/` with `pnpm build`, with `DOCS_BASE=/liminis-context-graph/v<version>`
   and `DOCS_VERSION=<version>` in the environment, and copies the result to
   `v<version>/` on the `gh-pages` branch. Every previously published version's
   path is left untouched. If the tag **is** the latest stable (non-prerelease)
   release, the script builds the site a second time with
   `DOCS_BASE=/liminis-context-graph` and replaces the site root with it,
   leaving the `v*/` directories alone. A prerelease tag only ever gets its own
   versioned path; it never becomes root. A tag that predates the Astro site
   (no `site/package.json`) fails the build with that message.
4. Regenerates `gh-pages/versions.json` from what's actually on disk, which
   drives the version switcher in the page footer, then commits and pushes
   `gh-pages`.

### What to check after a release publishes

1. Confirm the `Docs publish` workflow run for the release succeeded:
   `gh run list --workflow docs-publish.yml --limit 1`. For a release cut by
   `release.yml` its trigger shows as `workflow_dispatch` (dispatched by the
   `dispatch-docs` job), not `release`. If there is no such run, check the
   `dispatch-docs` job in the release workflow run: a red job means the dispatch failed
   and docs were **not** triggered (the release itself is unaffected) — publish them
   with `gh workflow run docs-publish.yml -f version=<X.Y.Z>`.
2. Visit the root URL (`https://docs.liminis.app/liminis-context-graph/`) and confirm the
   footer reads the new version.
3. Visit the new version's own URL
   (`https://docs.liminis.app/liminis-context-graph/v<version>/`) and confirm it's live.
4. Spot-check that the previous version's URL is still reachable and unchanged.

If the workflow run failed (e.g. a transient build error), re-run it with
`workflow_dispatch` rather than cutting a new release — see the republish
procedure below, which uses the exact same mechanism.

### Republishing a correction without a new release

Use this when the docs for an **already-released** version are wrong about
behaviour that has already shipped — the exact situation
[#473](https://github.com/liminisapp/liminis-context-graph/issues/473) dealt with by
hand before this workflow existed. This procedure needs no new git tag and no new
GitHub Release.

1. Fix the docs on `main` (or a branch) as you normally would, and merge.
2. Run the publish workflow manually for the affected version:

   ```bash
   gh workflow run docs-publish.yml -f version=0.24.2
   ```

   By default this builds `refs/tags/v0.24.2` — i.e. it rebuilds the tag's own
   `docs/` tree, so it only picks up your fix if you've already fast-forwarded or
   cherry-picked it onto that tag. To publish a fix that lives on `main` instead
   (the common case), pass the ref explicitly:

   ```bash
   gh workflow run docs-publish.yml -f version=0.24.2 -f ref=main
   ```

   `docs-publish-build.sh` passes `DOCS_VERSION=0.24.2` to the site build
   regardless of which ref you build from, so the published page footer still
   reads the correct version even though the content came from `main`. (It used
   to patch `docs/_config.yml` for this; the Astro site takes the value from the
   environment instead, leaving the working tree alone.)

3. "Latest stable" is recomputed fresh from the Releases API on this run too, so
   the root URL is updated automatically if (and only if) `0.24.2` is still the
   current latest stable release. Republishing an older version never touches
   root.
4. Verify using the same steps as "What to check after a release publishes" above.

The ref being built must carry the Astro site (`site/package.json`), which every tag from
`v0.14.0` onward does. Earlier tags shipped the Jekyll site, and `docs-publish-build.sh` exits
with an error for them rather than building them with a site they never shipped with; their
published copies on `gh-pages` are left untouched.

## Related

- [ADR-0430](adr/0430-ci-tee-pipefail.md) — the `tee`/`pipefail` defect this process
  works around, and the workflow-level fix
- [ADR-0477](adr/0477-tag-based-versioned-docs-publishing.md) — the tag-based,
  versioned docs publishing design described above
- `.github/workflows/ci.yml` — the required gate and five e2e jobs
- `.github/workflows/docs-publish.yml` — the docs publishing workflow
- #428 — the regression that shipped behind these jobs while conclusion-only
  verification was in use
- #473 — the docs-drift audit that motivated the republish procedure above
- [CONTRIBUTING.md: Release runbook](https://github.com/liminisapp/liminis-context-graph/blob/main/CONTRIBUTING.md#release-runbook-maintainers)
  — the release cut sequence
