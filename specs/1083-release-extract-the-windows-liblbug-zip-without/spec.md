# Feature Specification: Release: extract the Windows liblbug zip without unzip

**Feature Branch**: `fabrik/issue-1083`
**Created**: 2026-12-30
**Status**: Specified
**Input**: User description:

> ## Problem
>
> The Release workflow fails on `main` (run 52859883336, tracked by #1082), so LCG can't be released. The `build-local-artifacts (x86_64-pc-windows-msvc)` job stops in "Fetch pinned prebuilt liblbug (with retries)":
>
> ```
> fetch-lbug-prebuilt.sh: unzip not found on PATH (needed for liblbug-static-windows-x86_64.zip)
> ```
>
> `scripts/fetch-lbug-prebuilt.sh` requires `unzip` for the Windows asset, which is a `.zip`. The GitHub-hosted Windows runner has no `unzip` on the Git Bash `PATH`. The requirement isn't new. Until now the job restored a cached lbug 0.21.2 and never reached the extraction code. The bump to 0.24.1 (#930) changed the cache key, so this was the first real download.
>
> The self-test didn't catch it: CI runs `scripts/test-fetch-lbug-prebuilt.sh` on Linux only, and its zip case is skipped when there is no `zip` command.
>
> ## Required behaviour
>
> 1. When `unzip` is available, keep using it.
> 2. When it isn't, extract the `.zip` with Windows' built-in bsdtar, `$SYSTEMROOT/System32/tar.exe`, converting paths with `cygpath -w`. Call it by full path: a bare `tar` in Git Bash is GNU tar, which can't read zip files.
> 3. If neither is available, die before downloading, with a message that names both.
> 4. An extraction failure still counts as a failed attempt and is retried. The existing completeness check (library and both headers present and non-empty) still decides success, and a partial `<key>/lib` is never left behind.
> 5. No change to the cache key, the URLs, the macOS and Linux paths, or Bash 3.2 compatibility.
>
> If bsdtar turns out not to work on the runner, PowerShell with `[System.IO.Compression.ZipFile]::ExtractToDirectory(src, dst)` is an acceptable alternative. Avoid `Expand-Archive`: it can fail and still exit 0 under `pwsh`.
>
> ## Tests
>
> - Extend `scripts/test-fetch-lbug-prebuilt.sh` with a case that extracts a zip **with `unzip` hidden**, even on machines that have it, and a case where neither extractor is available.
> - The zip cases must not be silently skipped on Windows, where `zip` is usually missing. Build the synthetic archive another way there, for example with the same `tar.exe` (`-a -cf good.zip`).
> - Run the self-test in `.github/workflows/windows.yml`, and add both scripts to that workflow's `pull_request` path filter. This gives proof on real Windows before merging. Release builds artifacts only after a merge. Fix any existing self-test case that turns out not to be portable to Git Bash without weakening its assertions.
>
> ## Acceptance criteria
>
> - [ ] The self-test passes on Linux and macOS, and in the Windows workflow on the PR, with the no-`unzip` extraction case shown as run, not skipped.
> - [ ] The PR states which extractor the Windows run used.
> - [ ] ADR-0690's mention of `tar`/`unzip` is updated.
> - [ ] A changelog fragment is added if the repo's conventions call for one for release tooling.
>
> After the merge, the Release run on `main` must build the Windows artifact from a real download (there is no 0.24.1 Windows cache entry yet). That is checked outside this issue's PR.
>
> ## Out of scope
>
> - Changing lbug's version or the crate's own download scripts.
> - Other changes to `release.yml`, and installing `unzip` on the runner.

## Background

LCG cannot currently be released. The Release workflow fails on `main` (run 52859883336, tracked by #1082): the Windows build job stops while fetching the pinned prebuilt liblbug, because the fetch script requires `unzip` to open the Windows `.zip` asset and the GitHub-hosted Windows runner has no `unzip` on the Git Bash `PATH`.

The requirement is not new. The job had been restoring a cached lbug 0.21.2 and never reached the extraction code. The bump to 0.24.1 (#930) changed the cache key, so this was the first real download on Windows.

The fetch script's self-test did not catch it for two reasons: CI runs it on Linux only, and its zip case is skipped when there is no `zip` command. Release artifacts are built only after a merge, so a Windows-only fault in this script is invisible until a release is already broken. This work fixes the extraction and adds proof on real Windows before merge.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - The Windows release build fetches liblbug without unzip (Priority: P1)

A release manager merges to `main`. The Windows build job has no cached prebuilt and no `unzip`, so the fetch step downloads the `.zip` and extracts it with the extractor built into Windows. The build proceeds and produces the Windows artifact.

**Why this priority**: Releases are blocked until this works.

**Independent Test**: Run the fetch for the Windows target against a zip archive with `unzip` hidden, and check that the library and both headers are staged where the build looks for them.

**Acceptance Scenarios**:

1. **Given** `unzip` is not available and the built-in Windows `tar.exe` is, **When** the fetch runs for the Windows target, **Then** the archive is extracted, the library and both headers are staged under the version key, and the fetch succeeds.
2. **Given** `unzip` is available, **When** the fetch runs for the Windows target, **Then** `unzip` is used, as today.
3. **Given** the fallback extractor is in use and the first download is a corrupt archive, **When** the fetch runs, **Then** that attempt counts as failed, it is retried, and no partial library directory is left behind.

---

### User Story 2 - A Windows fault in the fetch script is caught on the PR (Priority: P2)

A contributor changes the fetch script or its self-test. The Windows workflow runs the self-test on their PR, including the zip cases, and shows that the no-`unzip` extraction actually ran and which extractor it used.

**Why this priority**: The original fault reached `main` because nothing exercised this path on Windows. Without it the fix is unproven until after merge.

**Independent Test**: Open a PR that changes only one of the two scripts and check that the Windows workflow runs the self-test and reports the zip cases as run.

**Acceptance Scenarios**:

1. **Given** a PR that touches only the fetch script or its self-test, **When** CI triggers, **Then** the Windows workflow runs and executes the self-test.
2. **Given** a Windows machine with no `zip` command, **When** the self-test runs, **Then** the zip cases still run and are not skipped.
3. **Given** a Linux or macOS machine that has `unzip`, **When** the self-test runs, **Then** the no-`unzip` extraction case still runs with `unzip` hidden and passes.

---

### User Story 3 - A clear, early failure when no extractor exists (Priority: P3)

Someone runs the fetch for the Windows target on a machine with neither extractor. It stops immediately and says what is missing, without downloading anything.

**Why this priority**: This is diagnostic quality. It does not affect the release path on supported runners.

**Independent Test**: Run the fetch for the Windows target with both extractors hidden and check the message and that no download was attempted.

**Acceptance Scenarios**:

1. **Given** neither `unzip` nor the built-in Windows `tar.exe` is available, **When** the fetch runs for the Windows target with no cached entry, **Then** it fails before any download attempt with a message naming both.

---

### Edge Cases

- A complete cache entry already exists: the fetch succeeds without downloading and without needing any extractor, as today.
- A bare `tar` on the Git Bash `PATH` is GNU tar, which cannot read zip files. It must never be used for the zip asset.
- `unzip` is available but extraction fails: the attempt fails and is retried with the same extractor. There is no switch to the other one mid-run.
- Cache or temporary directory paths that contain spaces must still extract correctly after conversion to Windows form.
- The Windows workflow can run on a self-hosted runner, whose installed tools differ from the GitHub-hosted image used for releases. It may well have `unzip`, so only the case that hides `unzip` proves the fallback.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When `unzip` is available, the fetch script MUST use it to extract the `.zip` asset.
- **FR-002**: When `unzip` is not available, the fetch script MUST extract the `.zip` asset with Windows' built-in bsdtar at `$SYSTEMROOT/System32/tar.exe`, invoked by full path, with paths converted using `cygpath -w`. If bsdtar proves not to work on the runner, PowerShell using `[System.IO.Compression.ZipFile]::ExtractToDirectory` is an acceptable replacement. `Expand-Archive` MUST NOT be used.
- **FR-003**: When neither `unzip` nor the Windows fallback extractor is available and a download is needed, the fetch script MUST fail before downloading, with a message that names both.
- **FR-004**: An extraction failure MUST count as a failed attempt and be retried. The existing completeness check (library and both headers present and non-empty) MUST still decide success, and a partial `<key>/lib` MUST never be left behind.
- **FR-005**: The cache key, the download URLs, the macOS and Linux behaviour and Bash 3.2 compatibility MUST NOT change.
- **FR-006**: When it extracts a `.zip`, the fetch script's output MUST name the extractor it used.
- **FR-007**: The self-test MUST include a case that extracts a zip with `unzip` hidden, even on machines that have it, and a case where neither extractor is available. The no-`unzip` case MUST be shown as run on Linux, macOS and Windows.
- **FR-008**: The self-test's zip cases MUST NOT be skipped on Windows, including when no `zip` command exists. The test archive MUST be built another way there (for example with the built-in `tar.exe`). The self-test output MUST show which extractor the no-`unzip` case used.
- **FR-009**: The Windows workflow MUST run the self-test, and its `pull_request` path filter MUST include both the fetch script and the self-test.
- **FR-010**: Any existing self-test case that is not portable to Git Bash MUST be fixed without weakening its assertions.
- **FR-011**: ADR-0690's mention of `tar`/`unzip` MUST be updated to match the new behaviour.
- **FR-012**: The PR MUST add a changelog fragment, following the repo's fragment convention.
- **FR-013**: The PR description MUST state which extractor the Windows run used.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: The self-test passes on Linux and macOS, and in the Windows workflow on the PR, with the no-`unzip` extraction case reported as run, not skipped.
- **SC-002**: The first Release run on `main` after the merge builds the Windows artifact from a real download (there is no 0.24.1 Windows cache entry yet). This is checked outside this issue's PR.
- **SC-003**: With neither extractor available, the fetch makes zero download attempts and its failure message names both.
- **SC-004**: A reader of the PR can tell which extractor the Windows run used.
- **SC-005**: macOS and Linux release and CI builds fetch liblbug exactly as before.

## Assumptions

- On Linux and macOS the Windows built-in extractor does not exist, so the no-`unzip` case may exercise the fallback there with a stand-in for it. The proof that the real extractor works comes from the Windows run.
- The Windows workflow runner is not necessarily identical to the release runner (the most recent run used a self-hosted one). A passing PR run is strong evidence, and the post-merge Release run (SC-002) is the final confirmation.
- The Windows workflow is not necessarily a required check, so its self-test result on the PR head is confirmed before merge.
- A changelog fragment is called for: the earlier release change to this same prefetch (#690) received a changelog entry.

## Out of Scope *(optional)*

- Changing lbug's version or the crate's own download scripts.
- Other changes to `release.yml`.
- Installing `unzip` on the runner.
- Making the Windows workflow's own build use the prefetch script (a follow-up already noted in ADR-0690). Only the self-test is added there.

## Source References *(optional)*

- #1082: tracking issue for the failing Release workflow (run 52859883336)
- #930: lbug bump to 0.24.1, which changed the cache key
- #690 and `docs/adr/0690-prefetch-and-cache-prebuilt-liblbug-for-release.md`: the retrying prefetch and its cache
