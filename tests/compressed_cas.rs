//! BS-06 integration tests for compressed CAS layout, mixed legacy reads,
//! store size reporting, and CLI status/log/config behavior.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use unfudged::engine::cas;
use unfudged::engine::Engine;
use unfudged::types::EventType;

mod common;
use common::{isolated_cmd, resolve_storage_dir_isolated, IsolatedDaemonGuard};

fn layout_paths(store: &std::path::Path, hash: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let prefix = &hash[..2];
    let suffix = &hash[2..];
    (
        store.join(prefix).join(suffix),
        store.join("zst").join(prefix).join(suffix),
    )
}

#[test]
fn compressed_snapshot_preserves_original_metadata_and_shrinks_store_size() {
    let project = TempDir::new().expect("project");
    let storage = TempDir::new().expect("storage");
    let engine = Engine::init(project.path(), storage.path()).expect("init engine");
    let content = b"UNFUDGED compressed baseline fixture line\n".repeat(1000);
    let expected_lines = content.iter().filter(|&&byte| byte == b'\n').count() as u64;
    let expected_hash = cas::hash_content(&content);
    fs::write(project.path().join("notes.txt"), &content).expect("write source");

    let snapshot = engine
        .create_snapshot("notes.txt", EventType::Create)
        .expect("snapshot")
        .expect("snapshot exists");

    assert_eq!(snapshot.size_bytes, content.len() as u64);
    assert_eq!(snapshot.line_count, expected_lines);
    assert_eq!(snapshot.content_hash, expected_hash);
    assert_eq!(
        engine.load_content(&expected_hash).expect("load content"),
        content
    );

    let objects = storage.path().join("objects");
    let (legacy, compressed) = layout_paths(&objects, &expected_hash.0);
    assert!(compressed.is_file(), "new object must use zst layout");
    assert!(
        !legacy.exists(),
        "new writes must not create the legacy raw path"
    );
    let envelope_size = fs::metadata(&compressed).expect("metadata").len();
    assert!(envelope_size < content.len() as u64);
    assert_eq!(
        engine.get_store_size().expect("store size"),
        envelope_size,
        "get_store_size must include compressed objects"
    );

    // Identical content in another file is stored once.
    fs::write(project.path().join("copy.txt"), &content).expect("write duplicate");
    let duplicate = engine
        .create_snapshot("copy.txt", EventType::Create)
        .expect("snapshot duplicate")
        .expect("duplicate snapshot exists");
    assert_eq!(duplicate.content_hash, expected_hash);
    assert_eq!(
        cas::list_all_objects(&objects).expect("list objects"),
        vec![expected_hash.0.clone()]
    );
    assert_eq!(engine.get_store_size().expect("store size"), envelope_size);
}

#[test]
fn engine_reads_mixed_legacy_and_compressed_objects() {
    let project = TempDir::new().expect("project");
    let storage = TempDir::new().expect("storage");
    let engine = Engine::init(project.path(), storage.path()).expect("init engine");
    let objects = storage.path().join("objects");

    let legacy_content = b"legacy raw fixture content\n".repeat(20);
    let legacy_hash = cas::hash_content(&legacy_content);
    let (legacy_path, _) = layout_paths(&objects, &legacy_hash.0);
    fs::create_dir_all(legacy_path.parent().expect("legacy parent")).expect("mkdir legacy");
    fs::write(&legacy_path, &legacy_content).expect("write legacy object");
    fs::write(project.path().join("legacy.txt"), &legacy_content).expect("write legacy file");
    let legacy_snapshot = engine
        .create_snapshot("legacy.txt", EventType::Create)
        .expect("legacy snapshot")
        .expect("legacy snapshot exists");
    assert_eq!(legacy_snapshot.content_hash, legacy_hash);
    assert_eq!(
        engine.load_content(&legacy_hash).expect("load legacy"),
        legacy_content
    );
    let (_, legacy_compressed) = layout_paths(&objects, &legacy_hash.0);
    assert!(
        !legacy_compressed.exists(),
        "existing legacy object must not be duplicated into zst"
    );

    let new_content = b"new compressed content\n".repeat(20);
    let new_hash = cas::hash_content(&new_content);
    fs::write(project.path().join("new.txt"), &new_content).expect("write new file");
    let new_snapshot = engine
        .create_snapshot("new.txt", EventType::Create)
        .expect("new snapshot")
        .expect("new snapshot exists");
    assert_eq!(new_snapshot.content_hash, new_hash);
    assert_eq!(
        engine.load_content(&new_hash).expect("load compressed"),
        new_content
    );
    let (new_legacy, new_compressed) = layout_paths(&objects, &new_hash.0);
    assert!(new_compressed.is_file());
    assert!(!new_legacy.exists());

    let mut expected = vec![legacy_hash.0.clone(), new_hash.0.clone()];
    expected.sort();
    assert_eq!(cas::list_all_objects(&objects).expect("list"), expected);
}

#[test]
fn migrate_copy_includes_both_object_layouts() {
    let src = TempDir::new().expect("src");
    let dst = TempDir::new().expect("dst");
    let legacy = src.path().join("objects/ab/legacyobj");
    let compressed = src.path().join("objects/zst/cd/compressedobj");
    fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("mkdir legacy");
    fs::create_dir_all(compressed.parent().expect("compressed parent")).expect("mkdir zst");
    fs::write(&legacy, b"raw bytes").expect("write legacy");
    fs::write(&compressed, b"UNFOBJ01-envelope").expect("write compressed");

    unfudged::cli::migrate::copy_dir_recursive(
        src.path(),
        dst.path(),
        &["daemon.pid", "sentinel.pid", "stopped"],
        &["sqlite3-wal", "sqlite3-shm"],
    )
    .expect("copy should succeed");

    assert_eq!(
        fs::read(dst.path().join("objects/ab/legacyobj")).expect("read legacy copy"),
        b"raw bytes"
    );
    assert_eq!(
        fs::read(dst.path().join("objects/zst/cd/compressedobj")).expect("read compressed copy"),
        b"UNFOBJ01-envelope"
    );
}

#[test]
fn config_disk_usage_includes_objects_zst_subtree() {
    let unf_home = TempDir::new().expect("UNF_HOME");
    let compressed_dir = unf_home.path().join("data/project/objects/zst/ab");
    fs::create_dir_all(&compressed_dir).expect("create zst dir");
    let object = compressed_dir.join("cdef");
    fs::write(&object, vec![b'z'; 123]).expect("write compressed object");

    let output = isolated_cmd(unf_home.path())
        .arg("config")
        .arg("--json")
        .output()
        .expect("run config");
    assert!(
        output.status.success(),
        "config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("config --json must be JSON");
    assert_eq!(
        json["disk_usage_bytes"].as_u64(),
        Some(123),
        "config disk usage must include objects/zst: {json}"
    );
}

fn status_json(unf_home: &std::path::Path, project: &std::path::Path) -> serde_json::Value {
    let output = isolated_cmd(unf_home)
        .current_dir(project)
        .arg("status")
        .arg("--json")
        .output()
        .expect("run status");
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("status --json must be JSON")
}

fn wait_for_first_snapshot(
    unf_home: &std::path::Path,
    project: &std::path::Path,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let json = status_json(unf_home, project);
        if json["snapshots"].as_u64().unwrap_or(0) >= 1 {
            return json;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for snapshot; last status: {json}");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn cli_status_log_and_config_use_compressed_store_with_original_metadata() {
    let project = TempDir::new().expect("project");
    let unf_home = TempDir::new().expect("UNF_HOME");
    let guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(300));

    let content = b"UNFUDGED CLI compressed store fixture line\n".repeat(2500);
    fs::write(project.path().join("compressible.txt"), &content).expect("write fixture");
    let expected_hash = cas::hash_content(&content);

    let status = wait_for_first_snapshot(unf_home.path(), project.path());
    let store_bytes = status["store_bytes"]
        .as_u64()
        .expect("status store_bytes numeric");
    assert!(store_bytes > 0);
    assert!(
        store_bytes < content.len() as u64,
        "compressed store bytes {store_bytes} should be smaller than raw {}",
        content.len()
    );

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), project.path());
    let objects = storage_dir.join("objects");
    let (legacy, compressed) = layout_paths(&objects, &expected_hash.0);
    assert!(compressed.is_file(), "fixture should be stored under zst");
    assert!(!legacy.exists(), "new CLI write must not create raw path");
    assert_eq!(
        store_bytes,
        unfudged::engine::facts::dir_size(&objects).expect("dir size"),
        "status store_bytes must match recursive objects size"
    );

    let log_output = isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("--json")
        .arg("log")
        .output()
        .expect("run log");
    assert!(
        log_output.status.success(),
        "log failed: {}",
        String::from_utf8_lossy(&log_output.stderr)
    );
    let log_json: serde_json::Value =
        serde_json::from_slice(&log_output.stdout).expect("log --json must be JSON");
    let entry = log_json["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .find(|entry| entry["file"] == "compressible.txt")
        .unwrap_or_else(|| panic!("no log entry for fixture: {log_json}"));
    assert_eq!(
        entry["bytes"].as_u64(),
        Some(content.len() as u64),
        "log bytes must remain original uncompressed size"
    );
    assert_eq!(
        entry["hash"].as_str(),
        Some(expected_hash.0.as_str()),
        "log hash must remain original content hash"
    );

    let config_output = isolated_cmd(unf_home.path())
        .arg("config")
        .arg("--json")
        .output()
        .expect("run config");
    assert!(
        config_output.status.success(),
        "config failed: {}",
        String::from_utf8_lossy(&config_output.stderr)
    );
    let config_json: serde_json::Value =
        serde_json::from_slice(&config_output.stdout).expect("config --json must be JSON");
    let disk_usage = config_json["disk_usage_bytes"]
        .as_u64()
        .expect("disk_usage_bytes numeric");
    assert!(
        disk_usage >= store_bytes && disk_usage > 0,
        "config disk usage {disk_usage} must include compressed store {store_bytes}"
    );

    drop(guard);
}
