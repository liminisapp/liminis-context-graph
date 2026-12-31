# Feature Specification: Refuse to open a database at a non-ASCII path on Windows

**Feature Branch**: `fabrik/issue-1080`
**Created**: 2026-12-30
**Status**: Specified
**Input**: User description:

> Follow-up to #930 (PR #931, lbug 0.24.1).
>
> ## Problem
>
> On Windows, lbug 0.24.1 can't checkpoint a database whose path contains a non-ASCII character, for example `C:\Users\José\...` (LadybugDB/ladybug#1553, open). Checkpoint cleanup converts the path through the ANSI code page and fails:
>
> ```
> Checkpoint cleanup failed; the database refuses further writes until restart. [...] No mapping for the Unicode character exists in the target multi-byte code page.
> ```
>
> The database opens and accepts writes first, so the failure arrives late. The upstream report says that reopening can fail too.
>
> Measured on our Windows runner with a `データ` folder:
>
> | lbug | Result |
> |---|---|
> | 0.21.2 (lcg 0.25.0 and earlier) | The database can't be created: `Cannot open file ... Error 3: The system cannot find the path specified` |
> | 0.24.1 (#930) | It opens and accepts writes, then the first explicit `CHECKPOINT` fails |
>
> So these paths don't work today either, but after #930 they fail later and in a worse way.
>
> ## Required change
>
> On Windows only, refuse to open a database when its resolved absolute path contains a non-ASCII character. Check before lbug opens or creates anything. The error must:
>
> - name the path, and say that it contains characters lbug can't handle on Windows;
> - say what to do: use a workspace or database path with only ASCII characters;
> - link LadybugDB/ladybug#1553.
>
> Put the check where every open goes through it (`Db::open` and its tuned variant), so the service, migrations and `lcg-eval` are all covered. It is not a damaged database: it must not match `is_recoverable_open_error`, start self-recovery, or delete or move any file.
>
> ## Acceptance criteria
>
> - On Windows, opening a database under a non-ASCII folder fails with that error and creates no files there. A test in `windows.yml` covers it.
> - On Windows, ASCII paths, including ones with spaces, behave as before.
> - macOS and Linux behaviour doesn't change; the existing non-ASCII path test still passes there.
> - The service exits with the message visible in its log and doesn't enter degraded mode.
> - `docs/operations.md` has a troubleshooting entry, and the known-issue text from #930 (changelog and ADR-0930) says that lcg now refuses such paths.
> - The check is easy to remove: a comment names LadybugDB/ladybug#1553 and the ignored test `non_ascii_database_path_survives_checkpoint_and_reopen`, which should be enabled at the same time.
>
> ## Out of scope
>
> Making non-ASCII paths work on Windows, for example by setting the process code page to UTF-8 in an application manifest. That is untested and would be a separate issue.

## Background

This is a follow-up to #930 (PR #931, lbug 0.24.1).

On Windows, lbug 0.24.1 cannot checkpoint a database whose path contains a non-ASCII character, for example `C:\Users\José\...` ([LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553), open). Checkpoint cleanup converts the path through the ANSI code page and fails:

```
Checkpoint cleanup failed; the database refuses further writes until restart. [...] No mapping for the Unicode character exists in the target multi-byte code page.
```

The database opens and accepts writes first, so the failure arrives late. The upstream report says that reopening can fail too.

Measured on our Windows runner with a `データ` folder:

| lbug | Result |
|---|---|
| 0.21.2 (lcg 0.25.0 and earlier) | The database can't be created: `Cannot open file ... Error 3: The system cannot find the path specified` |
| 0.24.1 (#930) | It opens and accepts writes, then the first explicit `CHECKPOINT` fails |

These paths do not work today either, but after #930 they fail later and in a worse way: an operator can write data into a database that then refuses further writes and may not reopen. Refusing up front, with an explanation, is better than failing late with an obscure error.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A Windows operator is told at once that the path cannot be used (Priority: P1)

A Windows operator whose workspace or database sits under a folder with a non-ASCII character (a user name such as `José`, or a project folder such as `データ`) starts the service. It stops immediately with a message that names the path, explains the limitation and says what to change. No data is written to a database that would later fail.

**Why this priority**: This is the whole point of the change. It turns a late failure with a risk of losing access to data into an immediate, actionable one.

**Independent Test**: On Windows, start the service with a database path under a non-ASCII folder; confirm that it exits, that the log carries the message, and that no database files were created, moved or deleted.

**Acceptance Scenarios**:

1. **Given** Windows and a database path under a non-ASCII folder with no database yet, **When** the database is opened, **Then** the open fails with the refusal error and no files are created there.
2. **Given** the refusal error, **When** the operator reads it, **Then** it names the resolved absolute path, says that the path contains characters lbug cannot handle on Windows, says to use a workspace or database path with only ASCII characters, and links LadybugDB/ladybug#1553.
3. **Given** Windows and a refused path, **When** the service is started, **Then** it exits with the message visible in its log and does not enter degraded mode or attempt self-recovery.
4. **Given** Windows and existing database files under a non-ASCII folder, **When** an open is attempted, **Then** it is refused and every existing file is left unchanged and in place.
5. **Given** Windows and a relative database path while the current directory contains a non-ASCII character, **When** the database is opened, **Then** the open is refused.

---

### User Story 2 - Everyone else is unaffected (Priority: P1)

Operators with ASCII paths on Windows, and all operators on macOS and Linux, see no change.

**Why this priority**: A guard that rejects working setups would be worse than the bug it covers.

**Independent Test**: Run the existing Windows checks with ASCII paths (including a path with spaces), and the existing non-ASCII path test on macOS or Linux.

**Acceptance Scenarios**:

1. **Given** Windows and an ASCII database path, including one with spaces, **When** the database is created, written, checkpointed and reopened, **Then** it behaves as before.
2. **Given** macOS or Linux and a non-ASCII database path, **When** the database is created, checkpointed and reopened, **Then** it succeeds as before and the existing non-ASCII path test passes.

---

### User Story 3 - Every way of opening a database is covered and documented (Priority: P2)

Migrations and `lcg-eval` refuse the same paths with the same error, and an operator who searches the documentation for the message finds what to do.

**Why this priority**: A guard that covers only normal service startup leaves the late failure reachable by other routes, and the known-issue text from #930 would otherwise be out of date.

**Independent Test**: On Windows, open a database through `lcg-eval` and through a workspace migration under a non-ASCII folder; read the troubleshooting entry, the changelog text and ADR-0930.

**Acceptance Scenarios**:

1. **Given** Windows and a refused path, **When** `lcg-eval` needs to open a database there, **Then** it fails with the same refusal error.
2. **Given** Windows, a legacy workspace layout awaiting migration and a resulting database path that would be refused, **When** the service starts, **Then** it exits with the refusal error, moves and deletes nothing, and does not enter degraded mode.
3. **Given** the documentation, **When** an operator looks up the error, **Then** `docs/operations.md` has a troubleshooting entry, and the known-issue text from #930 (changelog and ADR-0930) says that lcg now refuses such paths.

---

### Edge Cases

- **Non-ASCII workspace, ASCII database path**: if the operator points the database at an ASCII absolute path, it opens, even when the workspace folder is non-ASCII. Only the database path is judged.
- **ASCII relative path, non-ASCII current directory**: refused, because the resolved absolute path is non-ASCII.
- **Non-ASCII file name only** (all parent folders ASCII): refused.
- **Characters present in the machine's ANSI code page** (for example `é` on a Western European system), or a system set to use UTF-8 as its code page: still refused. The rule is "any non-ASCII character".
- **Legacy workspace migration**: the migration moves files before it first opens the database, and a failed open there currently leads to degraded mode. With a refused path the refusal must come before any file is moved, and the service must exit.
- **Service that would otherwise start degraded** (for example standalone `--mcp-stdio` with an unreachable embedder, which does not open the database): with a refused path the service still exits with the refusal error.
- **Recovery, rebuild, clear and reopen operations**: none of them may delete or move a file on the way to being refused.
- **`lcg-eval` working copies**: a command that opens a temporary copy of the database is judged on the copy's path. A Windows user with a non-ASCII user name can therefore be refused although the workspace path is ASCII, because the temporary folder is under the user profile. The error must name the refused path, and the troubleshooting entry must say how to use an ASCII temporary folder.
- **A database already created at such a path** (for example by an unreleased build with lbug 0.24.1): lcg refuses it and leaves it intact. The troubleshooting entry says to move the workspace or database, with all its companion files, to an ASCII path.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: On Windows, lcg MUST refuse to open a database whose resolved absolute path contains any non-ASCII character.
- **FR-002**: The check MUST happen before lbug opens or creates anything at that path; a refused open creates no files there.
- **FR-003**: The check MUST apply to every database open, by being where every open goes through it (`Db::open` and its tuned variant), so that the service, migrations and `lcg-eval` are all covered.
- **FR-004**: The error MUST name the refused path, say that it contains characters lbug cannot handle on Windows, tell the operator to use a workspace or database path with only ASCII characters, and link LadybugDB/ladybug#1553.
- **FR-005**: The refusal MUST NOT be treated as a damaged database: it must not match `is_recoverable_open_error`, start self-recovery, or delete or move any file.
- **FR-006**: When the configured database path is refused, the service MUST exit with the error visible in its log and MUST NOT enter degraded mode, including when another condition (a pending migration, an unreachable embedder) would otherwise have led there.
- **FR-007**: On Windows, ASCII database paths, including ones with spaces, MUST behave as before.
- **FR-008**: macOS and Linux behaviour MUST NOT change.
- **FR-009**: A Windows test, run by the Windows workflow (`windows.yml`), MUST show that opening a database under a non-ASCII folder fails with this error and creates no files there.
- **FR-010**: `docs/operations.md` MUST have a troubleshooting entry for the error.
- **FR-011**: The known-issue text from #930, in both the changelog and ADR-0930, MUST say that lcg now refuses such paths.
- **FR-012**: The check MUST be easy to remove: a comment at the check names LadybugDB/ladybug#1553 and the ignored test `non_ascii_database_path_survives_checkpoint_and_reopen`, which should be enabled when the check is removed.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On Windows, 100% of attempts to open a database at a non-ASCII path fail at open time with the refusal error; none reaches the point of accepting a write.
- **SC-002**: A refused open leaves the file system at and around the database unchanged: no database files created, and no existing file moved or deleted.
- **SC-003**: An operator can tell from the log message alone which path was refused, why, and what to change.
- **SC-004**: The existing checks on Windows (ASCII paths) and on macOS and Linux (including the non-ASCII path test) pass without changes to their expectations.

## Assumptions

- #930 (PR #931) is merged into `main` and is the base for this work.
- Refusing every non-ASCII character is intentionally broader than the measured failure (measured with `データ` only; upstream reports `é` as well). A simple, predictable rule is preferred over trying to detect which characters a given machine's code page can handle.
- "Resolved absolute path" means the database path made absolute against the current directory. Whether junctions or symbolic links also need to be followed depends on which path form lbug actually fails on, and is left to Research.
- "Creates no files there" applies to the database and its companion files. It does not require that unrelated startup artefacts elsewhere in the workspace be suppressed, though the service should fail as early as practical.
- FR-006 may need the service to apply the same rule earlier than the first database open (before a migration moves files); this adds to, and does not replace, the check required by FR-003.
- Only the database path is judged. Other non-ASCII paths (lcg's own WAL directory, ontology files, the extension bundle) are not refused by this change.
- The `CHANGELOG.md` entry is delivered as changelog fragments under `changelog.d/`, per the project convention.
- No IPC or MCP method changes.

## Out of Scope *(optional)*

- Making non-ASCII paths work on Windows, for example by setting the process code page to UTF-8 in an application manifest. That is untested and would be a separate issue.
- The other lbug non-ASCII failure in LadybugDB/ladybug#1553 (reading input files through `LOAD FROM`, `COPY FROM` or `IMPORT DATABASE`).
- Removing the check once upstream ships a fix.

## Source References *(optional)*

- [LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553): remaining non-ASCII path failures in checkpoint cleanup, reopening and file input (open). It notes that LadybugDB/ladybug#1534 fixed only the initial creation failure.
- #930 / PR #931: lbug 0.21.2 → 0.24.1, and ADR-0930.
