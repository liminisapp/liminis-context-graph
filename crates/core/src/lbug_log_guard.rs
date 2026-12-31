//! Stops lbug's log replay from loading another version's extension binaries (issue #1087,
//! ADR-1087).
//!
//! lbug records every `LOAD EXTENSION` in its write-ahead log by absolute path, and replays the
//! record with no version check. After an upgrade, a log left by a killed service therefore makes
//! the new engine load the old version's binary, which on Windows corrupts the heap and kills the
//! process before LCG sees an error.
//!
//! [`prepare`] runs before `lbug::Database::new`. In each record naming an extension built for
//! another version it replaces the file suffix `lbug_extension` with `lcg_skipped___`, which has
//! the same length, and recomputes the record's checksum. The file then does not exist, lbug's
//! load throws, and lbug skips the record with a warning. Every other byte of the log is
//! unchanged, and the old extension files are never touched.
//!
//! **This depends on lbug's on-disk log format** (header, record framing, checksum, record type
//! 100). Re-verify it on every lbug bump; [`LOG_FORMAT_VERIFIED_AGAINST`] makes a test fail
//! until someone does.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use crate::error::Error;
use crate::lbug_extension_home::extension_version;

/// The `lbug` crate version the log format below was last verified against.
#[allow(dead_code)] // only read by the `#[cfg(test)]` tripwire below
const LOG_FORMAT_VERIFIED_AGAINST: &str = "0.24.1";

/// Database ID (16 bytes), `enableChecksums` (1 byte), checksum of those 17 bytes (8 bytes).
const HEADER_LEN: usize = 25;
const HEADER_CHECKED_LEN: usize = 17;
/// The `u64` length before each record's payload, and the `u64` checksum after it.
const FRAME_FIELD_LEN: usize = 8;
const LOAD_EXTENSION_RECORD: u8 = 100;

const EXTENSION_SUFFIX: &[u8] = b"lbug_extension";
/// Same length as [`EXTENSION_SUFFIX`]: record lengths and offsets must not change, because
/// lbug's replay of `ABORT` and `CHECKPOINT` records depends on byte offsets.
const SKIPPED_SUFFIX: &[u8] = b"lcg_skipped___";

/// The logs lbug replays, in replay order: the frozen log, then the active one.
const LOG_SUFFIXES: [&str; 2] = [".wal.checkpoint", ".wal"];
const BACKUP_SUFFIX: &str = ".lcg-orig";
const TEMP_SUFFIX: &str = ".lcg-tmp";

// ── Log format ───────────────────────────────────────────────────────────────

fn checksum(buf: &[u8]) -> u64 {
    let (words, tail) = buf.as_chunks::<8>();
    let mut result = 5381u64;
    for word in words {
        result ^= u64::from_le_bytes(*word).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    if !tail.is_empty() {
        result ^= checksum_tail(tail);
    }
    result
}

/// lbug's `checksumRemainder` for the last 1 to 7 bytes.
fn checksum_tail(tail: &[u8]) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    let mut hash = 0xe17a_1465 ^ (tail.len() as u64).wrapping_mul(M);
    for (i, byte) in tail.iter().enumerate() {
        hash ^= u64::from(*byte) << (8 * i);
    }
    hash = hash.wrapping_mul(M);
    hash ^= hash >> 47;
    hash = hash.wrapping_mul(M);
    hash ^ (hash >> 47)
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

/// One record: `bytes[start..checksum_at]` is checksummed, the checksum follows it.
struct Frame {
    start: usize,
    checksum_at: usize,
}

impl Frame {
    /// `None` when no complete record starts at `start`.
    fn at(bytes: &[u8], start: usize) -> Option<Frame> {
        let len = usize::try_from(read_u64(bytes, start)?).ok()?;
        let checksum_at = start.checked_add(FRAME_FIELD_LEN)?.checked_add(len)?;
        (checksum_at.checked_add(FRAME_FIELD_LEN)? <= bytes.len())
            .then_some(Frame { start, checksum_at })
    }

    fn end(&self) -> usize {
        self.checksum_at + FRAME_FIELD_LEN
    }

    fn is_intact(&self, bytes: &[u8]) -> bool {
        read_u64(bytes, self.checksum_at) == Some(checksum(&bytes[self.start..self.checksum_at]))
    }

    /// The path's byte range, when this is a `LOAD EXTENSION` record.
    fn extension_path(&self, bytes: &[u8]) -> Option<Range<usize>> {
        let payload = self.start + FRAME_FIELD_LEN;
        if payload >= self.checksum_at || bytes[payload] != LOAD_EXTENSION_RECORD {
            return None;
        }
        let len = usize::try_from(read_u64(bytes, payload + 1)?).ok()?;
        let path_start = payload.checked_add(1 + 8)?;
        let path_end = path_start.checked_add(len)?;
        (path_end <= self.checksum_at).then_some(path_start..path_end)
    }
}

/// Calls `visit` for each `LOAD EXTENSION` record that `wanted` selects and that lies in the
/// log's intact prefix. Stops at the first damaged or truncated record. Checksums are computed
/// only up to the last selected record, so a log with nothing to select costs no hashing.
fn visit_extension_records(
    bytes: &[u8],
    mut wanted: impl FnMut(&[u8]) -> bool,
    mut visit: impl FnMut(&Frame, Range<usize>),
) {
    let header_ok = bytes.len() >= HEADER_LEN
        && bytes[16] == 1
        && read_u64(bytes, HEADER_CHECKED_LEN) == Some(checksum(&bytes[..HEADER_CHECKED_LEN]));
    if !header_ok {
        return;
    }
    let mut verified_to = HEADER_LEN;
    let mut offset = HEADER_LEN;
    while let Some(frame) = Frame::at(bytes, offset) {
        offset = frame.end();
        let Some(path) = frame.extension_path(bytes) else {
            continue;
        };
        if !wanted(&bytes[path.clone()]) {
            continue;
        }
        while verified_to < offset {
            match Frame::at(bytes, verified_to) {
                Some(earlier) if earlier.is_intact(bytes) => verified_to = earlier.end(),
                _ => return,
            }
        }
        visit(&frame, path);
    }
}

// ── Which paths are another version's ────────────────────────────────────────

/// Whether `path` is `…/.lbdb/extension/<other version>/<platform>/<name>/<file>.<suffix>`, with
/// either separator, for the extension suffix or the skipped one. That layout is how every
/// bundle, `LCG_LBUG_HOME` directory and `~/.lbdb` cache stores extensions. A bare name such as
/// `vector` never matches: lbug resolves it to its own version's directory.
fn is_other_version_extension(path: &[u8], current: &str) -> bool {
    let parts: Vec<&[u8]> = path
        .split(|b| *b == b'/' || *b == b'\\')
        .filter(|part| !part.is_empty())
        .collect();
    let [.., lbdb, extension, version, _platform, _name, file] = parts[..] else {
        return false;
    };
    lbdb == b".lbdb"
        && extension == b"extension"
        && version != current.as_bytes()
        && [EXTENSION_SUFFIX, SKIPPED_SUFFIX].iter().any(|suffix| {
            file.strip_suffix(*suffix)
                .is_some_and(|stem| stem.ends_with(b"."))
        })
}

/// The path as it was recorded, whether or not the record has been neutralised already.
fn original_path(path: &[u8]) -> String {
    let mut original = path.to_vec();
    if let Some(stem) = path.strip_suffix(SKIPPED_SUFFIX) {
        original = [stem, EXTENSION_SUFFIX].concat();
    }
    String::from_utf8_lossy(&original).into_owned()
}

/// What one log file needs.
#[derive(Debug, Default)]
struct Scan {
    /// Original paths of the records naming another version's extension.
    old_paths: Vec<String>,
    /// The log with those records neutralised, when any of them still needs it.
    rewritten: Option<Vec<u8>>,
}

fn scan(bytes: &[u8], current: &str) -> Scan {
    let mut result = Scan::default();
    visit_extension_records(
        bytes,
        |path| is_other_version_extension(path, current),
        |frame, path| {
            result.old_paths.push(original_path(&bytes[path.clone()]));
            if !bytes[path.clone()].ends_with(EXTENSION_SUFFIX) {
                return;
            }
            let out = result.rewritten.get_or_insert_with(|| bytes.to_vec());
            out[path.end - EXTENSION_SUFFIX.len()..path.end].copy_from_slice(SKIPPED_SUFFIX);
            let sum = checksum(&out[frame.start..frame.checksum_at]);
            out[frame.checksum_at..frame.end()].copy_from_slice(&sum.to_le_bytes());
        },
    );
    result
}

/// The paths of the `LOAD EXTENSION` records in the intact prefix of the log at `log`, for tests.
#[doc(hidden)]
pub fn load_extension_paths(log: &Path) -> io::Result<Vec<String>> {
    let bytes = fs::read(log)?;
    let mut paths = Vec::new();
    visit_extension_records(
        &bytes,
        |_| true,
        |_, path| paths.push(String::from_utf8_lossy(&bytes[path]).into_owned()),
    );
    Ok(paths)
}

// ── Preparing a database's logs ──────────────────────────────────────────────

/// The database path as lbug 0.24.1's `StorageUtils::expandPath` resolves it: `None` for an
/// in-memory database, a leading `~` expanded, then `.` and `..` removed lexically.
pub(crate) fn resolve_db_path(db_path: &str) -> Option<PathBuf> {
    if db_path.is_empty() || db_path == ":memory:" {
        return None;
    }
    let expanded: OsString = match db_path.strip_prefix('~') {
        Some(rest) => {
            let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            let mut path = std::env::var_os(home).unwrap_or_default();
            path.push(rest);
            path
        }
        None => db_path.into(),
    };
    let absolute = std::path::absolute(&expanded).unwrap_or_else(|_| PathBuf::from(&expanded));
    let mut normal = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    Some(normal)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Never includes the error's `Display` text: "Permission denied" and "No such file or directory"
/// would make `is_recoverable_open_error` start a recovery that moves the log aside.
fn failure(action: &str, path: &Path, error: &io::Error) -> Error {
    let code = error
        .raw_os_error()
        .map(|code| format!(" (os error {code})"))
        .unwrap_or_default();
    Error::LogPreparation(format!(
        "could not {action} {}: {:?}{code}",
        path.display(),
        error.kind()
    ))
}

/// The logs this open rewrote, until it is known whether the database opened.
pub(crate) struct PreparedLogs {
    db: Option<PathBuf>,
    /// Each rewritten log and the bytes written to it.
    rewritten: Vec<(PathBuf, Vec<u8>)>,
}

impl PreparedLogs {
    /// Call when lbug failed to open the database: puts each rewritten log's original back, so
    /// that recovery sees the log it would have seen and an older LCG can still replay it. A log
    /// lbug has changed since is left alone, as is everything if the lock cannot be taken.
    pub(crate) fn restore(self) {
        let Some(db) = self.db else { return };
        if self.rewritten.is_empty() {
            return;
        }
        let Ok(_lock) = DbLock::acquire(&db) else {
            return;
        };
        restore_logs(&self.rewritten);
    }

    /// Call when the database opened: removes the backups, including any left by an earlier
    /// attempt that was killed or failed.
    pub(crate) fn finish(self) {
        let Some(db) = self.db else { return };
        for suffix in LOG_SUFFIXES {
            let log = with_suffix(&db, suffix);
            let _ = fs::remove_file(with_suffix(&log, BACKUP_SUFFIX));
            let _ = fs::remove_file(with_suffix(&log, TEMP_SUFFIX));
        }
    }
}

fn restore_logs(rewritten: &[(PathBuf, Vec<u8>)]) {
    for (log, written) in rewritten {
        if fs::read(log).is_ok_and(|now| now == *written) {
            if let Err(e) = fs::rename(with_suffix(log, BACKUP_SUFFIX), log) {
                eprintln!(
                    "liminis-context-graph: could not restore the database log {}: {e}",
                    log.display()
                );
            }
        }
    }
}

/// Makes the logs of the database at `db_path` safe for lbug to replay. Call it immediately
/// before `lbug::Database::new`, and report the outcome with [`PreparedLogs::restore`] or
/// [`PreparedLogs::finish`].
///
/// A log that is missing or unreadable is left for lbug to report. An error means a log names
/// another version's extension and could not be made safe, so the database must not be opened.
pub(crate) fn prepare(db_path: &str) -> Result<PreparedLogs, Error> {
    prepare_with(db_path, sync_parent)
}

/// [`prepare`] with the directory sync passed in, so that a test can make it fail.
fn prepare_with(
    db_path: &str,
    sync: impl Fn(&Path) -> Result<(), Error>,
) -> Result<PreparedLogs, Error> {
    let mut prepared = PreparedLogs {
        db: resolve_db_path(db_path),
        rewritten: Vec::new(),
    };
    let Some(db) = prepared.db.clone() else {
        return Ok(prepared);
    };
    let current = extension_version();
    let logs = LOG_SUFFIXES.map(|suffix| with_suffix(&db, suffix));

    let mut old_paths: Vec<String> = Vec::new();
    let mut needs_rewrite = false;
    for log in &logs {
        let Ok(bytes) = fs::read(log) else { continue };
        let found = scan(&bytes, current);
        needs_rewrite |= found.rewritten.is_some();
        for path in found.old_paths {
            if !old_paths.contains(&path) {
                old_paths.push(path);
            }
        }
    }
    for path in &old_paths {
        eprintln!(
            "liminis-context-graph: not loading an lbug extension built for another version, \
             named in the database log: {path}"
        );
    }
    if !needs_rewrite {
        return Ok(prepared);
    }

    // Held only while rewriting; lbug takes the same lock itself when it opens.
    let _lock = DbLock::acquire(&db)?;
    for log in &logs {
        // Read again: another process may have changed the log before the lock was taken.
        let Ok(bytes) = fs::read(log) else { continue };
        let Some(rewritten) = scan(&bytes, current).rewritten else {
            continue;
        };
        let replaced = replace_log(log, &rewritten, &sync);
        // Recorded even on failure, which can come after the rename. Restoring leaves alone a log
        // that was never replaced.
        prepared.rewritten.push((log.clone(), rewritten));
        if let Err(e) = replaced {
            restore_logs(&prepared.rewritten);
            return Err(e);
        }
    }
    Ok(prepared)
}

/// Replaces `log` with `contents`, keeping the original at `<log>.lcg-orig`. The log is never
/// written in place: being killed leaves either the whole original or the whole replacement. The
/// backup is renamed into place too, so it is never partial: an operator may rename it back.
fn replace_log(
    log: &Path,
    contents: &[u8],
    sync: impl Fn(&Path) -> Result<(), Error>,
) -> Result<(), Error> {
    let backup = with_suffix(log, BACKUP_SUFFIX);
    let temp = with_suffix(log, TEMP_SUFFIX);
    let _ = fs::remove_file(&temp);
    fs::copy(log, &temp)
        .and_then(|_| OpenOptions::new().write(true).open(&temp)?.sync_all())
        .and_then(|()| fs::rename(&temp, &backup))
        .map_err(|e| failure("back up the database log to", &backup, &e))?;
    sync(log)?;

    // Copy first so the replacement keeps the log's permissions.
    fs::copy(log, &temp)
        .and_then(|_| {
            let mut file = OpenOptions::new().write(true).truncate(true).open(&temp)?;
            file.write_all(contents)?;
            file.sync_all()
        })
        .map_err(|e| failure("write", &temp, &e))?;
    fs::rename(&temp, log).map_err(|e| failure("replace the database log", log, &e))?;
    sync(log)
}

/// Makes a creation or rename in `path`'s directory durable. A filesystem that cannot sync a
/// directory is not an error, as for lbug's own `syncParentDirectory`: failing here would stop a
/// database opening that lbug itself can open.
#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<(), Error> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .or_else(|e| {
            if e.raw_os_error().is_some_and(directory_sync_unsupported) {
                Ok(())
            } else {
                Err(failure("sync the directory", parent, &e))
            }
        })
}

#[cfg(unix)]
fn directory_sync_unsupported(code: i32) -> bool {
    // A list, not a `match`: ENOTSUP and EOPNOTSUPP are the same number on Linux.
    [
        libc::EBADF,
        libc::EINVAL,
        libc::EISDIR,
        libc::ENOTSUP,
        libc::EOPNOTSUPP,
    ]
    .contains(&code)
}

/// Windows has no equivalent.
#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> Result<(), Error> {
    Ok(())
}

// ── lbug's database lock ─────────────────────────────────────────────────────

/// The lock lbug holds on the database file while a database is open, taken so that the log of a
/// database another process has open is never replaced.
///
/// On Unix these are `fcntl` record locks, which belong to the process: closing *any* handle to
/// the file drops them all, and a second lock from the same process succeeds. That is safe here
/// because a rewrite is only needed before the first successful open of a database, and the
/// caller holds `OPEN_LOCK`.
struct DbLock {
    #[cfg_attr(not(windows), allow(dead_code))]
    file: File,
}

impl DbLock {
    /// `Ok(None)` when there is no database file, so nothing can have it open.
    fn acquire(db: &Path) -> Result<Option<DbLock>, Error> {
        let file = match OpenOptions::new().read(true).write(true).open(db) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failure("open the database file", db, &e)),
        };
        lock_file(&file).map_err(|e| {
            // lbug's own wording for a database that another process has open.
            Error::LogPreparation(format!(
                "Could not set lock on file : {} ({:?}, os error {})",
                db.display(),
                e.kind(),
                e.raw_os_error().unwrap_or_default()
            ))
        })?;
        Ok(Some(DbLock { file }))
    }
}

/// An exclusive whole-file `fcntl` lock, as lbug takes. Released when the file is closed.
#[cfg(unix)]
fn lock_file(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `flock` is a plain C struct for which all-zero is a valid value.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // SAFETY: the descriptor is open and `lock` outlives the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The single byte lbug locks on Windows, far beyond any data page.
#[cfg(windows)]
fn lock_region() -> windows_sys::Win32::System::IO::OVERLAPPED {
    // SAFETY: `OVERLAPPED` is a plain C struct for which all-zero is a valid value.
    let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = 0xFFFF_FFFE;
    overlapped.Anonymous.Anonymous.OffsetHigh = 0x7FFF_FFFF;
    overlapped
}

#[cfg(windows)]
fn lock_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };

    let mut overlapped = lock_region();
    // SAFETY: the handle is open and `overlapped` outlives this synchronous call.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Windows releases the locks of a closed handle only eventually, and lbug locks the same byte
/// immediately afterwards, so unlock explicitly.
#[cfg(windows)]
impl Drop for DbLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;

        let mut overlapped = lock_region();
        // SAFETY: the handle is open and `overlapped` outlives this synchronous call.
        unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut overlapped) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURRENT: &str = "0.24.0";

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u64).to_le_bytes().to_vec();
        out.extend_from_slice(payload);
        out.extend_from_slice(&checksum(&out).to_le_bytes());
        out
    }

    fn load_record(path: &str) -> Vec<u8> {
        let mut payload = vec![LOAD_EXTENSION_RECORD];
        payload.extend_from_slice(&(path.len() as u64).to_le_bytes());
        payload.extend_from_slice(path.as_bytes());
        frame(&payload)
    }

    fn log(records: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![7u8; 16];
        out.push(1);
        out.extend_from_slice(&checksum(&out).to_le_bytes());
        out.extend(records.concat());
        out
    }

    fn ext(version: &str, suffix: &str) -> String {
        format!("/opt/lcg/.lbdb/extension/{version}/linux_amd64/vector/libvector.{suffix}")
    }

    fn all_paths(bytes: &[u8]) -> Vec<String> {
        let mut paths = Vec::new();
        visit_extension_records(
            bytes,
            |_| true,
            |_, path| paths.push(String::from_utf8_lossy(&bytes[path]).into_owned()),
        );
        paths
    }

    #[test]
    fn log_format_was_verified_against_the_current_lbug_pin() {
        assert_eq!(
            LOG_FORMAT_VERIFIED_AGAINST,
            lbug::VERSION,
            "re-verify lbug's log header, record framing, checksum, LOAD EXTENSION record and \
             database lock (ADR-1087), then update LOG_FORMAT_VERIFIED_AGAINST"
        );
    }

    /// Reference values from a separate implementation that matched all 61 records of the
    /// 0.21.2 fixture log (issue #1087 Research): a tail alone, and whole words plus a tail.
    #[test]
    fn checksum_covers_whole_words_and_the_tail() {
        assert_eq!(checksum(b""), 5381);
        assert_eq!(checksum(b"abc"), 0xce08_a02f_9b31_4db0);
        assert_eq!(checksum(b"12345678abcdefg"), 0x3f0d_c51f_d80c_262e);
    }

    #[test]
    fn other_version_paths_match_with_either_separator() {
        for path in [
            ext("0.21.0", "lbug_extension"),
            ext("0.21.0", "lcg_skipped___"),
            r"C:\lcg\.lbdb\extension\0.21.0\win_amd64\fts\libfts.lbug_extension".to_string(),
            r"C:\\lcg\\.lbdb\\extension\\0.21.0\\win_amd64\\fts\\libfts.lbug_extension".to_string(),
            r"C:\lcg/.lbdb/extension\0.21.0/win_amd64/fts\libfts.lbug_extension".to_string(),
        ] {
            assert!(
                is_other_version_extension(path.as_bytes(), CURRENT),
                "{path}"
            );
        }
    }

    #[test]
    fn current_version_bare_names_and_other_layouts_do_not_match() {
        for path in [
            ext("0.24.0", "lbug_extension"),
            "vector".to_string(),
            "/opt/mine/libvector.lbug_extension".to_string(),
            "/opt/.lbdb/extension/0.21.0/libvector.lbug_extension".to_string(),
            "/opt/.lbdb/extension/0.21.0/linux_amd64/vector/libvector.so".to_string(),
        ] {
            assert!(
                !is_other_version_extension(path.as_bytes(), CURRENT),
                "{path}"
            );
        }
    }

    #[test]
    fn rewrite_changes_only_the_suffix_and_that_records_checksum() {
        let old = ext("0.21.0", "lbug_extension");
        let other = frame(&[1, 2, 3]);
        let bytes = log(&[other.clone(), load_record(&old), other.clone()]);

        let found = scan(&bytes, CURRENT);
        assert_eq!(found.old_paths, vec![old.clone()]);
        let rewritten = found.rewritten.expect("the old record needs a rewrite");

        let expected = log(&[
            other.clone(),
            load_record(&ext("0.21.0", "lcg_skipped___")),
            other,
        ]);
        assert_eq!(rewritten, expected);
        assert_eq!(rewritten.len(), bytes.len());
    }

    #[test]
    fn an_already_neutralised_record_is_reported_but_not_rewritten() {
        let bytes = log(&[load_record(&ext("0.21.0", "lcg_skipped___"))]);
        let found = scan(&bytes, CURRENT);
        assert_eq!(found.old_paths, vec![ext("0.21.0", "lbug_extension")]);
        assert!(found.rewritten.is_none());
    }

    #[test]
    fn a_log_naming_only_the_current_version_is_left_alone() {
        let bytes = log(&[load_record(&ext("0.24.0", "lbug_extension"))]);
        let found = scan(&bytes, CURRENT);
        assert!(found.old_paths.is_empty());
        assert!(found.rewritten.is_none());
    }

    #[test]
    fn a_torn_tail_is_kept_byte_for_byte() {
        let old = load_record(&ext("0.21.0", "lbug_extension"));
        let mut bytes = log(std::slice::from_ref(&old));
        bytes.extend_from_slice(&old[..old.len() - 3]);

        let rewritten = scan(&bytes, CURRENT).rewritten.unwrap();
        let tail_at = HEADER_LEN + old.len();
        assert_eq!(rewritten[tail_at..], bytes[tail_at..]);
        assert_ne!(rewritten[..tail_at], bytes[..tail_at]);
    }

    #[test]
    fn nothing_at_or_after_a_bad_checksum_is_rewritten() {
        let old = load_record(&ext("0.21.0", "lbug_extension"));
        let mut damaged = frame(&[1, 2, 3]);
        damaged[9] ^= 0xff;

        let after = log(&[damaged, old.clone()]);
        assert!(scan(&after, CURRENT).rewritten.is_none());

        let mut bad_record = old.clone();
        let last = bad_record.len() - 1;
        bad_record[last] ^= 0xff;
        assert!(scan(&log(&[bad_record]), CURRENT).rewritten.is_none());
    }

    #[test]
    fn a_bad_or_checksumless_header_is_left_alone() {
        let records = [load_record(&ext("0.21.0", "lbug_extension"))];
        let mut bytes = log(&records);
        bytes[0] ^= 0xff;
        assert!(scan(&bytes, CURRENT).rewritten.is_none());

        let mut unchecked = log(&records);
        unchecked[16] = 0;
        assert!(scan(&unchecked, CURRENT).rewritten.is_none());

        assert!(scan(b"short", CURRENT).rewritten.is_none());
    }

    #[test]
    fn huge_lengths_do_not_overflow() {
        let mut bytes = log(&[]);
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        bytes.extend_from_slice(&[LOAD_EXTENSION_RECORD; 32]);
        assert!(all_paths(&bytes).is_empty());

        let mut payload = vec![LOAD_EXTENSION_RECORD];
        payload.extend_from_slice(&u64::MAX.to_le_bytes());
        assert!(all_paths(&log(&[frame(&payload)])).is_empty());
    }

    #[test]
    fn database_paths_resolve_like_lbug() {
        assert_eq!(resolve_db_path(""), None);
        assert_eq!(resolve_db_path(":memory:"), None);
        let base = std::env::temp_dir();
        let messy = base.join("a").join("..").join(".").join("t.db");
        assert_eq!(
            resolve_db_path(messy.to_str().unwrap()),
            Some(base.join("t.db"))
        );
    }

    #[test]
    fn failures_are_not_classified_as_damage_to_recover_from() {
        let held = Error::LogPreparation("Could not set lock on file : /w/t.db".to_string());
        assert!(!crate::error::is_recoverable_open_error(&held.to_string()));
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::NotFound] {
            let msg =
                failure("write", Path::new("/w/t.db.wal"), &io::Error::from(kind)).to_string();
            assert!(!crate::error::is_recoverable_open_error(&msg), "{msg}");
        }
        #[cfg(unix)]
        for code in [libc::EACCES, libc::ENOENT, libc::EPERM] {
            let err = io::Error::from_raw_os_error(code);
            let msg = failure("write", Path::new("/w/t.db.wal"), &err).to_string();
            assert!(!crate::error::is_recoverable_open_error(&msg), "{msg}");
        }
    }

    /// A directory holding a stand-in database file and an active log naming an old extension.
    fn database_with_old_log() -> (tempfile::TempDir, String, PathBuf, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        fs::write(&db, b"database").unwrap();
        let wal = with_suffix(&db, ".wal");
        let bytes = log(&[load_record(&ext("0.21.0", "lbug_extension"))]);
        fs::write(&wal, &bytes).unwrap();
        let db = db.to_str().unwrap().to_string();
        (dir, db, wal, bytes)
    }

    #[test]
    fn prepare_keeps_the_original_until_the_open_is_reported() {
        let (_dir, db, wal, original) = database_with_old_log();
        let prepared = prepare(&db).unwrap();
        assert_ne!(fs::read(&wal).unwrap(), original);
        assert_eq!(
            fs::read(with_suffix(&wal, BACKUP_SUFFIX)).unwrap(),
            original
        );
        assert!(!with_suffix(&wal, TEMP_SUFFIX).exists());

        prepared.finish();
        assert!(!with_suffix(&wal, BACKUP_SUFFIX).exists());
    }

    #[test]
    fn restore_puts_back_only_a_log_lbug_has_not_changed() {
        let (_dir, db, wal, original) = database_with_old_log();
        prepare(&db).unwrap().restore();
        assert_eq!(fs::read(&wal).unwrap(), original);
        assert!(!with_suffix(&wal, BACKUP_SUFFIX).exists());

        let prepared = prepare(&db).unwrap();
        fs::write(&wal, b"replayed and truncated").unwrap();
        prepared.restore();
        assert_eq!(fs::read(&wal).unwrap(), b"replayed and truncated");
        assert_eq!(
            fs::read(with_suffix(&wal, BACKUP_SUFFIX)).unwrap(),
            original
        );
    }

    #[test]
    fn a_failure_on_the_second_log_puts_the_first_back() {
        let (_dir, db, wal, original) = database_with_old_log();
        let frozen = with_suffix(Path::new(&db), ".wal.checkpoint");
        fs::write(&frozen, &original).unwrap();
        // The frozen log is rewritten first; the active log's temporary file cannot be written.
        fs::create_dir(with_suffix(&wal, TEMP_SUFFIX)).unwrap();

        assert!(matches!(prepare(&db), Err(Error::LogPreparation(_))));
        assert_eq!(fs::read(&frozen).unwrap(), original);
        assert_eq!(fs::read(&wal).unwrap(), original);
    }

    /// A filesystem that cannot sync a directory must not stop the database opening.
    #[cfg(unix)]
    #[test]
    fn only_unsupported_directory_syncs_are_ignored() {
        for code in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(directory_sync_unsupported(code), "{code}");
        }
        for code in [libc::EIO, libc::EACCES, libc::ENOSPC] {
            assert!(!directory_sync_unsupported(code), "{code}");
        }
    }

    #[test]
    fn a_failure_after_the_rename_still_puts_the_log_back() {
        let (_dir, db, wal, original) = database_with_old_log();
        let syncs = std::cell::Cell::new(0);
        // The first sync follows the backup, the second the rename.
        let result = prepare_with(&db, |_| {
            syncs.set(syncs.get() + 1);
            if syncs.get() < 2 {
                return Ok(());
            }
            assert_ne!(fs::read(&wal).unwrap(), original, "not yet renamed");
            Err(Error::LogPreparation("could not sync".to_string()))
        });
        assert!(matches!(result, Err(Error::LogPreparation(_))));
        assert_eq!(syncs.get(), 2);
        assert_eq!(fs::read(&wal).unwrap(), original);
    }

    #[test]
    fn a_log_with_nothing_old_is_not_written() {
        let (_dir, db, wal, _) = database_with_old_log();
        let current = log(&[load_record(&ext(extension_version(), "lbug_extension"))]);
        fs::write(&wal, &current).unwrap();
        let prepared = prepare(&db).unwrap();
        assert!(prepared.rewritten.is_empty());
        assert_eq!(fs::read(&wal).unwrap(), current);
        assert!(!with_suffix(&wal, BACKUP_SUFFIX).exists());
    }
}
