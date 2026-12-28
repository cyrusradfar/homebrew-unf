//! Snapshot batch processing and sidecar helpers for the watcher daemon.

use std::path::{Path, PathBuf};

use crate::engine::Engine;
use crate::types::EventType;

/// Writes the current UTC timestamp to the freshness sidecar file.
///
/// Called after each non-empty batch flush so the sentinel can verify
/// that snapshots are actively being recorded without opening SQLite.
///
/// Fire-and-forget: errors are silently discarded so a failed write never
/// interrupts the batch processing path.
pub(super) fn update_last_snapshot_time(storage_dir: &Path) {
    let path = crate::storage::last_snapshot_time_path(storage_dir);
    let now = chrono::Utc::now().to_rfc3339();
    let _ = std::fs::write(&path, now.as_bytes());
}

/// Processes a batch of debounced events, creating snapshots for each.
///
/// Converts absolute paths to relative paths and creates snapshots via the engine.
/// Skips binary files (returns None) and logs errors but does not crash on individual snapshot failures.
pub(super) fn process_batch(
    batch: Vec<(PathBuf, EventType)>,
    engine: &Engine,
    project_root: &Path,
) {
    for (path, event_type) in batch {
        let rel_path = match path.strip_prefix(project_root) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(_) => {
                eprintln!("Skipping path outside project root: {:?}", path);
                continue;
            }
        };
        match engine.create_snapshot(&rel_path, event_type) {
            Ok(Some(_snapshot)) => {
                // Successfully created snapshot
            }
            Ok(None) => {
                // Binary file, skipped silently
            }
            Err(e) => {
                eprintln!("Failed to create snapshot for {}: {}", rel_path, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_last_snapshot_time_writes_file() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        update_last_snapshot_time(dir.path());

        let sidecar = crate::storage::last_snapshot_time_path(dir.path());
        assert!(sidecar.exists(), "sidecar file must exist after write");

        let contents = std::fs::read_to_string(&sidecar).expect("read sidecar");
        let trimmed = contents.trim();
        // Must parse as a valid RFC 3339 timestamp
        trimmed
            .parse::<chrono::DateTime<chrono::Utc>>()
            .expect("sidecar content must be a valid RFC 3339 timestamp");
    }
}
