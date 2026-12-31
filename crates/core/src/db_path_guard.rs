//! Windows only: refuse a database path that lbug cannot handle (issue #1080, ADR-1080).
//!
//! On Windows, lbug 0.24.1 converts the database path through the ANSI code page during
//! checkpoint cleanup, and fails for non-ASCII characters
//! ([LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553), open). Such a
//! database opens and accepts writes first, then refuses further writes and may not reopen, so
//! lcg refuses the path before lbug opens or creates anything.
//!
//! [`crate::db::Db::open_with`] calls [`check_database_path`], which covers every open. Code that
//! moves, deletes or overwrites database files *before* opening, and the service's startup (which
//! migrates a legacy workspace first), must call it themselves.
//!
//! **Removing this check** once upstream ships a fix: delete this module, follow the compiler to
//! its call sites, and enable the ignored test
//! `non_ascii_database_path_survives_checkpoint_and_reopen` in
//! `crates/core/tests/windows_checkpoint_719.rs`.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use crate::error::Error;

/// On Windows, returns [`Error::UnsupportedDatabasePath`] when `db_path`, resolved to an
/// absolute path, contains a non-ASCII character. Always `Ok` on other platforms. Reads nothing
/// from the file system.
pub fn check_database_path(db_path: &str) -> Result<(), Error> {
    if !cfg!(windows) {
        return Ok(());
    }
    refuse_non_ascii(db_path, std::env::var_os("USERPROFILE").as_deref())
}

/// The platform-neutral rule. Resolves `db_path` the way lbug 0.24.1's `StorageUtils::expandPath`
/// does: `""` and `:memory:` are in-memory, a leading `~` is replaced by `home` (string
/// concatenation), and the result is made absolute lexically. Symlinks and junctions are not
/// followed, because lbug works from the lexical path.
fn refuse_non_ascii(db_path: &str, home: Option<&OsStr>) -> Result<(), Error> {
    if db_path.is_empty() || db_path == ":memory:" {
        return Ok(());
    }
    let expanded: OsString = match db_path.strip_prefix('~') {
        Some(rest) => {
            let mut s = home.unwrap_or_default().to_os_string();
            s.push(rest);
            s
        }
        None => db_path.into(),
    };
    let resolved = std::path::absolute(&expanded).unwrap_or_else(|_| PathBuf::from(&expanded));
    if resolved.as_os_str().as_encoded_bytes().is_ascii() {
        return Ok(());
    }
    Err(Error::UnsupportedDatabasePath {
        path: resolved.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused_path(db_path: &str, home: Option<&str>) -> Option<String> {
        match refuse_non_ascii(db_path, home.map(OsStr::new)) {
            Ok(()) => None,
            Err(Error::UnsupportedDatabasePath { path }) => Some(path),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    /// An absolute path for the platform running the test.
    fn abs(tail: &str) -> String {
        if cfg!(windows) {
            format!(r"C:\{}", tail.replace('/', r"\"))
        } else {
            format!("/{tail}")
        }
    }

    #[test]
    fn ascii_paths_are_accepted() {
        assert_eq!(refused_path(&abs("data/t.db"), None), None);
        assert_eq!(
            refused_path(&abs("Program Data/my workspace/t.db"), None),
            None
        );
    }

    #[test]
    fn non_ascii_folder_or_file_name_is_refused() {
        for tail in [
            "Users/José/t.db",
            "データ/t.db",
            "data/café.db",
            "data/é/t.db",
        ] {
            let path = abs(tail);
            assert_eq!(refused_path(&path, None), Some(path.clone()), "{tail}");
        }
    }

    #[test]
    fn in_memory_paths_are_exempt() {
        assert_eq!(refused_path("", None), None);
        assert_eq!(refused_path(":memory:", None), None);
    }

    #[test]
    fn tilde_is_judged_after_home_expansion() {
        let refused = refused_path("~/db/t.db", Some(&abs("Users/José"))).expect("refused");
        assert!(refused.contains("José"), "{refused}");
        assert_eq!(refused_path("~/db/t.db", Some(&abs("Users/jose"))), None);
    }

    #[test]
    fn message_names_the_path_the_remedy_and_the_upstream_issue() {
        let path = abs("データ/t.db");
        let err = refuse_non_ascii(&path, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&path), "{msg}");
        assert!(msg.contains("non-ASCII characters"), "{msg}");
        assert!(msg.contains("only ASCII characters"), "{msg}");
        assert!(
            msg.contains("https://github.com/LadybugDB/ladybug/issues/1553"),
            "{msg}"
        );
        // FR-005: never mistaken for a damaged database.
        assert!(!crate::error::is_recoverable_open_error(&msg), "{msg}");
    }

    #[cfg(not(windows))]
    #[test]
    fn non_ascii_paths_are_accepted_off_windows() {
        check_database_path("/data/データ/t.db").expect("macOS and Linux are unaffected");
    }
}
