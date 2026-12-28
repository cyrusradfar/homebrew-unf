//! Snapshot capture helpers for regular files and symlinks.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::error::{CasError, UnfError};
use crate::types::{ContentHash, EventType, FileKind, Snapshot};

use super::cas;
use super::db;
use super::Engine;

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

impl Engine {
    /// Reads the completed baseline scan marker fingerprint, if any.
    pub(crate) fn scan_marker(&self) -> Result<Option<String>, UnfError> {
        Ok(db::meta::get_meta(&self.conn, db::meta::SCAN_MARKER)?)
    }

    /// Records the completed baseline scan fingerprint.
    pub(crate) fn set_scan_marker(&self, fingerprint: &str) -> Result<(), UnfError> {
        db::meta::set_meta(&self.conn, db::meta::SCAN_MARKER, fingerprint)?;
        Ok(())
    }

    /// Records one path from a baseline scan through the capture pipeline.
    ///
    /// Uses `Create` when the path has no history or its latest snapshot is a
    /// `Delete`; otherwise uses `Modify`. Returns `Ok(None)` for unchanged or
    /// binary paths and for paths that vanished or became directories.
    pub(crate) fn capture_scan_path(&self, file_path: &str) -> Result<Option<Snapshot>, UnfError> {
        let timestamp = Utc::now();
        let event_type = scan_event_type(&self.conn, file_path, timestamp)?;
        let data = match prepare_create_or_modify(
            &self.conn,
            &self.project_root,
            &self.objects_path,
            file_path,
            timestamp,
        ) {
            Ok(Some(data)) => data,
            Ok(None) => return Ok(None),
            Err(err) if is_skipped_path_error(&err) => return Ok(None),
            Err(err) => return Err(err),
        };

        let id = db::insert_snapshot_with_meta(
            &self.conn,
            file_path,
            &data.content_hash,
            data.size_bytes,
            timestamp,
            &event_type,
            data.line_count,
            data.lines_added,
            data.lines_removed,
            &data.file_kind,
            data.file_mode,
        )?;

        Ok(Some(Snapshot {
            id,
            file_path: file_path.to_string(),
            content_hash: data.content_hash,
            size_bytes: data.size_bytes,
            timestamp,
            event_type,
            line_count: data.line_count,
            lines_added: data.lines_added,
            lines_removed: data.lines_removed,
            file_kind: data.file_kind,
            file_mode: data.file_mode,
        }))
    }
}

fn scan_event_type(
    conn: &Connection,
    file_path: &str,
    timestamp: DateTime<Utc>,
) -> Result<EventType, UnfError> {
    let previous = db::get_latest_snapshot_at(conn, file_path, timestamp)?;
    Ok(match previous {
        Some(prev) if prev.event_type != EventType::Delete => EventType::Modify,
        _ => EventType::Create,
    })
}

fn is_skipped_path_error(err: &UnfError) -> bool {
    let UnfError::Cas(CasError::Io(io_err)) = err else {
        return false;
    };
    matches!(
        io_err.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
    )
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

    fn object_names(storage: &TempDir) -> Vec<String> {
        cas::list_all_objects(&storage.path().join("objects")).expect("list objects")
    }

    fn pause() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    #[test]
    fn scan_new_file_inserts_create() {
        let (project, storage, engine) = setup();
        fs::write(project.path().join("notes.txt"), "alpha\nbeta\n").expect("write");

        let snap = engine
            .capture_scan_path("notes.txt")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(snap.event_type, EventType::Create);
        assert_eq!(snap.file_path, "notes.txt");
        assert_eq!(snap.file_kind, FileKind::File);
        assert_eq!(snap.line_count, 2);
        assert_eq!(snap.lines_added, 2);
        assert_eq!(snap.lines_removed, 0);
        assert_eq!(engine.get_snapshot_count().expect("count"), 1);
        assert_eq!(object_names(&storage).len(), 1);
    }

    #[test]
    fn scan_changed_file_inserts_modify_with_diff_stats() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("modify.txt");
        fs::write(&path, "line1\nline2\nline3\n").expect("write");
        engine
            .capture_scan_path("modify.txt")
            .expect("scan")
            .expect("snapshot");
        pause();
        fs::write(&path, "line1\nline3\nnewline1\nnewline2\n").expect("write");

        let snap = engine
            .capture_scan_path("modify.txt")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(snap.event_type, EventType::Modify);
        assert_eq!(snap.line_count, 4);
        assert_eq!(snap.lines_added, 2);
        assert_eq!(snap.lines_removed, 1);
        assert_eq!(
            engine
                .get_file_history("modify.txt")
                .expect("history")
                .len(),
            2
        );
    }

    #[test]
    fn scan_unchanged_file_writes_no_row_or_object() {
        let (project, storage, engine) = setup();
        fs::write(project.path().join("same.txt"), "same\n").expect("write");
        engine
            .capture_scan_path("same.txt")
            .expect("scan")
            .expect("snapshot");
        let objects_before = object_names(&storage);
        let size_before = engine.get_store_size().expect("size");

        let second = engine.capture_scan_path("same.txt").expect("scan");
        assert!(second.is_none());
        assert_eq!(engine.get_snapshot_count().expect("count"), 1);
        assert_eq!(object_names(&storage), objects_before);
        assert_eq!(engine.get_store_size().expect("size"), size_before);
    }

    #[test]
    fn scan_permission_only_change_creates_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let (project, _storage, engine) = setup();
        let path = project.path().join("run.sh");
        fs::write(&path, "#!/bin/sh\n").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        engine
            .capture_scan_path("run.sh")
            .expect("scan")
            .expect("snapshot");
        pause();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");

        let snap = engine
            .capture_scan_path("run.sh")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(snap.event_type, EventType::Modify);
        assert_eq!(snap.file_mode, Some(0o755));
        assert_eq!(snap.lines_added, 0);
        assert_eq!(snap.lines_removed, 0);
        assert_eq!(engine.get_file_history("run.sh").expect("history").len(), 2);
    }

    #[test]
    fn scan_symlink_retarget_creates_snapshot() {
        let (project, _storage, engine) = setup();
        fs::write(project.path().join("a.md"), "a\n").expect("write");
        fs::write(project.path().join("b.md"), "b\n").expect("write");
        let link = project.path().join("link.md");
        std::os::unix::fs::symlink("a.md", &link).expect("symlink");

        let first = engine
            .capture_scan_path("link.md")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(first.event_type, EventType::Create);
        assert_eq!(first.file_kind, FileKind::Symlink);
        assert_eq!(first.file_mode, None);
        assert_eq!(
            engine.load_content(&first.content_hash).expect("content"),
            b"a.md"
        );

        pause();
        fs::remove_file(&link).expect("remove");
        std::os::unix::fs::symlink("b.md", &link).expect("symlink");
        let second = engine
            .capture_scan_path("link.md")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(second.event_type, EventType::Modify);
        assert_eq!(second.content_hash, cas::hash_content(b"b.md"));
        assert_eq!(
            engine.load_content(&second.content_hash).expect("content"),
            b"b.md"
        );
        assert_eq!(
            engine.get_file_history("link.md").expect("history").len(),
            2
        );
    }

    #[test]
    fn scan_recreate_after_delete_inserts_create() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("again.txt");
        fs::write(&path, "v1\n").expect("write");
        engine
            .capture_scan_path("again.txt")
            .expect("scan")
            .expect("snapshot");
        fs::remove_file(&path).expect("remove");
        pause();
        engine
            .create_snapshot("again.txt", EventType::Delete)
            .expect("delete")
            .expect("snapshot");
        pause();
        fs::write(&path, "v2\n").expect("write");

        let snap = engine
            .capture_scan_path("again.txt")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(snap.event_type, EventType::Create);
        let history = engine.get_file_history("again.txt").expect("history");
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].event_type, EventType::Create);
    }

    #[test]
    fn scan_binary_file_is_skipped() {
        let (project, storage, engine) = setup();
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        fs::write(project.path().join("image.png"), png).expect("write");

        let result = engine.capture_scan_path("image.png").expect("scan");
        assert!(result.is_none());
        assert_eq!(engine.get_snapshot_count().expect("count"), 0);
        assert!(object_names(&storage).is_empty());
    }

    #[test]
    fn scan_vanished_or_directory_path_skips_without_delete_row() {
        let (project, _storage, engine) = setup();
        fs::create_dir(project.path().join("folder")).expect("dir");

        assert!(engine
            .capture_scan_path("folder")
            .expect("scan dir")
            .is_none());
        assert!(engine
            .capture_scan_path("missing.txt")
            .expect("scan missing")
            .is_none());

        let path = project.path().join("gone.txt");
        fs::write(&path, "content\n").expect("write");
        engine
            .capture_scan_path("gone.txt")
            .expect("scan")
            .expect("snapshot");
        fs::remove_file(&path).expect("remove");
        assert!(engine
            .capture_scan_path("gone.txt")
            .expect("scan gone")
            .is_none());

        let history = engine.get_file_history("gone.txt").expect("history");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].event_type, EventType::Create);
        assert_eq!(engine.get_snapshot_count().expect("count"), 1);
    }

    #[test]
    fn scan_symlink_and_modes_match_live_capture() {
        use std::os::unix::fs::PermissionsExt;

        let (project, _storage, engine) = setup();
        fs::write(project.path().join("live.sh"), "#!/bin/sh\necho hi\n").expect("write");
        fs::write(project.path().join("scan.sh"), "#!/bin/sh\necho hi\n").expect("write");
        fs::set_permissions(
            project.path().join("live.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        fs::set_permissions(
            project.path().join("scan.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        fs::write(project.path().join("target.md"), "target\n").expect("write");
        std::os::unix::fs::symlink("target.md", project.path().join("live.link")).expect("symlink");
        std::os::unix::fs::symlink("target.md", project.path().join("scan.link")).expect("symlink");

        let live_file = engine
            .create_snapshot("live.sh", EventType::Create)
            .expect("live")
            .expect("snapshot");
        let scan_file = engine
            .capture_scan_path("scan.sh")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(scan_file.file_kind, live_file.file_kind);
        assert_eq!(scan_file.file_mode, live_file.file_mode);
        assert_eq!(scan_file.content_hash, live_file.content_hash);
        assert_eq!(scan_file.file_mode, Some(0o755));

        let live_link = engine
            .create_snapshot("live.link", EventType::Create)
            .expect("live")
            .expect("snapshot");
        let scan_link = engine
            .capture_scan_path("scan.link")
            .expect("scan")
            .expect("snapshot");
        assert_eq!(scan_link.file_kind, live_link.file_kind);
        assert_eq!(scan_link.file_mode, live_link.file_mode);
        assert_eq!(scan_link.content_hash, live_link.content_hash);
        assert_eq!(
            engine
                .load_content(&scan_link.content_hash)
                .expect("content"),
            b"target.md"
        );
    }

    #[test]
    fn scan_marker_round_trips_through_meta_table() {
        let (_project, _storage, engine) = setup();
        assert_eq!(engine.scan_marker().expect("read marker"), None);

        engine
            .set_scan_marker("v1:force=0:dirs=")
            .expect("write marker");
        assert_eq!(
            engine.scan_marker().expect("read marker"),
            Some("v1:force=0:dirs=".to_string())
        );

        engine
            .set_scan_marker("v1:force=1:dirs=6:target;")
            .expect("replace marker");
        assert_eq!(
            engine.scan_marker().expect("read marker"),
            Some("v1:force=1:dirs=6:target;".to_string())
        );
    }

    #[test]
    fn repeated_scan_over_unchanged_tree_adds_zero_rows_or_objects() {
        use std::os::unix::fs::PermissionsExt;

        let (project, storage, engine) = setup();
        fs::write(project.path().join("a.txt"), "shared\n").expect("write");
        fs::write(project.path().join("b.txt"), "shared\n").expect("write");
        fs::write(project.path().join("run.sh"), "#!/bin/sh\n").expect("write");
        fs::set_permissions(
            project.path().join("run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        std::os::unix::fs::symlink("a.txt", project.path().join("link.md")).expect("symlink");

        let paths = ["a.txt", "b.txt", "run.sh", "link.md"];
        for path in paths {
            assert!(
                engine.capture_scan_path(path).expect("scan").is_some(),
                "{path} should capture"
            );
        }
        let rows = engine.get_snapshot_count().expect("count");
        assert_eq!(rows, paths.len() as u64);
        let objects = object_names(&storage);
        let store_size = engine.get_store_size().expect("size");
        assert_eq!(objects.len(), 3, "identical content is stored once");

        for path in paths {
            assert!(
                engine.capture_scan_path(path).expect("rescan").is_none(),
                "{path} should be unchanged"
            );
        }
        assert_eq!(engine.get_snapshot_count().expect("count"), rows);
        assert_eq!(object_names(&storage), objects);
        assert_eq!(engine.get_store_size().expect("size"), store_size);
    }
}
