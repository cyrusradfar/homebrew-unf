//! Error types for the UNFUDGED filesystem flight recorder.
//!
//! Each subsystem defines its own error type using `thiserror`. The top-level
//! [`UnfError`] aggregates them for the binary boundary. This follows the SUPER
//! principle of explicit data flow: errors are values, not panics.

use thiserror::Error;

/// Top-level error type for the `unf` binary and public API.
///
/// Aggregates subsystem errors and adds application-level variants
/// for common user-facing conditions.
#[derive(Debug, Error)]
pub enum UnfError {
    /// Error from the content-addressable storage layer.
    #[error(transparent)]
    Cas(#[from] CasError),

    /// Error from the SQLite metadata layer.
    #[error(transparent)]
    Db(DbError),

    /// The on-disk store was created by a newer CLI than this binary.
    #[error(
        "Store schema v{store_version} is newer than this CLI supports (v{binary_version}). \
         Upgrade the CLI with `brew upgrade unf`."
    )]
    StoreTooNew {
        store_version: i64,
        binary_version: i64,
    },

    /// Error from the filesystem watcher.
    #[error(transparent)]
    Watcher(#[from] WatcherError),

    /// The current directory is not being watched.
    #[error("Not watching. Run 'unf watch' to start.")]
    NotInitialized,

    /// A CLI argument or parameter was invalid.
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    /// A time specification could not be parsed.
    ///
    /// Carries its own complete text — the time messages already name the
    /// offending input and teach the accepted grammars, so a
    /// `Invalid argument: ` prefix would only stack a second label on top.
    /// Shares [`ExitCode::InvalidArgument`] with [`UnfError::InvalidArgument`],
    /// so scripts that branch on exit code 3 keep working.
    #[error("{0}")]
    InvalidTime(String),

    /// No results matched the query.
    #[error("{0}")]
    NoResults(String),

    /// A configuration error occurred.
    #[error("Config error: {0}")]
    Config(String),
}

/// Errors from the content-addressable storage layer.
///
/// Covers I/O failures when reading or writing objects, missing-object
/// lookups, and integrity validation failures.
#[derive(Debug, Error)]
pub enum CasError {
    /// An I/O error occurred while accessing the object store.
    #[error("CAS I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// The requested content hash was not found in the object store.
    #[error("Object not found: {0}")]
    ObjectNotFound(String),

    /// Stored object bytes failed envelope or content-hash validation.
    #[error("Object integrity failure: {0}")]
    IntegrityFailure(String),
}

/// Errors from the SQLite metadata layer.
///
/// Covers raw SQLite failures and schema migration problems.
#[derive(Debug, Error)]
pub enum DbError {
    /// A SQLite operation failed.
    #[error("Database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A schema migration failed.
    #[error("Migration error: {0}")]
    Migration(String),

    /// The store schema is newer than this binary supports.
    #[error(
        "Store schema v{store_version} is newer than this CLI supports (v{binary_version}). \
         Upgrade the CLI with `brew upgrade unf`."
    )]
    StoreTooNew {
        store_version: i64,
        binary_version: i64,
    },
}

impl From<DbError> for UnfError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::StoreTooNew {
                store_version,
                binary_version,
            } => UnfError::StoreTooNew {
                store_version,
                binary_version,
            },
            other => UnfError::Db(other),
        }
    }
}

/// Errors from the filesystem watcher subsystem.
///
/// Covers notification library failures and underlying I/O errors.
#[derive(Debug, Error)]
pub enum WatcherError {
    /// The notification library reported an error.
    #[error("Watcher error: {0}")]
    Notify(#[from] notify::Error),

    /// An I/O error occurred in the watcher.
    #[error("Watcher I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience type alias used throughout the codebase.
pub type Result<T> = std::result::Result<T, UnfError>;

/// Process exit codes for the `unf` binary.
///
/// Maps specific error conditions to appropriate exit codes for shell scripting
/// and automation.
#[repr(i32)]
#[derive(Debug, Clone, Copy)]
pub enum ExitCode {
    /// General or unknown error.
    GeneralError = 1,
    /// Project not initialized (missing `.unfudged/`).
    NotInitialized = 2,
    /// Invalid argument or time specification.
    InvalidArgument = 3,
    /// No results matching query.
    NoResults = 4,
}

impl From<&UnfError> for ExitCode {
    fn from(err: &UnfError) -> Self {
        match err {
            UnfError::NotInitialized => ExitCode::NotInitialized,
            UnfError::InvalidArgument(_) => ExitCode::InvalidArgument,
            UnfError::InvalidTime(_) => ExitCode::InvalidArgument,
            UnfError::NoResults(_) => ExitCode::NoResults,
            _ => ExitCode::GeneralError,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_initialized_message() {
        let err = UnfError::NotInitialized;
        assert_eq!(err.to_string(), "Not watching. Run 'unf watch' to start.");
    }

    #[test]
    fn invalid_argument_message() {
        let err = UnfError::InvalidArgument("bad --flag value".to_string());
        assert_eq!(err.to_string(), "Invalid argument: bad --flag value");
    }

    #[test]
    fn invalid_time_message_has_no_prefix() {
        // The time messages carry their own wording. A `Invalid argument: `
        // prefix here would render as `error: Invalid argument: not a time: …`.
        let err = UnfError::InvalidTime("not a time: \"abc\"".to_string());
        assert_eq!(err.to_string(), "not a time: \"abc\"");
    }

    #[test]
    fn no_results_message() {
        let err = UnfError::NoResults("No history for test.txt.".to_string());
        assert_eq!(err.to_string(), "No history for test.txt.");
    }

    #[test]
    fn cas_io_error_converts() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let cas_err = CasError::from(io_err);
        let unf_err = UnfError::from(cas_err);
        assert!(unf_err.to_string().contains("CAS I/O error"));
    }

    #[test]
    fn cas_object_not_found_message() {
        let err = CasError::ObjectNotFound("deadbeef".to_string());
        assert_eq!(err.to_string(), "Object not found: deadbeef");
    }

    #[test]
    fn cas_integrity_failure_message() {
        let err = CasError::IntegrityFailure("bad magic".to_string());
        assert_eq!(err.to_string(), "Object integrity failure: bad magic");
    }

    #[test]
    fn db_migration_error_message() {
        let err = DbError::Migration("v2 schema failed".to_string());
        assert_eq!(err.to_string(), "Migration error: v2 schema failed");
    }

    #[test]
    fn store_too_new_message_names_both_versions_and_upgrade() {
        let err = UnfError::StoreTooNew {
            store_version: 6,
            binary_version: 5,
        };
        let msg = err.to_string();
        assert!(msg.contains("v6"), "{msg}");
        assert!(msg.contains("v5"), "{msg}");
        assert!(msg.contains("brew upgrade unf"), "{msg}");
        assert_eq!(ExitCode::from(&err) as i32, 1);
    }

    #[test]
    fn db_store_too_new_converts_to_unf_error() {
        let err = UnfError::from(DbError::StoreTooNew {
            store_version: 6,
            binary_version: 5,
        });
        match err {
            UnfError::StoreTooNew {
                store_version,
                binary_version,
            } => {
                assert_eq!(store_version, 6);
                assert_eq!(binary_version, 5);
            }
            other => panic!("expected StoreTooNew, got {other:?}"),
        }
    }

    #[test]
    fn db_error_converts_to_unf_error() {
        let db_err = DbError::Migration("failed".to_string());
        let unf_err = UnfError::from(db_err);
        assert!(unf_err.to_string().contains("Migration error"));
    }

    #[test]
    fn watcher_io_error_converts() {
        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let watch_err = WatcherError::from(io_err);
        let unf_err = UnfError::from(watch_err);
        assert!(unf_err.to_string().contains("Watcher I/O error"));
    }

    #[test]
    fn error_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<UnfError>();
        assert_send_sync::<CasError>();
        assert_send_sync::<DbError>();
        assert_send_sync::<WatcherError>();
    }

    #[test]
    fn exit_code_not_initialized() {
        let err = UnfError::NotInitialized;
        let code = ExitCode::from(&err);
        assert_eq!(code as i32, 2);
    }

    #[test]
    fn exit_code_invalid_argument() {
        let err = UnfError::InvalidArgument("bad time".to_string());
        let code = ExitCode::from(&err);
        assert_eq!(code as i32, 3);
    }

    #[test]
    fn exit_code_invalid_time_matches_invalid_argument() {
        // Contract: `InvalidTime` is a rendering change only. Scripts that
        // branch on exit code 3 for a bad `--at` value must keep working, so
        // this must stay equal to the `InvalidArgument` code above.
        let err = UnfError::InvalidTime("not a time: \"abc\"".to_string());
        let code = ExitCode::from(&err);
        assert_eq!(code as i32, 3);
        assert_eq!(
            code as i32,
            ExitCode::from(&UnfError::InvalidArgument("x".to_string())) as i32
        );
    }

    #[test]
    fn exit_code_no_results() {
        let err = UnfError::NoResults("No history".to_string());
        let code = ExitCode::from(&err);
        assert_eq!(code as i32, 4);
    }

    #[test]
    fn exit_code_general_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let cas_err = CasError::from(io_err);
        let unf_err = UnfError::from(cas_err);
        let code = ExitCode::from(&unf_err);
        assert_eq!(code as i32, 1);
    }
}
