//! Snapshot capture helpers for regular files and symlinks.

use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::error::{CasError, UnfError};
use crate::types::{ContentHash, FileKind, Snapshot};

use super::cas;
use super::db;

/// Data needed to insert one snapshot row.
pub(super) struct SnapshotData {
    pub content_hash: ContentHash,
    pub size_bytes: u64,
    pub line_count: u64,
    pub lines_added: u64,
    pub lines_removed: u64,
    pub file_kind: FileKind,
    pub file_mode: Option<u32>,
}

struct CapturedContent {
    bytes: Vec<u8>,
    file_kind: FileKind,
    file_mode: Option<u32>,
}

/// Captures a regular file or symlink and computes its diff stats.
///
/// Returns `None` when the content is binary or when content, kind, and mode
/// all match the previous snapshot.
pub(super) fn prepare_create_or_modify(
    conn: &Connection,
    project_root: &Path,
    objects_path: &Path,
    file_path: &str,
    timestamp: DateTime<Utc>,
) -> Result<Option<SnapshotData>, UnfError> {
    let Some(captured) = capture_file(project_root, file_path)? else {
        return Ok(None);
    };

    let content_hash = cas::hash_content(&captured.bytes);
    let line_count = cas::count_lines(&captured.bytes);
    let Some((lines_added, lines_removed)) = compute_diff_stats(
        conn,
        objects_path,
        file_path,
        timestamp,
        &content_hash,
        line_count,
        &captured,
    )?
    else {
        return Ok(None);
    };

    cas::store_object(objects_path, &content_hash, &captured.bytes)?;

    Ok(Some(SnapshotData {
        content_hash,
        size_bytes: captured.bytes.len() as u64,
        line_count,
        lines_added,
        lines_removed,
        file_kind: captured.file_kind,
        file_mode: captured.file_mode,
    }))
}

fn capture_file(project_root: &Path, file_path: &str) -> Result<Option<CapturedContent>, UnfError> {
    let full_path = project_root.join(file_path);
    let metadata = fs::symlink_metadata(&full_path).map_err(CasError::Io)?;

    if metadata.file_type().is_symlink() {
        let target = fs::read_link(&full_path).map_err(CasError::Io)?;
        return Ok(Some(CapturedContent {
            bytes: symlink_target_bytes(&target),
            file_kind: FileKind::Symlink,
            file_mode: None,
        }));
    }

    let content = fs::read(&full_path).map_err(CasError::Io)?;
    if crate::watcher::filter::is_likely_binary(&content) {
        return Ok(None);
    }
    Ok(Some(CapturedContent {
        bytes: content,
        file_kind: FileKind::File,
        file_mode: file_mode(&metadata),
    }))
}

fn compute_diff_stats(
    conn: &Connection,
    objects_path: &Path,
    file_path: &str,
    timestamp: DateTime<Utc>,
    content_hash: &ContentHash,
    line_count: u64,
    captured: &CapturedContent,
) -> Result<Option<(u64, u64)>, UnfError> {
    match db::get_latest_snapshot_at(conn, file_path, timestamp) {
        Ok(Some(prev)) => {
            let same_content = prev.content_hash == *content_hash;
            let same_metadata =
                prev.file_kind == captured.file_kind && prev.file_mode == captured.file_mode;
            if same_content && same_metadata {
                return Ok(None);
            }
            if same_content {
                return Ok(Some((0, 0)));
            }
            Ok(Some(diff_against_previous(
                objects_path,
                &prev,
                &captured.bytes,
            )))
        }
        Ok(None) => Ok(Some((line_count, 0))),
        Err(_) => Ok(Some((0, 0))),
    }
}

fn diff_against_previous(objects_path: &Path, prev: &Snapshot, content: &[u8]) -> (u64, u64) {
    match cas::load_object(objects_path, &prev.content_hash) {
        Ok(old_content) => {
            let stats = crate::diff::compute_diff_stats(&old_content, content);
            (stats.lines_added as u64, stats.lines_removed as u64)
        }
        Err(_) => (0, 0),
    }
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::types::EventType;
    use tempfile::TempDir;

    fn setup() -> (TempDir, TempDir, Engine) {
        let project = TempDir::new().expect("project");
        let storage = TempDir::new().expect("storage");
        let engine = Engine::init(project.path(), storage.path()).expect("engine");
        (project, storage, engine)
    }

    #[test]
    fn captures_regular_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let (project, _storage, engine) = setup();
        let path = project.path().join("run.sh");
        fs::write(&path, "#!/bin/sh\necho run\n").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");

        let snap = engine
            .create_snapshot("run.sh", EventType::Create)
            .expect("snapshot")
            .expect("snapshot exists");
        assert_eq!(snap.file_kind, FileKind::File);
        assert_eq!(snap.file_mode, Some(0o755));
        let stored = &engine.get_file_history("run.sh").expect("history")[0];
        assert_eq!(stored.file_mode, Some(0o755));
    }

    #[test]
    fn captures_symlink_target_as_symlink_kind() {
        let (project, _storage, engine) = setup();
        fs::write(project.path().join("README.md"), "hello\n").expect("write target");
        std::os::unix::fs::symlink("README.md", project.path().join("link.md")).expect("symlink");

        let snap = engine
            .create_snapshot("link.md", EventType::Create)
            .expect("snapshot")
            .expect("snapshot exists");
        assert_eq!(snap.file_kind, FileKind::Symlink);
        assert_eq!(snap.file_mode, None);
        assert_eq!(
            engine
                .load_content(&snap.content_hash)
                .expect("load target"),
            b"README.md"
        );
        let stored = &engine.get_file_history("link.md").expect("history")[0];
        assert_eq!(stored.file_kind, FileKind::Symlink);
    }

    #[test]
    fn chmod_only_change_creates_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let (project, _storage, engine) = setup();
        let path = project.path().join("run.sh");
        fs::write(&path, "#!/bin/sh\n").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        engine
            .create_snapshot("run.sh", EventType::Create)
            .expect("create")
            .expect("exists");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let modified = engine
            .create_snapshot("run.sh", EventType::Modify)
            .expect("modify")
            .expect("metadata change must create a snapshot");
        assert_eq!(modified.file_mode, Some(0o755));
        assert_eq!(modified.lines_added, 0);
        assert_eq!(modified.lines_removed, 0);
        assert_eq!(engine.get_file_history("run.sh").expect("history").len(), 2);
    }

    #[test]
    fn retargeting_symlink_creates_snapshot() {
        let (project, _storage, engine) = setup();
        fs::write(project.path().join("a.md"), "a\n").expect("write a");
        fs::write(project.path().join("b.md"), "b\n").expect("write b");
        let link = project.path().join("link.md");
        std::os::unix::fs::symlink("a.md", &link).expect("symlink");
        engine
            .create_snapshot("link.md", EventType::Create)
            .expect("create")
            .expect("exists");

        fs::remove_file(&link).expect("remove link");
        std::os::unix::fs::symlink("b.md", &link).expect("symlink");
        let snap = engine
            .create_snapshot("link.md", EventType::Modify)
            .expect("modify")
            .expect("retarget must create a snapshot");
        assert_eq!(snap.content_hash, cas::hash_content(b"b.md"));
        assert_eq!(
            engine.get_file_history("link.md").expect("history").len(),
            2
        );
    }
}
