//! The files lbug keeps beside a database, and moving them aside instead of deleting them
//! (issue #1088, ADR-1088).
//!
//! Recovery and rebuild never delete the only copy of anything: a single log is renamed to a new
//! timestamped name ([`set_aside_file`]), and a whole database moves into a new directory next to
//! it ([`set_aside_database`]), from which [`SetAside::restore`] can put it back. Neither ever
//! overwrites an existing file, and nothing set aside is removed automatically.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::Error;

/// lbug's active log, replayed on open.
pub const WAL_SUFFIX: &str = ".wal";
/// lbug's frozen log: the log of a checkpoint that has not been retired yet.
pub const FROZEN_LOG_SUFFIX: &str = ".wal.checkpoint";
/// lbug's shadow file: the pages of a checkpoint that has not been applied yet.
pub const SHADOW_SUFFIX: &str = ".shadow";

/// Every file lbug (0.24.1 `storage_utils.h`) or lcg keeps beside a database file, as a suffix of
/// the database path.
pub const COMPANION_SUFFIXES: &[&str] = &[
    WAL_SUFFIX,
    FROZEN_LOG_SUFFIX,
    SHADOW_SUFFIX,
    ".checkpoint.intent.lock",
    ".checkpoint.apply.lock",
    ".pinned.tmp",
    ".tmp",
    ".lock",
    // lbug_log_guard's copies of a log it rewrote (issue #1087). The next successful open removes
    // any left at the database path, so they move, return and are erased with their database.
    ".wal.lcg-orig",
    ".wal.lcg-tmp",
    ".wal.checkpoint.lcg-orig",
    ".wal.checkpoint.lcg-tmp",
];

/// The companions that can hold data. One of these without a database file means the database was
/// removed or moved while there was still something beside it (FR-010). Lock and temporary files
/// alone do not.
const DATA_SUFFIXES: &[&str] = &[
    WAL_SUFFIX,
    FROZEN_LOG_SUFFIX,
    SHADOW_SUFFIX,
    ".wal.lcg-orig",
    ".wal.checkpoint.lcg-orig",
];

/// `db_path` spelled as lbug will open it. lbug expands a leading `~` and removes `..` lexically,
/// so every file operation beside the database has to start from the result: with the raw spelling
/// an existing database looks missing, and a rebuild replays the workspace log over it. A path with
/// neither is returned unchanged.
///
/// Call once, where the path enters the process.
pub fn path_as_lbug_opens_it(db_path: &str) -> String {
    let differs = db_path.starts_with('~')
        || Path::new(db_path)
            .components()
            .any(|c| c == Component::ParentDir);
    differs
        .then(|| crate::lbug_log_guard::resolve_db_path(db_path))
        .flatten()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or_else(|| db_path.to_string())
}

/// `<db_path><suffix>`.
pub fn companion(db_path: &str, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{db_path}{suffix}"))
}

/// Whether anything is at `path`. Only "not found" means no: any other error (e.g. permission
/// denied) is returned, so that an unreadable path is never treated as absent.
fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// True when there is no database file at `db_path` but a log or shadow file is left beside it
/// (FR-010). Opening such a path would create an empty database that looks healthy.
pub fn has_leftovers_without_database(db_path: &str) -> bool {
    if db_path.is_empty() || db_path == ":memory:" {
        return false;
    }
    matches!(present(Path::new(db_path)), Ok(false))
        && DATA_SUFFIXES
            .iter()
            .any(|s| matches!(present(&companion(db_path, s)), Ok(true)))
}

/// True when another process holds lbug's lock on the database file. Recovery must not move any
/// file in that case.
///
/// Changes nothing (`F_GETLK` only asks). But closing any descriptor of a file drops **this**
/// process's `fcntl` locks on it, so call this only when no `Db` for `db_path` is open in this
/// process. Anything that cannot be determined is reported as "not held": the open that follows
/// then reports the real error.
#[cfg(unix)]
// The libc lock constants have a different integer type on each platform.
#[allow(clippy::unnecessary_cast)]
pub fn held_by_another_process(db_path: &str) -> bool {
    use std::os::unix::io::AsRawFd;

    if !fs::metadata(db_path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(file) = fs::File::open(db_path) else {
        return false;
    };
    // SAFETY: `flock` is a plain C struct for which all-zero is a valid value.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // SAFETY: `file` stays open for the call, and `lock` is a valid, writable `flock`.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
    rc != -1 && lock.l_type != libc::F_UNLCK as libc::c_short
}

/// Windows: lbug opens the database with `FILE_SHARE_DELETE`, so renaming a held database
/// **succeeds** there and only its lock can tell. lbug locks one byte far past the end of the data
/// (`LockFileEx`); `try_lock` asks for the whole range, that byte included. Windows locks belong to
/// the handle, so the probe disturbs no one else's lock. A `Db` open in this process is reported
/// too.
#[cfg(not(unix))]
pub fn held_by_another_process(db_path: &str) -> bool {
    if !fs::metadata(db_path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(file) = fs::File::open(db_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(_)) => false,
    }
}

fn timestamp() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string()
}

/// Creates a path that did not exist, named `<base>`, `<base>-2`, `<base>-3`, …
fn reserve(base: &str, create: impl Fn(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
    let mut n = 1u32;
    loop {
        let candidate = if n == 1 {
            PathBuf::from(base)
        } else {
            PathBuf::from(format!("{base}-{n}"))
        };
        match create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 10_000 => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Renames `source` to `<name_base>-<timestamp>` (with `-2`, `-3`, … on a collision) and returns
/// the new path. Never overwrites: the name is reserved with `create_new` before the rename.
pub fn set_aside_file(source: &Path, name_base: &str) -> Result<PathBuf, Error> {
    let fail = |e: io::Error| {
        Error::Ipc(format!(
            "could not move {} aside: {e}; nothing was removed",
            source.display()
        ))
    };
    let target = reserve(&format!("{name_base}-{}", timestamp()), |p| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .map(drop)
    })
    .map_err(fail)?;
    if let Err(e) = fs::rename(source, &target) {
        // The empty file this call reserved.
        let _ = fs::remove_file(&target);
        return Err(fail(e));
    }
    Ok(target)
}

/// A whole database moved into a directory of its own, keeping the original file names.
#[derive(Debug)]
pub struct SetAside {
    pub dir: PathBuf,
    /// `(original path, path now)`, in the order moved: the database file first.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl SetAside {
    /// One line naming what was moved and where.
    pub fn describe(&self) -> String {
        let names: Vec<String> = self
            .moved
            .iter()
            .map(|(from, _)| from.display().to_string())
            .collect();
        format!("moved {} into {}", names.join(", "), self.dir.display())
    }

    /// Removes what a failed attempt created at `db_path` and moves the old files back, the
    /// database file last. On failure the error says where the old files still are.
    pub fn restore(&self, db_path: &str) -> Result<(), Error> {
        let fail = |what: String| {
            Error::Ipc(format!(
                "could not restore the previous database ({what}); its files are kept in {}",
                self.dir.display()
            ))
        };
        remove_database_files(db_path).map_err(|e| fail(e.to_string()))?;
        for (original, current) in self.moved.iter().rev() {
            fs::rename(current, original)
                .map_err(|e| fail(format!("moving {} back: {e}", current.display())))?;
        }
        // Only succeeds when empty.
        let _ = fs::remove_dir(&self.dir);
        Ok(())
    }
}

/// Moves the database file and every companion file into a new `<db_path>.set-aside-<timestamp>`
/// directory. Returns `None` when there is nothing to move. If any move fails, the earlier ones
/// are undone and nothing has changed.
///
/// The database file moves first, so that an interruption between moves leaves "no database plus
/// leftovers", which [`has_leftovers_without_database`] recognises, rather than a database silently
/// opened without its logs. It covers only the moves: once they are all done, nothing is left at
/// `db_path` to show that a rebuild was under way.
pub fn set_aside_database(db_path: &str) -> Result<Option<SetAside>, Error> {
    let db = PathBuf::from(db_path);
    let mut sources = Vec::new();
    let candidates =
        std::iter::once(db.clone()).chain(COMPANION_SUFFIXES.iter().map(|s| companion(db_path, s)));
    for path in candidates {
        let exists = present(&path)
            .map_err(|e| Error::Ipc(format!("could not examine {}: {e}", path.display())))?;
        if exists {
            sources.push(path);
        }
    }
    if sources.is_empty() {
        return Ok(None);
    }

    let dir = reserve(&format!("{db_path}.set-aside-{}", timestamp()), |p| {
        fs::create_dir(p)
    })
    .map_err(|e| {
        Error::Ipc(format!(
            "could not create a set-aside directory for {db_path}: {e}; nothing was moved"
        ))
    })?;
    let mut aside = SetAside {
        dir,
        moved: Vec::new(),
    };
    for source in sources {
        let name: OsString = source.file_name().unwrap_or_default().to_os_string();
        let target = aside.dir.join(name);
        if let Err(e) = fs::rename(&source, &target) {
            let mut stranded = false;
            for (original, current) in aside.moved.iter().rev() {
                stranded |= fs::rename(current, original).is_err();
            }
            let outcome = if stranded {
                format!("some files are still in {}", aside.dir.display())
            } else {
                let _ = fs::remove_dir(&aside.dir);
                "nothing was moved".to_string()
            };
            return Err(Error::Ipc(format!(
                "could not move {} into {}: {e}; {outcome}",
                source.display(),
                aside.dir.display()
            )));
        }
        aside.moved.push((source, target));
    }
    Ok(Some(aside))
}

/// Deletes the database file (or directory) and every companion file at `db_path`. Set-aside
/// files and directories are left alone. A missing file is not an error; every other failure is,
/// and the remaining files are still attempted.
///
/// Only for erasing on request (`knowledge_clear_all`) and for removing what a failed rebuild
/// created itself.
pub fn remove_database_files(db_path: &str) -> Result<(), Error> {
    let mut failure: Option<Error> = None;
    let candidates = std::iter::once(PathBuf::from(db_path))
        .chain(COMPANION_SUFFIXES.iter().map(|s| companion(db_path, s)));
    for path in candidates {
        let result = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&path),
            Ok(_) => fs::remove_file(&path),
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                failure.get_or_insert_with(|| {
                    Error::Ipc(format!("failed to delete '{}': {e}", path.display()))
                });
            }
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_path(dir: &tempfile::TempDir) -> String {
        dir.path().join("t.db").to_str().unwrap().to_string()
    }

    fn write(db_path: &str, suffix: &str, content: &str) {
        fs::write(companion(db_path, suffix), content).unwrap();
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn only_a_path_lbug_would_rewrite_is_rewritten() {
        for unchanged in ["", ":memory:", ".lcg/db/liminis.db", "./t.db", "a~b/t.db"] {
            assert_eq!(path_as_lbug_opens_it(unchanged), unchanged);
        }
        let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
        let under_home = path_as_lbug_opens_it("~/x/t.db");
        assert_eq!(
            Path::new(&under_home),
            Path::new(&home).join("x").join("t.db")
        );

        let dir = tempfile::TempDir::new().unwrap();
        let messy = dir.path().join("a").join("..").join("t.db");
        assert_eq!(
            Path::new(&path_as_lbug_opens_it(messy.to_str().unwrap())),
            dir.path().join("t.db")
        );
    }

    #[test]
    fn set_aside_file_never_overwrites() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        let source = companion(&db, FROZEN_LOG_SUFFIX);
        let base = format!("{db}{FROZEN_LOG_SUFFIX}.set-aside");

        let mut targets = Vec::new();
        for content in ["first", "second", "third"] {
            fs::write(&source, content).unwrap();
            targets.push(set_aside_file(&source, &base).unwrap());
        }

        assert!(!source.exists());
        assert_eq!(read(&targets[0]), "first");
        assert_eq!(read(&targets[1]), "second");
        assert_eq!(read(&targets[2]), "third");
    }

    #[test]
    fn set_aside_file_reports_a_missing_source_and_leaves_no_placeholder() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        let err = set_aside_file(&companion(&db, WAL_SUFFIX), &format!("{db}.wal.corrupt"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not move"), "{err}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn set_aside_database_moves_everything_and_restores_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        write(&db, "", "data");
        for suffix in COMPANION_SUFFIXES {
            write(&db, suffix, suffix);
        }
        // Earlier set-aside files are not companions and stay where they are.
        write(&db, ".wal.corrupt-20260101-000000", "old");

        let aside = set_aside_database(&db).unwrap().unwrap();
        assert!(!Path::new(&db).exists());
        for suffix in COMPANION_SUFFIXES {
            assert!(!companion(&db, suffix).exists(), "{suffix}");
            assert_eq!(read(&aside.dir.join(format!("t.db{suffix}"))), *suffix);
        }
        assert_eq!(read(&aside.dir.join("t.db")), "data");
        assert!(companion(&db, ".wal.corrupt-20260101-000000").exists());

        // A failed attempt leaves partial new files behind.
        write(&db, "", "partial");
        write(&db, WAL_SUFFIX, "partial wal");
        write(&db, SHADOW_SUFFIX, "partial shadow");

        aside.restore(&db).unwrap();
        assert_eq!(read(Path::new(&db)), "data");
        for suffix in COMPANION_SUFFIXES {
            assert_eq!(read(&companion(&db, suffix)), *suffix);
        }
        assert!(!aside.dir.exists());
    }

    #[test]
    fn two_set_asides_in_one_second_get_different_directories() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        write(&db, "", "one");
        let first = set_aside_database(&db).unwrap().unwrap();
        write(&db, "", "two");
        let second = set_aside_database(&db).unwrap().unwrap();
        assert_ne!(first.dir, second.dir);
        assert_eq!(read(&first.dir.join("t.db")), "one");
        assert_eq!(read(&second.dir.join("t.db")), "two");
    }

    #[test]
    fn nothing_to_set_aside() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(set_aside_database(&db_path(&dir)).unwrap().is_none());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A parent that does not allow renames: nothing moves, and no directory is left.
    #[cfg(unix)]
    #[test]
    fn a_failed_move_leaves_everything_in_place() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        write(&db, "", "data");
        write(&db, FROZEN_LOG_SUFFIX, "frozen");
        let set_mode = |mode| {
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o500);
        // Root ignores the permission bits; nothing to test then.
        let enforced = fs::write(dir.path().join("probe"), "x").is_err();
        let results = enforced.then(|| {
            (
                set_aside_database(&db).map(|_| ()),
                set_aside_file(&companion(&db, FROZEN_LOG_SUFFIX), &format!("{db}.x")).map(|_| ()),
            )
        });
        set_mode(0o700);
        let Some((whole, single)) = results else {
            return;
        };
        assert!(whole.is_err());
        assert!(single.is_err());
        assert_eq!(read(Path::new(&db)), "data");
        assert_eq!(read(&companion(&db, FROZEN_LOG_SUFFIX)), "frozen");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_directory_at_the_database_path_is_moved_and_restored() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        fs::create_dir(&db).unwrap();
        fs::write(Path::new(&db).join("inner"), "x").unwrap();

        let aside = set_aside_database(&db).unwrap().unwrap();
        assert!(!Path::new(&db).exists());
        fs::write(&db, "partial").unwrap();
        aside.restore(&db).unwrap();
        assert_eq!(read(&Path::new(&db).join("inner")), "x");
    }

    #[test]
    fn leftovers_without_a_database() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        assert!(!has_leftovers_without_database(&db), "nothing at all");
        write(&db, ".checkpoint.apply.lock", "");
        write(&db, ".tmp", "");
        assert!(!has_leftovers_without_database(&db), "locks and temps only");
        for suffix in DATA_SUFFIXES {
            write(&db, suffix, "x");
            assert!(has_leftovers_without_database(&db), "{suffix}");
            fs::remove_file(companion(&db, suffix)).unwrap();
        }
        write(&db, "", "data");
        write(&db, FROZEN_LOG_SUFFIX, "x");
        assert!(!has_leftovers_without_database(&db), "database is there");
        assert!(!has_leftovers_without_database(":memory:"));
    }

    #[test]
    fn remove_database_files_leaves_set_aside_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        write(&db, FROZEN_LOG_SUFFIX, "x");
        write(&db, SHADOW_SUFFIX, "x");
        write(&db, ".wal.checkpoint.set-aside-20260101-000000", "kept");
        remove_database_files(&db).unwrap();
        assert!(!companion(&db, FROZEN_LOG_SUFFIX).exists());
        assert!(!companion(&db, SHADOW_SUFFIX).exists());
        assert!(companion(&db, ".wal.checkpoint.set-aside-20260101-000000").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_unlocked_or_missing_database_is_not_held() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db_path(&dir);
        assert!(!held_by_another_process(&db));
        write(&db, "", "data");
        assert!(!held_by_another_process(&db));
    }
}
