//! BS-07 integration tests: schema v5, StoreTooNew guard, legacy raw objects,
//! and CLI integrity failures for corrupted compressed objects.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use tempfile::TempDir;
use unfudged::engine::{cas, Engine};
use unfudged::types::EventType;

#[allow(dead_code)]
mod common;
use common::{isolated_cmd, resolve_storage_dir_isolated};

/// Real v4 database DDL: the last schema before the compressed-object bump.
const V4_DDL: &str = r#"
CREATE TABLE schema_version (version INTEGER NOT NULL);
INSERT INTO schema_version (version) VALUES (4);

CREATE TABLE snapshots (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    file_path     TEXT    NOT NULL,
    content_hash  TEXT    NOT NULL,
    size_bytes    INTEGER NOT NULL,
    timestamp     TEXT    NOT NULL,
    event_type    TEXT    NOT NULL,
    line_count    INTEGER NOT NULL DEFAULT 0,
    lines_added   INTEGER NOT NULL DEFAULT 0,
    lines_removed INTEGER NOT NULL DEFAULT 0,
    file_kind     TEXT    NOT NULL DEFAULT 'file',
    file_mode     INTEGER
);

CREATE INDEX idx_snapshots_file_time ON snapshots (file_path, timestamp DESC);
CREATE INDEX idx_snapshots_time ON snapshots (timestamp DESC);

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

fn setup_engine() -> (TempDir, TempDir, PathBuf, Engine) {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let storage = resolve_storage_dir_isolated(unf_home.path(), project.path());
    let engine = Engine::init(project.path(), &storage).expect("init engine");
    (project, unf_home, storage, engine)
}

fn compressed_object_path(storage: &Path, hash: &str) -> PathBuf {
    storage
        .join("objects")
        .join("zst")
        .join(&hash[..2])
        .join(&hash[2..])
}

fn schema_version(storage: &Path) -> i64 {
    let conn = Connection::open(storage.join("db.sqlite3")).expect("open db");
    conn.query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .expect("read schema version")
}

fn corrupt_compressed_object(path: &Path) {
    let mut bytes = fs::read(path).expect("read compressed object");
    assert!(!bytes.is_empty(), "object must have envelope bytes");
    bytes[0] ^= 0xff;
    fs::write(path, bytes).expect("write corrupted object");
}

#[test]
fn legacy_v4_raw_object_is_readable_after_v5_migration() {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let storage = resolve_storage_dir_isolated(unf_home.path(), project.path());
    let content = b"legacy raw fixture before schema v5\n".repeat(40);
    let hash = cas::hash_content(&content);

    let raw_path = storage
        .join("objects")
        .join(&hash.0[..2])
        .join(&hash.0[2..]);
    fs::create_dir_all(raw_path.parent().expect("raw parent")).expect("mkdir raw");
    fs::write(&raw_path, &content).expect("write raw fixture");
    fs::create_dir_all(&storage).expect("storage dir");

    {
        let conn = Connection::open(storage.join("db.sqlite3")).expect("open v4 db");
        conn.execute_batch(V4_DDL).expect("create v4 schema");
        conn.execute(
            "INSERT INTO snapshots (
                file_path, content_hash, size_bytes, timestamp, event_type,
                line_count, lines_added, lines_removed, file_kind, file_mode
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "legacy.txt",
                hash.0,
                content.len() as i64,
                "2026-01-01T00:00:00+00:00",
                "create",
                40_i64,
                40_i64,
                0_i64,
                "file",
                420_i64,
            ],
        )
        .expect("insert v4 snapshot");
    }

    let output = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .args(["cat", "legacy.txt", "--at", "2099-01-01T00:00:00Z"])
        .output()
        .expect("run unf cat");
    assert!(
        output.status.success(),
        "cat failed after v5 migration: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, content);

    assert_eq!(schema_version(&storage), 5);
    let conn = Connection::open(storage.join("db.sqlite3")).expect("open migrated db");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM snapshots", [], |row| row.get(0))
        .expect("count snapshots");
    assert_eq!(count, 1, "migration must keep the snapshot");

    assert_eq!(
        fs::read(&raw_path).expect("read raw fixture"),
        content,
        "migration must not rewrite legacy objects"
    );
    let compressed = compressed_object_path(&storage, &hash.0);
    assert!(
        !compressed.exists(),
        "migration must not create a compressed copy"
    );
}

fn write_future_v6_store(project: &Path, unf_home: &Path) -> PathBuf {
    let storage = resolve_storage_dir_isolated(unf_home, project);
    {
        let engine = Engine::init(project, &storage).expect("init engine");
        fs::write(project.join("tracked.txt"), b"future store fixture\n").expect("write file");
        engine
            .create_snapshot("tracked.txt", EventType::Create)
            .expect("snapshot")
            .expect("snapshot exists");
    }
    let conn = Connection::open(storage.join("db.sqlite3")).expect("open db");
    conn.execute("UPDATE schema_version SET version = 6", [])
        .expect("mark store as v6");
    storage
}

#[test]
fn engine_rejects_future_store_with_store_too_new() {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let storage = write_future_v6_store(project.path(), unf_home.path());

    for result in [
        Engine::open(project.path(), &storage),
        Engine::init(project.path(), &storage),
    ] {
        match result {
            Err(unfudged::error::UnfError::StoreTooNew {
                store_version,
                binary_version,
            }) => {
                assert_eq!(store_version, 6);
                assert_eq!(binary_version, 5);
            }
            Err(other) => panic!("expected StoreTooNew, got {other:?}"),
            Ok(_) => panic!("future store must not open"),
        }
    }
    assert_eq!(
        schema_version(&storage),
        6,
        "future store must never be downgraded"
    );
}

#[test]
fn cli_commands_fail_clearly_on_future_store() {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let storage = write_future_v6_store(project.path(), unf_home.path());

    let log = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("log")
        .output()
        .expect("run log");
    assert!(!log.status.success(), "log must fail on a future store");
    let stderr = String::from_utf8_lossy(&log.stderr);
    assert!(stderr.contains("Store schema v6"), "{stderr}");
    assert!(stderr.contains("v5"), "{stderr}");
    assert!(stderr.contains("brew upgrade unf"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");

    let cat = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .args(["cat", "tracked.txt", "--at", "2099-01-01T00:00:00Z"])
        .output()
        .expect("run cat");
    assert!(!cat.status.success(), "cat must fail on a future store");
    assert!(
        String::from_utf8_lossy(&cat.stderr).contains("brew upgrade unf"),
        "cat error must tell the user to upgrade"
    );
    assert_eq!(schema_version(&storage), 6);
}

#[test]
fn status_on_future_store_reads_facts_without_downgrade_or_panic() {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let storage = write_future_v6_store(project.path(), unf_home.path());
    let canonical = project.path().canonicalize().expect("canonical");
    let registry = serde_json::json!({
        "projects": [{
            "path": canonical.to_string_lossy(),
            "registered": "2026-01-01T00:00:00Z",
            "force_watch_gitignore": false,
            "unignored_dirs": [],
        }]
    });
    fs::write(
        unf_home.path().join("projects.json"),
        serde_json::to_string(&registry).expect("serialize registry"),
    )
    .expect("write registry");

    // Previously watched (no live daemon): status reads facts read-only.
    let inactive = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("status")
        .output()
        .expect("run status inactive");
    assert!(inactive.status.success(), "inactive status should succeed");
    let stderr = String::from_utf8_lossy(&inactive.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(
        schema_version(&storage),
        6,
        "read-only status facts must not downgrade the store"
    );

    // Active mode opens the engine and must fail with StoreTooNew.
    fs::write(
        unf_home.path().join("daemon.pid"),
        std::process::id().to_string(),
    )
    .expect("write pid");
    let active = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("status")
        .output()
        .expect("run status active");
    assert!(
        !active.status.success(),
        "active status must fail on a future store"
    );
    let active_stderr = String::from_utf8_lossy(&active.stderr);
    assert!(active_stderr.contains("Store schema v6"), "{active_stderr}");
    assert!(
        active_stderr.contains("brew upgrade unf"),
        "{active_stderr}"
    );
    assert!(!active_stderr.contains("panicked"), "{active_stderr}");
    assert_eq!(schema_version(&storage), 6);
}

#[test]
fn cli_cat_diff_and_restore_fail_safely_on_corrupt_compressed_object() {
    let (project, unf_home, storage, engine) = setup_engine();
    let file = project.path().join("note.txt");
    let old_content = b"old compressed content\n".repeat(20);
    let new_content = b"current content that must survive\n".repeat(5);

    fs::write(&file, &old_content).expect("write old");
    let old_snapshot = engine
        .create_snapshot("note.txt", EventType::Create)
        .expect("snapshot old")
        .expect("old snapshot exists");
    thread::sleep(Duration::from_millis(20));
    let target_time = chrono::Utc::now().to_rfc3339();
    thread::sleep(Duration::from_millis(20));
    fs::write(&file, &new_content).expect("write new");
    let new_snapshot = engine
        .create_snapshot("note.txt", EventType::Modify)
        .expect("snapshot new")
        .expect("new snapshot exists");
    drop(engine);

    let object_path = compressed_object_path(&storage, &old_snapshot.content_hash.0);
    assert!(object_path.is_file(), "old object must be compressed");
    corrupt_compressed_object(&object_path);

    let cat = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .args(["cat", "note.txt", "--at", &target_time])
        .output()
        .expect("run cat");
    assert!(!cat.status.success(), "cat must fail on corruption");
    assert!(
        String::from_utf8_lossy(&cat.stderr).contains("Object integrity failure"),
        "cat error: {}",
        String::from_utf8_lossy(&cat.stderr)
    );
    assert!(cat.stdout.is_empty(), "cat must not emit corrupt bytes");

    let diff = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .args(["diff", "--snapshot", &new_snapshot.id.0.to_string()])
        .output()
        .expect("run diff");
    assert!(!diff.status.success(), "diff must fail on corruption");
    let diff_stderr = String::from_utf8_lossy(&diff.stderr);
    assert!(
        diff_stderr.contains("Object integrity failure"),
        "{diff_stderr}"
    );
    assert!(diff.stdout.is_empty(), "diff must not emit garbage");

    let restore = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .args(["restore", "--at", &target_time, "--yes"])
        .output()
        .expect("run restore");
    assert!(!restore.status.success(), "restore must fail on corruption");
    let restore_stderr = String::from_utf8_lossy(&restore.stderr);
    assert!(
        restore_stderr.contains("Object integrity failure"),
        "{restore_stderr}"
    );
    assert_eq!(
        fs::read(&file).expect("read current file"),
        new_content,
        "failed restore must leave the target file untouched"
    );
    assert_eq!(schema_version(&storage), 5);
}
