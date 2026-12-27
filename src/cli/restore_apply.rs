//! Filesystem application for `unf restore`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::engine::Engine;
use crate::error::UnfError;
use crate::types::{EventType, FileKind, Snapshot};

/// Restores a single snapshot to disk.
pub(super) fn restore_file(
    project_root: &Path,
    engine: &Engine,
    file_path: &str,
    snapshot: &Snapshot,
) -> Result<(), UnfError> {
    let content = engine.load_content(&snapshot.content_hash)?;
    let full_path = project_root.join(file_path);
    ensure_parent_dir(&full_path, file_path)?;

    match snapshot.file_kind {
        FileKind::File => restore_regular(&full_path, file_path, &content, snapshot.file_mode),
        FileKind::Symlink => restore_symlink(&full_path, file_path, &content),
    }
}

/// Creates a safety snapshot of all currently tracked files and symlinks.
pub(super) fn create_safety_snapshot(project_root: &Path, engine: &Engine) -> Result<(), UnfError> {
    for file_path in engine.get_all_tracked_files()? {
        let full_path = project_root.join(&file_path);
        let should_snapshot = fs::symlink_metadata(&full_path)
            .map(|meta| meta.file_type().is_file() || meta.file_type().is_symlink())
            .unwrap_or(false);
        if should_snapshot {
            engine.create_snapshot(&file_path, EventType::Modify)?;
        }
    }
    Ok(())
}

fn ensure_parent_dir(full_path: &Path, file_path: &str) -> Result<(), UnfError> {
    if let Some(parent) = full_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            UnfError::InvalidArgument(format!(
                "Failed to create directories for {}: {}",
                file_path, e
            ))
        })?;
    }
    Ok(())
}

fn restore_regular(
    full_path: &Path,
    file_path: &str,
    content: &[u8],
    file_mode: Option<u32>,
) -> Result<(), UnfError> {
    prepare_regular_target(full_path, file_path)?;
    fs::write(full_path, content).map_err(|e| {
        UnfError::InvalidArgument(format!("Failed to write file {}: {}", file_path, e))
    })?;
    apply_mode(full_path, file_mode, file_path)
}

/// Rejects a directory and removes a symlink before writing a regular file.
fn prepare_regular_target(full_path: &Path, file_path: &str) -> Result<(), UnfError> {
    match fs::symlink_metadata(full_path) {
        Ok(meta) if meta.is_dir() => Err(directory_in_the_way(file_path)),
        Ok(meta) if meta.file_type().is_symlink() => remove_existing(full_path, file_path),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(inspect_error(file_path, &e)),
    }
}

/// Removes an existing regular file or symlink, but never a directory.
fn clear_existing_file(full_path: &Path, file_path: &str) -> Result<(), UnfError> {
    match fs::symlink_metadata(full_path) {
        Ok(meta) if meta.is_dir() => Err(directory_in_the_way(file_path)),
        Ok(_) => remove_existing(full_path, file_path),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(inspect_error(file_path, &e)),
    }
}

fn directory_in_the_way(file_path: &str) -> UnfError {
    UnfError::InvalidArgument(format!(
        "Cannot restore {}: a directory is in the way",
        file_path
    ))
}

fn remove_existing(full_path: &Path, file_path: &str) -> Result<(), UnfError> {
    fs::remove_file(full_path)
        .map_err(|e| UnfError::InvalidArgument(format!("Failed to replace {}: {}", file_path, e)))
}

fn inspect_error(file_path: &str, error: &std::io::Error) -> UnfError {
    UnfError::InvalidArgument(format!("Failed to inspect {}: {}", file_path, error))
}

#[cfg(unix)]
fn apply_mode(full_path: &Path, file_mode: Option<u32>, file_path: &str) -> Result<(), UnfError> {
    use std::os::unix::fs::PermissionsExt;
    let Some(mode) = file_mode else {
        return Ok(());
    };
    fs::set_permissions(full_path, fs::Permissions::from_mode(mode)).map_err(|e| {
        UnfError::InvalidArgument(format!(
            "Failed to restore permissions for {}: {}",
            file_path, e
        ))
    })
}

#[cfg(not(unix))]
fn apply_mode(
    _full_path: &Path,
    _file_mode: Option<u32>,
    _file_path: &str,
) -> Result<(), UnfError> {
    Ok(())
}

#[cfg(unix)]
fn restore_symlink(full_path: &Path, file_path: &str, target: &[u8]) -> Result<(), UnfError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    clear_existing_file(full_path, file_path)?;
    let target_path = Path::new(OsStr::from_bytes(target));
    std::os::unix::fs::symlink(target_path, full_path).map_err(|e| {
        UnfError::InvalidArgument(format!("Failed to restore symlink {}: {}", file_path, e))
    })
}

#[cfg(not(unix))]
fn restore_symlink(_full_path: &Path, file_path: &str, _target: &[u8]) -> Result<(), UnfError> {
    Err(UnfError::InvalidArgument(format!(
        "Cannot restore symlink {}: symlinks are supported on Unix only",
        file_path
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup() -> (TempDir, TempDir, Engine) {
        let project = TempDir::new().expect("project");
        let storage = TempDir::new().expect("storage");
        let engine = Engine::init(project.path(), storage.path()).expect("engine");
        (project, storage, engine)
    }

    #[test]
    fn restores_executable_mode() {
        use std::os::unix::fs::PermissionsExt;

        let (project, _storage, engine) = setup();
        let path = project.path().join("run.sh");
        fs::write(&path, "#!/bin/sh\necho original\n").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let snap = engine
            .create_snapshot("run.sh", EventType::Create)
            .expect("snapshot")
            .expect("exists");

        fs::write(&path, "broken\n").expect("overwrite");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        restore_file(project.path(), &engine, "run.sh", &snap).expect("restore");

        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "#!/bin/sh\necho original\n"
        );
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn restores_symlink_and_replaces_regular_file() {
        let (project, _storage, engine) = setup();
        fs::write(project.path().join("README.md"), "hello\n").expect("write target");
        std::os::unix::fs::symlink("README.md", project.path().join("link.md")).expect("symlink");
        let snap = engine
            .create_snapshot("link.md", EventType::Create)
            .expect("snapshot")
            .expect("exists");

        fs::remove_file(project.path().join("link.md")).expect("remove");
        fs::write(project.path().join("link.md"), "not a link\n").expect("replace");
        restore_file(project.path(), &engine, "link.md", &snap).expect("restore");

        let meta = fs::symlink_metadata(project.path().join("link.md")).expect("meta");
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(project.path().join("link.md")).expect("target"),
            Path::new("README.md")
        );
    }

    #[test]
    fn regular_restore_does_not_write_through_existing_symlink() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("victim");
        fs::write(&path, "original\n").expect("write");
        let snap = engine
            .create_snapshot("victim", EventType::Create)
            .expect("snapshot")
            .expect("exists");

        let sentinel = project.path().join("sentinel.txt");
        fs::write(&sentinel, "keep me\n").expect("write sentinel");
        fs::remove_file(&path).expect("remove victim");
        std::os::unix::fs::symlink("sentinel.txt", &path).expect("symlink");
        restore_file(project.path(), &engine, "victim", &snap).expect("restore");

        let meta = fs::symlink_metadata(&path).expect("meta");
        assert!(meta.is_file());
        assert_eq!(fs::read_to_string(&path).expect("read"), "original\n");
        assert_eq!(
            fs::read_to_string(&sentinel).expect("read sentinel"),
            "keep me\n"
        );
    }

    #[test]
    fn legacy_snapshot_without_mode_restores_content() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("note.txt");
        fs::write(&path, "old\n").expect("write");
        let mut snap = engine
            .create_snapshot("note.txt", EventType::Create)
            .expect("snapshot")
            .expect("exists");
        snap.file_mode = None;

        fs::remove_file(&path).expect("remove");
        restore_file(project.path(), &engine, "note.txt", &snap).expect("restore");
        assert_eq!(fs::read_to_string(&path).expect("read"), "old\n");
    }

    #[test]
    fn directory_at_target_returns_error() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("thing");
        fs::write(&path, "file\n").expect("write");
        let snap = engine
            .create_snapshot("thing", EventType::Create)
            .expect("snapshot")
            .expect("exists");
        fs::remove_file(&path).expect("remove");
        fs::create_dir(&path).expect("mkdir");

        let err = restore_file(project.path(), &engine, "thing", &snap);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("directory"));
    }

    #[test]
    fn safety_snapshot_captures_broken_symlink() {
        let (project, _storage, engine) = setup();
        let path = project.path().join("link.md");
        fs::write(&path, "file\n").expect("write");
        engine
            .create_snapshot("link.md", EventType::Create)
            .expect("snapshot");

        fs::remove_file(&path).expect("remove");
        std::os::unix::fs::symlink("missing.md", &path).expect("broken link");
        create_safety_snapshot(project.path(), &engine).expect("safety snapshot");

        let latest = engine
            .get_file_history("link.md")
            .expect("history")
            .into_iter()
            .next()
            .expect("snapshot");
        assert_eq!(latest.file_kind, FileKind::Symlink);
    }
}
