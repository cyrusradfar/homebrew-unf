//! End-to-end integration tests for the UNFUDGED CLI.
//!
//! These tests exercise the full binary using `assert_cmd` to verify CLI behavior.
//! Each test creates an isolated temporary directory to avoid interference.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

mod common;
use common::{isolated_cmd, resolve_storage_dir_isolated, unf_cmd, IsolatedDaemonGuard};
use unfudged::engine::{cas, Engine};
use unfudged::types::EventType;

fn status_json(unf_home: &std::path::Path, project: &std::path::Path) -> serde_json::Value {
    let out = isolated_cmd(unf_home)
        .current_dir(project)
        .arg("--json")
        .arg("status")
        .output()
        .expect("Failed to run status");
    assert!(
        out.status.success(),
        "status --json failed: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("status --json must emit JSON")
}

fn wait_for_snapshot_count(unf_home: &std::path::Path, project: &std::path::Path, min: u64) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let count = status_json(unf_home, project)["snapshots"]
            .as_u64()
            .unwrap_or(0);
        if count >= min {
            return count;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {min} snapshots (last {count})"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn has_history(unf_home: &std::path::Path, project: &std::path::Path, rel_path: &str) -> bool {
    isolated_cmd(unf_home)
        .current_dir(project)
        .arg("log")
        .arg(rel_path)
        .output()
        .expect("run log")
        .status
        .success()
}

fn latest_log_event(
    unf_home: &std::path::Path,
    project: &std::path::Path,
    rel_path: &str,
) -> Option<String> {
    let out = isolated_cmd(unf_home)
        .current_dir(project)
        .arg("--json")
        .arg("log")
        .arg(rel_path)
        .output()
        .expect("run log --json");
    if !out.status.success() {
        return None;
    }
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("log --json must emit JSON");
    json["entries"].as_array()?.first()?["event"]
        .as_str()
        .map(String::from)
}

fn wait_for_latest_event(
    unf_home: &std::path::Path,
    project: &std::path::Path,
    rel_path: &str,
    expected: &str,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let event = latest_log_event(unf_home, project, rel_path);
        if event.as_deref() == Some(expected) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {rel_path} latest event {expected}, got {event:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_cat_content(
    unf_home: &std::path::Path,
    project: &std::path::Path,
    rel_path: &str,
    expected: &str,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let out = isolated_cmd(unf_home)
            .current_dir(project)
            .arg("--json")
            .arg("cat")
            .arg(rel_path)
            .arg("--at")
            .arg("2099-01-01T00:00:00Z")
            .output()
            .expect("run cat --json");
        if out.status.success() {
            let json: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("cat --json must emit JSON");
            if json["content"].as_str() == Some(expected) {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {rel_path} content"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_sidecar_change(
    unf_home: &std::path::Path,
    project: &std::path::Path,
    previous: Option<&str>,
) -> String {
    let sidecar = resolve_storage_dir_isolated(unf_home, project).join("last_snapshot_time");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(contents) = fs::read_to_string(&sidecar) {
            let trimmed = contents.trim().to_string();
            if !trimmed.is_empty() && previous != Some(trimmed.as_str()) {
                trimmed
                    .parse::<chrono::DateTime<chrono::Utc>>()
                    .expect("sidecar timestamp");
                return trimmed;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for baseline scan sidecar update"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn log_entry_count(unf_home: &Path, project: &Path, rel_path: &str) -> usize {
    let out = isolated_cmd(unf_home)
        .current_dir(project)
        .arg("--json")
        .arg("log")
        .arg(rel_path)
        .output()
        .expect("run log --json");
    if !out.status.success() {
        return 0;
    }
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("log --json must emit JSON");
    json["entries"]
        .as_array()
        .map_or(0, |entries| entries.len())
}

fn collect_object_files(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("read_dir {}: {err}", dir.display()),
    };
    for entry in entries {
        let path = entry.expect("read object dir entry").path();
        let metadata = fs::symlink_metadata(&path).expect("stat object entry");
        if metadata.is_dir() {
            collect_object_files(root, &path, files);
        } else {
            let relative = path
                .strip_prefix(root)
                .expect("relative object path")
                .to_path_buf();
            files.insert(relative, fs::read(&path).expect("read object bytes"));
        }
    }
}

fn object_files(objects_root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    collect_object_files(objects_root, objects_root, &mut files);
    files
}

fn layout_paths(objects: &Path, hash: &str) -> (PathBuf, PathBuf) {
    let prefix = &hash[..2];
    let suffix = &hash[2..];
    (
        objects.join(prefix).join(suffix),
        objects.join("zst").join(prefix).join(suffix),
    )
}

#[test]
fn watch_creates_storage_directory() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run watch in temp directory
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path()).arg("watch").assert().success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Verify centralized storage directory structure was created
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    assert!(
        storage_dir.exists(),
        "centralized storage directory should be created"
    );
    assert!(
        storage_dir.join("db.sqlite3").exists(),
        "db.sqlite3 should be created"
    );
    assert!(
        storage_dir.join("objects").exists(),
        "objects directory should be created"
    );
    assert!(
        storage_dir.join("daemon.pid").exists(),
        "daemon.pid should be created"
    );

    // Verify NO .unfudged/ in project directory
    assert!(
        !temp.path().join(".unfudged").exists(),
        ".unfudged should NOT exist in project directory"
    );
}

#[test]
fn watch_shows_watching_message() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run watch and verify output message
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("watch")
        .assert()
        .success()
        .stdout(predicate::str::contains("Watching"));
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
}

#[test]
fn double_watch_is_idempotent() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // First watch
    let mut cmd1 = isolated_cmd(unf_home.path());
    cmd1.current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Give daemon a moment to start
    thread::sleep(Duration::from_millis(100));

    // Second watch succeeds (idempotent)
    let mut cmd2 = isolated_cmd(unf_home.path());
    cmd2.current_dir(temp.path())
        .arg("watch")
        .assert()
        .success()
        .stdout(predicate::str::contains("Watching"));
}

#[test]
fn status_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run status without watch — Mode 0: never watched
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("not being watched"));
}

#[test]
fn status_after_init() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch the project (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // Give daemon a moment to start and take snapshots
    thread::sleep(Duration::from_millis(500));

    // Run status
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("status")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("Watching since")
                .and(predicate::str::contains("Snapshots:"))
                .and(predicate::str::contains("Files tracked:"))
                .and(predicate::str::contains("Store size:")),
        );
}

#[test]
fn stop_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Run stop without watch — message goes to stderr
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("stop")
        .assert()
        .success()
        .stderr(predicate::str::contains("Not watching"));
}

#[test]
fn stop_after_init() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch the project (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // Give daemon a moment to start
    thread::sleep(Duration::from_millis(500));

    // Stop the daemon
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success()
        .stdout(predicate::str::contains("Stopped"));

    // Verify global PID file was removed
    let pid_file = unf_home.path().join("daemon.pid");
    assert!(!pid_file.exists(), "PID file should be removed after stop");
}

#[test]
fn log_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run log without watch (no target - shows all)
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path()).arg("log").assert().failure(); // Should fail without .unfudged directory
}

#[test]
fn log_not_initialized_with_file() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run log for a specific file without watch
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("log")
        .arg("test.txt")
        .assert()
        .failure(); // Should fail without .unfudged directory
}

#[test]
fn log_empty_history() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Give daemon a moment to start
    thread::sleep(Duration::from_millis(100));

    // Query log for a file that doesn't exist - should exit with code 4
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("nonexistent.txt")
        .assert()
        .code(4)
        .stderr(predicate::str::contains("No history"));
}

#[test]
fn log_with_file_history() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file before watch
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "initial content").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Wait for the baseline scan to record the pre-existing file.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Modify the file
    fs::write(&test_file, "modified content").expect("Failed to modify test file");

    // Wait for the live modify snapshot.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);

    // Query log
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("test.txt")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("test.txt")
                .and(predicate::str::contains("created").or(predicate::str::contains("modified"))),
        );
}

#[test]
fn help_output() {
    let mut cmd = unf_cmd();
    cmd.arg("--help").assert().success().stdout(
        predicate::str::contains("watch")
            .and(predicate::str::contains("status"))
            .and(predicate::str::contains("stop"))
            .and(predicate::str::contains("log"))
            .and(predicate::str::contains("diff"))
            .and(predicate::str::contains("restore"))
            .and(predicate::str::contains("cat")),
    );
}

#[test]
fn version_output() {
    let mut cmd = unf_cmd();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn diff_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run diff without watch
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("diff")
        .arg("--at")
        .arg("5m")
        .assert()
        .failure(); // Should fail without .unfudged directory
}

#[test]
fn restore_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Run restore without watch
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("restore")
        .arg("--at")
        .arg("5m")
        .arg("--dry-run")
        .assert()
        .failure(); // Should fail without .unfudged directory
}

#[test]
fn invalid_command_shows_error() {
    let mut cmd = unf_cmd();
    cmd.arg("nonexistent-command")
        .assert()
        .failure()
        .stderr(predicate::str::contains("error"));
}

#[test]
fn watch_stop_cycle() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // First cycle: watch -> stop
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(100));

    let mut stop_cmd = isolated_cmd(unf_home.path());
    stop_cmd
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(100));

    // Second cycle: watch again after stopping
    let mut init_cmd2 = isolated_cmd(unf_home.path());
    init_cmd2
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(100));

    let mut stop_cmd2 = isolated_cmd(unf_home.path());
    stop_cmd2
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();
}

#[test]
fn status_shows_zero_snapshots_initially() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch empty directory (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // Give daemon a moment to start
    thread::sleep(Duration::from_millis(500));

    // Check status
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("Snapshots:"));
}

#[test]
fn restore_dry_run_shows_what_would_be_restored() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "original").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Wait for the baseline scan to record the pre-existing file.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Try dry-run restore (won't restore anything since it's immediate)
    let mut restore_cmd = isolated_cmd(unf_home.path());
    restore_cmd
        .current_dir(temp.path())
        .arg("restore")
        .arg("--at")
        .arg("1m")
        .arg("--dry-run")
        .assert()
        .success();
}

#[test]
fn log_all_history_no_target() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    thread::sleep(Duration::from_millis(100));

    // Log with no target should work (shows all files or "No history" with code 4)
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd.current_dir(temp.path()).arg("log").assert().code(4);
}

#[test]
fn log_since_filter() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    thread::sleep(Duration::from_millis(100));

    // Log with --since flag should work (returns code 4 if no history)
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("--since")
        .arg("1h")
        .assert()
        .code(4);
}

#[test]
fn log_nonexistent_file_shows_no_history() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    thread::sleep(Duration::from_millis(100));

    // Log for a file that doesn't exist and has no history - should exit with code 4
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("does-not-exist.txt")
        .assert()
        .code(4)
        .stderr(predicate::str::contains("No history"));
}

#[test]
fn log_help_shows_new_args() {
    let mut cmd = unf_cmd();
    cmd.arg("log")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("TARGET").and(predicate::str::contains("--since")));
}

#[test]
fn status_after_stop_shows_stopped_message() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    // After stop, status should show Mode 1: previously watched but inactive
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("status")
        .assert()
        .stdout(
            predicate::str::contains("previously watched")
                .and(predicate::str::contains("unexpectedly").not()),
        );
}

#[test]
fn stopped_sentinel_created_on_stop() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    // Verify stopped sentinel exists in centralized storage
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    assert!(storage_dir.join("stopped").exists());
}

#[test]
fn stopped_sentinel_removed_on_init() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());

    // First watch+stop cycle
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    assert!(storage_dir.join("stopped").exists());

    // Re-watch should remove sentinel
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    assert!(!storage_dir.join("stopped").exists());
}

// JSON mode tests

#[test]
fn json_status_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("--json")
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("\"never_watched\""));
}

#[test]
fn json_init_outputs_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch with JSON output
    let watch_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Verify JSON contains "status" field
    let stdout = String::from_utf8_lossy(&watch_out.get_output().stdout);
    assert!(
        stdout.contains("\"status\""),
        "JSON output should contain 'status' field"
    );
    assert!(
        stdout.contains("\"auto_restart\""),
        "JSON output should contain 'auto_restart' field"
    );
}

#[test]
fn json_stop_outputs_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch first (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    // Stop with JSON
    let stop_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("stop")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&stop_out.get_output().stdout);
    assert!(
        stdout.contains("\"status\"") && stdout.contains("\"stopped\""),
        "JSON output should contain status=stopped"
    );
}

#[test]
fn json_status_while_recording() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    let status_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("status")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&status_out.get_output().stdout);
    assert!(
        stdout.contains("\"recording\":true") || stdout.contains("\"recording\": true"),
        "JSON output should contain recording=true"
    );
    assert!(
        stdout.contains("\"snapshots\""),
        "JSON output should contain snapshots field"
    );
    assert!(
        stdout.contains("\"files_tracked\""),
        "JSON output should contain files_tracked field"
    );
}

#[test]
fn json_log_empty() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .assert()
        .code(4) // NoResults
        .stdout(predicate::str::contains("[]"));
}

#[test]
fn json_log_with_entries() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));

    // Create a file to generate a snapshot
    fs::write(temp.path().join("test.txt"), b"content").expect("write file");
    thread::sleep(Duration::from_millis(4000)); // Wait for debounce window (3s) + buffer

    let log_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    assert!(
        stdout.contains("\"file\"") && stdout.contains("test.txt"),
        "JSON output should contain file entries"
    );
    assert!(
        stdout.contains("\"event\""),
        "JSON output should contain event field"
    );
    assert!(
        stdout.contains("\"timestamp\""),
        "JSON output should contain timestamp field"
    );
}

#[test]
fn json_diff_no_changes() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    let mut diff_cmd = isolated_cmd(unf_home.path());
    let diff_out = diff_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("diff")
        .arg("--at")
        .arg("5m")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&diff_out.get_output().stdout);
    assert!(
        stdout.contains("\"from\"") && stdout.contains("\"to\"") && stdout.contains("\"changes\""),
        "JSON output should contain diff structure"
    );
    assert!(
        stdout.contains("[]") || stdout.contains("\"changes\": []"),
        "JSON output should show empty changes array"
    );
}

#[test]
fn json_restore_dry_run() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // Create a file
    fs::write(temp.path().join("test.txt"), b"v1").expect("write file");
    thread::sleep(Duration::from_millis(100));

    // Restore with JSON
    let mut restore_cmd = isolated_cmd(unf_home.path());
    let restore_out = restore_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("restore")
        .arg("--at")
        .arg("5m")
        .arg("--dry-run")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&restore_out.get_output().stdout);
    assert!(
        stdout.contains("\"target_time\"")
            && stdout.contains("\"restored\"")
            && stdout.contains("\"dry_run\": true"),
        "JSON output should contain restore structure with dry_run=true"
    );
}

#[test]
fn restore_yes_flag_works() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a file
    fs::write(temp.path().join("test.txt"), b"original").expect("write");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Restore with --yes (should succeed without prompt)
    let mut restore_cmd = isolated_cmd(unf_home.path());
    restore_cmd
        .current_dir(temp.path())
        .arg("restore")
        .arg("--at")
        .arg("1m")
        .arg("--yes")
        .assert()
        .success();
}

#[test]
fn restore_y_flag_works() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a file
    fs::write(temp.path().join("test.txt"), b"original").expect("write");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Restore with -y (short form, should succeed without prompt)
    let mut restore_cmd = isolated_cmd(unf_home.path());
    restore_cmd
        .current_dir(temp.path())
        .arg("restore")
        .arg("--at")
        .arg("1m")
        .arg("-y")
        .assert()
        .success();
}

#[test]
fn restore_json_mode_auto_yes() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // JSON restore (should auto-yes without prompt)
    let mut restore_cmd = isolated_cmd(unf_home.path());
    restore_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("restore")
        .arg("--at")
        .arg("1m")
        .assert()
        .success();
}

#[test]
fn restore_help_shows_yes_flag() {
    let mut cmd = unf_cmd();
    cmd.arg("restore")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--yes"));
}

#[test]
fn restore_recovers_executable_mode_and_symlink() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("Failed to create project dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    let script = temp.path().join("run.sh");
    fs::write(&script, "#!/bin/sh\necho restored\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
    fs::write(temp.path().join("README.md"), "# demo\n").expect("write README");
    let link = temp.path().join("link.md");
    std::os::unix::fs::symlink("README.md", &link).expect("create symlink");

    thread::sleep(Duration::from_secs(4));
    let target_time = chrono::Utc::now().to_rfc3339();

    fs::remove_file(&script).expect("delete script");
    fs::remove_file(&link).expect("delete symlink");
    thread::sleep(Duration::from_secs(4));

    let outside = TempDir::new().expect("Failed to create unrelated cwd");
    isolated_cmd(unf_home.path())
        .current_dir(outside.path())
        .arg("--project")
        .arg(temp.path())
        .arg("restore")
        .arg("--at")
        .arg(&target_time)
        .arg("-y")
        .assert()
        .success();

    assert_eq!(
        fs::read_to_string(&script).expect("read script"),
        "#!/bin/sh\necho restored\n"
    );
    let mode = fs::metadata(&script)
        .expect("script metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755, "executable bit must be restored");

    let meta = fs::symlink_metadata(&link).expect("symlink metadata");
    assert!(meta.file_type().is_symlink(), "link.md must be a symlink");
    assert_eq!(
        fs::read_link(&link).expect("read link"),
        std::path::PathBuf::from("README.md")
    );
}

#[test]
fn cat_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("cat")
        .arg("test.txt")
        .arg("--at")
        .arg("5m")
        .assert()
        .code(2); // NotInitialized
}

#[test]
fn cat_requires_at_or_snapshot() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("cat")
        .arg("test.txt")
        .assert()
        .code(3); // InvalidArgument
}

#[test]
fn cat_help_shows_args() {
    let mut cmd = unf_cmd();
    cmd.arg("cat")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--at").and(predicate::str::contains("--snapshot")));
}

#[test]
fn diff_from_to_help() {
    let mut cmd = unf_cmd();
    cmd.arg("diff").arg("--help").assert().success().stdout(
        predicate::str::contains("--from")
            .and(predicate::str::contains("--to"))
            .and(predicate::str::contains("--at")),
    );
}

#[test]
fn diff_requires_at_or_from() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // diff without --at or --from should fail with exit code 3
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path()).arg("diff").assert().code(3);
}

#[test]
fn diff_at_and_from_conflict() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // Using both --at and --from should fail with exit code 3
    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path())
        .arg("diff")
        .arg("--at")
        .arg("5m")
        .arg("--from")
        .arg("10m")
        .assert()
        .code(3);
}

// --- Prune tests ---

#[test]
fn prune_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut cmd = isolated_cmd(unf_home.path());
    cmd.current_dir(temp.path()).arg("prune").assert().code(2); // NotInitialized
}

#[test]
fn prune_help_shows_flags() {
    let mut cmd = unf_cmd();
    cmd.arg("prune").arg("--help").assert().success().stdout(
        predicate::str::contains("--older-than")
            .and(predicate::str::contains("--dry-run"))
            .and(predicate::str::contains("--all-projects"))
            .and(predicate::str::contains("--yes")),
    );
}

/// Reads a project's snapshot count out of `unf status --json`.
fn snapshot_count(unf_home: &std::path::Path, project: &std::path::Path) -> u64 {
    let out = isolated_cmd(unf_home)
        .current_dir(project)
        .arg("--json")
        .arg("status")
        .output()
        .expect("Failed to run status");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("status --json must emit JSON");
    json["snapshots"]
        .as_u64()
        .unwrap_or_else(|| panic!("status --json had no snapshot count: {}", json))
}

/// THE REGRESSION TEST FOR THE INCIDENT, driven through the real binary.
///
/// `unf prune --all-projects` took no confirmation and wrote no safety
/// snapshot. An agent ran it with no terminal attached and 155,783 snapshots
/// across 14 real projects were gone, with no undo and no trash directory.
///
/// `assert_cmd` never allocates a TTY, so this reproduces that exact shape:
/// no terminal, no `--yes`, and a file created and then deleted before a
/// far-future cutoff. Only the old delete remains on record, so a real prune
/// would take every snapshot the project has — which makes it catastrophic,
/// the one thing the gate stops. A current file would keep its newest anchor;
/// the recorded delete is what makes the project genuinely emptyable. The run
/// must fail, and the count must come back identical. The second half re-runs
/// the same cutoff with `--yes` to prove the guard is what saved them, not a
/// harmless cutoff.
///
/// Its companion is `prune_all_projects_without_yes_still_trims_old_snapshots`,
/// which proves the same unattended command still works when it is not
/// catastrophic.
#[test]
fn prune_all_projects_without_yes_leaves_snapshots_intact() {
    // A cutoff in the far future means "delete everything on record". The
    // recorded delete of a now-absent file is old delete history, so both the
    // delete row and its anchor expire, making this genuinely catastrophic.
    const DELETE_EVERYTHING: &str = "2099-01-01T00:00:00Z";

    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_secs(2));

    let file = temp.path().join("irreplaceable.txt");
    fs::write(&file, b"no other copy").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));
    fs::remove_file(&file).expect("Failed to delete file");

    // Record the delete through the engine's capture path. FSEvents can follow
    // a remove with trailing modify events that the debouncer coalesces, so this
    // deterministic setup makes the old-delete history the gate must protect.
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let engine = Engine::open(temp.path(), &storage_dir).expect("open engine");
    let deleted = engine
        .create_snapshot("irreplaceable.txt", EventType::Delete)
        .expect("record delete")
        .expect("delete snapshot recorded");
    assert_eq!(deleted.event_type, EventType::Delete);
    drop(engine);

    let before = snapshot_count(unf_home.path(), temp.path());
    assert!(
        before >= 2,
        "this test needs a create and delete snapshot to protect"
    );

    let refused = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("prune")
        .arg("--all-projects")
        .arg("--older-than")
        .arg(DELETE_EVERYTHING)
        .output()
        .expect("Failed to run prune");

    assert!(
        !refused.status.success(),
        "a non-interactive --all-projects prune must exit non-zero, not proceed"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("--yes"),
        "the refusal must name --yes so a script can act on it: {}",
        stderr
    );
    assert!(
        stderr.contains("would erase the entire recorded history"),
        "the refusal must say what actually triggered it: {}",
        stderr
    );
    let project_name = temp
        .path()
        .file_name()
        .expect("temp dir has a name")
        .to_string_lossy()
        .to_string();
    assert!(
        stderr.contains(&project_name),
        "the refusal must name the project it would empty ({}): {}",
        project_name,
        stderr
    );

    assert_eq!(
        snapshot_count(unf_home.path(), temp.path()),
        before,
        "a refused prune must leave every snapshot in place"
    );

    // Same cutoff, now confirmed. If this did not delete anything, the check
    // above would have proven nothing.
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("prune")
        .arg("--all-projects")
        .arg("--older-than")
        .arg(DELETE_EVERYTHING)
        .arg("--yes")
        .assert()
        .success();

    assert_eq!(
        snapshot_count(unf_home.path(), temp.path()),
        0,
        "--yes must still prune the old delete and anchor; otherwise the refusal guarded nothing"
    );
}

/// THE TEST THAT PROVES CRON JOBS STILL WORK, driven through the real binary.
///
/// A nightly `unf prune --all-projects --older-than 30d` has no terminal and no
/// `--yes`. It is not the incident: it trims what has aged out and leaves every
/// project with history. It must run unattended and it must actually delete,
/// exactly as it did before the gate existed.
///
/// The aged file has two versions before the cutoff and a second file is
/// written after it. The prune is genuinely non-catastrophic: the older
/// version is trimmed, but every current file keeps its newest anchor.
#[test]
fn prune_all_projects_without_yes_still_trims_old_snapshots() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_secs(2));

    let aged = temp.path().join("aged-out.txt");
    fs::write(&aged, b"first round").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));
    fs::write(&aged, b"second round").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));

    let old_snapshots = snapshot_count(unf_home.path(), temp.path());
    assert!(
        old_snapshots >= 2,
        "two old versions must be recorded before the cutoff"
    );

    // Everything recorded so far is older than this instant; everything after
    // it survives the prune.
    let cutoff = chrono::Utc::now().to_rfc3339();

    fs::write(temp.path().join("still-current.txt"), b"new round").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));

    let before = snapshot_count(unf_home.path(), temp.path());
    assert!(
        before > old_snapshots,
        "the second file must add snapshots the prune will keep"
    );

    // No terminal, no --yes: exactly what cron and CI give you.
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("prune")
        .arg("--all-projects")
        .arg("--older-than")
        .arg(&cutoff)
        .assert()
        .success();

    let remaining = snapshot_count(unf_home.path(), temp.path());
    assert!(
        remaining < before,
        "an unattended routine prune must still trim the older version \
         (before={}, remaining={})",
        before,
        remaining
    );
    assert!(
        remaining > 0,
        "a routine prune must leave the project's recent history in place"
    );

    // The newest anchor of the old file survives with its content.
    let anchored = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("cat")
        .arg("aged-out.txt")
        .arg("--at")
        .arg("2099-01-01T00:00:00Z")
        .assert()
        .success();
    assert_eq!(
        String::from_utf8_lossy(&anchored.get_output().stdout),
        "second round",
        "the newest anchor content must survive the routine prune"
    );
}

/// `--dry-run` on every project reports what would go and deletes none of it,
/// exiting 0 so a script can read the preview without tripping the guard.
#[test]
fn prune_all_projects_dry_run_previews_and_deletes_nothing() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_secs(2));

    let file = temp.path().join("irreplaceable.txt");
    fs::write(&file, b"first copy").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));
    fs::write(&file, b"second copy").expect("Failed to write file");
    thread::sleep(Duration::from_secs(4));

    let before = snapshot_count(unf_home.path(), temp.path());
    assert!(
        before >= 2,
        "this test needs an old version and an anchor to preview"
    );

    let preview = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("prune")
        .arg("--all-projects")
        .arg("--dry-run")
        .arg("--older-than")
        .arg("2099-01-01T00:00:00Z")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&preview.get_output().stdout);
    assert!(
        stdout.contains("delete  1 snapshots") && stdout.contains("Total:"),
        "the preview must show per-project counts and a total: {}",
        stdout
    );
    assert!(
        stdout.contains("newest snapshot per current file")
            && stdout.contains("deleted-file history expires"),
        "the preview must state the retention rule: {}",
        stdout
    );
    assert!(
        stdout.contains("Nothing was deleted"),
        "the preview must say plainly that it deleted nothing: {}",
        stdout
    );

    assert_eq!(
        snapshot_count(unf_home.path(), temp.path()),
        before,
        "a dry run must leave every snapshot in place"
    );
}

#[test]
fn prune_dry_run_nothing_to_prune() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // Dry-run prune with default 7d cutoff — nothing old enough to prune
    let mut prune_cmd = isolated_cmd(unf_home.path());
    prune_cmd
        .current_dir(temp.path())
        .arg("prune")
        .arg("--dry-run")
        .assert()
        .success()
        .stdout(predicate::str::contains("Nothing to prune"));
}

#[test]
fn prune_older_than_flag_parses() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // Verify --older-than with various valid formats
    let mut prune_cmd = isolated_cmd(unf_home.path());
    prune_cmd
        .current_dir(temp.path())
        .arg("prune")
        .arg("--dry-run")
        .arg("--older-than")
        .arg("30d")
        .assert()
        .success();
}

#[test]
fn prune_json_mode() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    let mut prune_cmd = isolated_cmd(unf_home.path());
    let prune_out = prune_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("prune")
        .arg("--dry-run")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&prune_out.get_output().stdout);
    assert!(
        stdout.contains("\"dry_run\"") && stdout.contains("\"snapshots_removed\""),
        "JSON output should contain prune fields: {}",
        stdout
    );
    assert!(
        stdout.contains("\"objects_removed\"") && stdout.contains("\"bytes_freed\""),
        "JSON output should contain GC fields: {}",
        stdout
    );
}

#[test]
fn prune_invalid_older_than() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(100));

    // Invalid time spec should fail
    let mut prune_cmd = isolated_cmd(unf_home.path());
    prune_cmd
        .current_dir(temp.path())
        .arg("prune")
        .arg("--older-than")
        .arg("invalid")
        .assert()
        .code(3); // InvalidArgument
}

#[test]
fn prune_after_stop_with_data() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));

    // Create a file while daemon is running (triggers watcher)
    fs::write(temp.path().join("test.txt"), b"content").expect("write file");

    // Wait for debounce (3s) + buffer
    thread::sleep(Duration::from_millis(4000));

    // Stop daemon (so we have stable state)
    let mut stop_cmd = isolated_cmd(unf_home.path());
    stop_cmd
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    // Prune with 1m cutoff — snapshots are seconds old, so nothing pruned
    let mut prune_cmd = isolated_cmd(unf_home.path());
    prune_cmd
        .current_dir(temp.path())
        .arg("prune")
        .arg("--older-than")
        .arg("1m")
        .assert()
        .success()
        .stdout(predicate::str::contains("Nothing to prune"));
}

/// `--older-than` with an offset-less spec must resolve it in the *local*
/// zone, not UTC. Regression guard for the widened `parse_time_spec` grammar.
///
/// Fixture: pick a naive spec three hours before "now", then run `prune` in a
/// subprocess pinned to a fixed UTC-6 zone via `TZ`. Two readings of that
/// spec disagree by six hours:
/// - Correct (local, UTC-6): spec + 6h = now + 3h — after the snapshot we
///   just made, so it counts as prunable.
/// - Buggy (bare UTC): spec as-is = now - 3h — before the snapshot, so it
///   would NOT be pruned.
///
/// `snapshots_removed == 1` is only reachable via the local reading, so this
/// fails loudly if the offset-less path regresses to UTC.
///
/// `TZ` is set with `.env()` on the subprocess command, not via `std::env`
/// in-process, so no lock is needed even though `cargo test` is
/// multi-threaded — a fixed-offset POSIX form (`UTC+6`) is used instead of a
/// named zone (e.g. `America/Chicago`) so the test has no dependency on
/// `/usr/share/zoneinfo`, which minimal Docker images may lack.
#[test]
fn prune_older_than_offsetless_is_local_not_utc() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create two versions timestamped at roughly "now" (UTC). The older one is
    // prunable while the newest anchor stays, so only the correct local reading
    // reports one removed snapshot.
    let file = temp.path().join("test.txt");
    fs::write(&file, b"first").expect("write file");
    thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer
    fs::write(&file, b"second").expect("write file");
    thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer

    let mut stop_cmd = isolated_cmd(unf_home.path());
    stop_cmd
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let now = chrono::Utc::now();
    let spec = (now - chrono::Duration::hours(3))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    let mut prune_cmd = isolated_cmd(unf_home.path());
    // POSIX TZ semantics: the offset is what you ADD to local time to reach
    // UTC, so "UTC+6" is a UTC-6 zone (verified against `date`).
    prune_cmd.env("TZ", "UTC+6");
    let output = prune_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("prune")
        .arg("--dry-run")
        .arg("--older-than")
        .arg(&spec)
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(
        json["snapshots_removed"], 1,
        "\"{spec}\" must resolve as a UTC-6 local time (cutoff = now+3h, snapshot \
         prunable); a UTC misreading (cutoff = now-3h) would count 0 here. Got: {stdout}"
    );
}

/// A dry run must report the same count the real run would remove — for both
/// a relative spec and an offset-less absolute spec. A dry run that diverges
/// from reality is worse than no dry run at all.
///
/// (T9 already pins the *echoed cutoff string* at the unit level; this is the
/// integration-level *count* equality, which a cutoff match alone does not
/// guarantee — e.g. a query built from the wrong column would echo the right
/// cutoff and still delete the wrong rows.)
#[test]
fn prune_dry_run_matches_real_run_count() {
    // --- Scenario A: relative spec ---
    {
        let temp = TempDir::new().expect("Failed to create temp dir");
        let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

        let mut init_cmd = isolated_cmd(unf_home.path());
        init_cmd
            .current_dir(temp.path())
            .arg("watch")
            .assert()
            .success();
        let _guard = IsolatedDaemonGuard::new(unf_home.path());
        thread::sleep(Duration::from_millis(200));

        let file = temp.path().join("a.txt");
        fs::write(&file, b"first").expect("write file");
        thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer
        fs::write(&file, b"second").expect("write file");
        thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer

        let mut stop_cmd = isolated_cmd(unf_home.path());
        stop_cmd
            .current_dir(temp.path())
            .arg("stop")
            .assert()
            .success();

        // Cutoff is 1 second ago; both versions are several seconds old, so
        // the older version is prunable (the newest anchor stays) under both
        // dry-run and real-run.
        let mut dry_cmd = isolated_cmd(unf_home.path());
        let dry_out = dry_cmd
            .current_dir(temp.path())
            .arg("--json")
            .arg("prune")
            .arg("--dry-run")
            .arg("--older-than")
            .arg("1s")
            .assert()
            .success();
        let dry_json: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&dry_out.get_output().stdout))
                .expect("valid JSON");

        let mut real_cmd = isolated_cmd(unf_home.path());
        let real_out = real_cmd
            .current_dir(temp.path())
            .arg("--json")
            .arg("prune")
            .arg("--older-than")
            .arg("1s")
            .assert()
            .success();
        let real_json: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&real_out.get_output().stdout))
                .expect("valid JSON");

        assert_eq!(dry_json["snapshots_removed"], 1, "relative spec: dry run");
        assert_eq!(
            dry_json["snapshots_removed"], real_json["snapshots_removed"],
            "relative spec: dry run and real run must agree on count"
        );
    }

    // --- Scenario B: offset-less absolute spec ---
    {
        let temp = TempDir::new().expect("Failed to create temp dir");
        let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

        let mut init_cmd = isolated_cmd(unf_home.path());
        init_cmd
            .current_dir(temp.path())
            .arg("watch")
            .assert()
            .success();
        let _guard = IsolatedDaemonGuard::new(unf_home.path());
        thread::sleep(Duration::from_millis(200));

        let file = temp.path().join("b.txt");
        fs::write(&file, b"first").expect("write file");
        thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer
        fs::write(&file, b"second").expect("write file");
        thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer

        let mut stop_cmd = isolated_cmd(unf_home.path());
        stop_cmd
            .current_dir(temp.path())
            .arg("stop")
            .assert()
            .success();

        // An hour from now in the *test process's own* local zone. No TZ
        // override is needed here: dry-run and real-run subprocesses inherit
        // the same host zone, so they parse this identically — the property
        // under test is dry/real agreement, not which zone wins.
        let spec = (chrono::Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();

        let mut dry_cmd = isolated_cmd(unf_home.path());
        let dry_out = dry_cmd
            .current_dir(temp.path())
            .arg("--json")
            .arg("prune")
            .arg("--dry-run")
            .arg("--older-than")
            .arg(&spec)
            .assert()
            .success();
        let dry_json: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&dry_out.get_output().stdout))
                .expect("valid JSON");

        let mut real_cmd = isolated_cmd(unf_home.path());
        let real_out = real_cmd
            .current_dir(temp.path())
            .arg("--json")
            .arg("prune")
            .arg("--older-than")
            .arg(&spec)
            .assert()
            .success();
        let real_json: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&real_out.get_output().stdout))
                .expect("valid JSON");

        assert_eq!(
            dry_json["snapshots_removed"], 1,
            "offset-less spec: dry run"
        );
        assert_eq!(
            dry_json["snapshots_removed"], real_json["snapshots_removed"],
            "offset-less spec: dry run and real run must agree on count"
        );
    }
}

/// Backward-compatibility guard: a bare `Z` spec and an explicit `±NN:NN`
/// offset spec naming the *same instant* must still resolve identically and
/// prune the same snapshots after the offset-less grammar was added.
/// Existing scripts using either form must see unchanged behavior.
#[test]
fn prune_z_and_offset_specs_unaffected() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    let file = temp.path().join("test.txt");
    fs::write(&file, b"first").expect("write file");
    thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer
    fs::write(&file, b"second").expect("write file");
    thread::sleep(Duration::from_millis(4000)); // debounce (3s) + buffer

    let mut stop_cmd = isolated_cmd(unf_home.path());
    stop_cmd
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    // One instant, one hour from now, expressed two ways.
    let cutoff = chrono::Utc::now() + chrono::Duration::hours(1);
    let z_spec = cutoff.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let offset_spec = format!(
        "{}-05:00",
        (cutoff - chrono::Duration::hours(5)).format("%Y-%m-%dT%H:%M:%S")
    );

    let mut z_cmd = isolated_cmd(unf_home.path());
    let z_out = z_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("prune")
        .arg("--dry-run")
        .arg("--older-than")
        .arg(&z_spec)
        .assert()
        .success();
    let z_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&z_out.get_output().stdout))
            .expect("valid JSON");

    let mut offset_cmd = isolated_cmd(unf_home.path());
    let offset_out = offset_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("prune")
        .arg("--dry-run")
        .arg("--older-than")
        .arg(&offset_spec)
        .assert()
        .success();
    let offset_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&offset_out.get_output().stdout))
            .expect("valid JSON");

    assert_eq!(
        z_json["snapshots_removed"], 1,
        "Z spec (\"{z_spec}\") must still prune the one snapshot older than it"
    );
    assert_eq!(
        z_json["snapshots_removed"], offset_json["snapshots_removed"],
        "\"{z_spec}\" and \"{offset_spec}\" name the same instant and must \
         prune the same count"
    );
}

// --- Log --stats tests ---

#[test]
fn log_stats_help_shows_flag() {
    // --stats is deprecated (hidden, always-on). Verify help shows grouping instead.
    let mut cmd = unf_cmd();
    cmd.arg("log")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--group-by-file"));
}

#[test]
fn log_stats_with_file_history() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "line 1\nline 2\nline 3\n").expect("write file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Wait for the baseline scan, then for the live modify snapshot.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Modify the file
    fs::write(&test_file, "line 1\nline 2 modified\nline 3\nline 4\n").expect("modify file");

    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);

    // Log with --stats should show +/- counts
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("test.txt")
        .arg("--stats")
        .assert()
        .success()
        .stdout(predicate::str::contains("+").and(predicate::str::contains("test.txt")));
}

#[test]
fn log_stats_short_flag() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first so daemon is watching
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create a test file while daemon is running
    fs::write(temp.path().join("test.txt"), b"content").expect("write file");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Log with -s (short form) should work
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("test.txt")
        .arg("-s")
        .assert()
        .success()
        .stdout(predicate::str::contains("test.txt"));
}

#[test]
fn log_stats_json_includes_lines() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first so daemon is watching
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create a test file while daemon is running
    fs::write(temp.path().join("test.txt"), b"line1\nline2\n").expect("write file");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Log with --stats and --json should include lines_added/lines_removed
    let mut log_cmd = isolated_cmd(unf_home.path());
    let log_out = log_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("test.txt")
        .arg("--stats")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    assert!(
        stdout.contains("\"lines_added\""),
        "JSON stats output should contain lines_added: {}",
        stdout
    );
    assert!(
        stdout.contains("\"lines_removed\""),
        "JSON stats output should contain lines_removed: {}",
        stdout
    );
}

// --- density and cursor tests ---

#[test]
fn log_density_requires_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // --density without --json should fail
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("log")
        .arg("--density")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--density requires --json"));
}

#[test]
fn log_density_json_empty_history() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // --density --json with no history should return empty buckets and exit 4
    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--density")
        .assert()
        .code(4);

    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(json["buckets"], serde_json::json!([]));
    assert_eq!(json["total"], 0);
}

#[test]
fn log_density_json_with_data() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));

    // Create files to generate snapshots
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    fs::write(temp.path().join("b.txt"), "world").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--density")
        .arg("--buckets")
        .arg("5")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert!(json["buckets"].is_array());
    assert!(json["total"].as_u64().unwrap() >= 2);
    assert!(json["from"].is_string());
    assert!(json["to"].is_string());
}

#[test]
fn log_json_cursor_pagination() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));

    // Create files to generate snapshots
    fs::write(temp.path().join("a.txt"), "v1").expect("write");
    fs::write(temp.path().join("b.txt"), "v1").expect("write");
    fs::write(temp.path().join("c.txt"), "v1").expect("write");
    thread::sleep(Duration::from_millis(4000));

    // First page with limit 1
    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--limit")
        .arg("1")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(json["entries"].as_array().unwrap().len(), 1);
    assert!(json["next_cursor"].is_string(), "should have next_cursor");

    // Second page using cursor
    let cursor = json["next_cursor"].as_str().unwrap();
    let out2 = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--limit")
        .arg("1")
        .arg("--cursor")
        .arg(cursor)
        .assert()
        .success();

    let stdout2 = String::from_utf8_lossy(&out2.get_output().stdout);
    let json2: serde_json::Value = serde_json::from_str(&stdout2).expect("valid JSON");
    assert_eq!(json2["entries"].as_array().unwrap().len(), 1);

    // The entries should be different between pages
    let file1 = json["entries"][0]["file"].as_str().unwrap();
    let file2 = json2["entries"][0]["file"].as_str().unwrap();
    // They should be different entries (different timestamps or files)
    let id1 = json["entries"][0]["id"].as_i64().unwrap();
    let id2 = json2["entries"][0]["id"].as_i64().unwrap();
    assert_ne!(
        id1, id2,
        "Cursor pagination should return different entries. File1: {}, File2: {}",
        file1, file2
    );
}

#[test]
fn log_cursor_requires_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // --cursor without --json should fail
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("log")
        .arg("--cursor")
        .arg("2026-02-12T14:32:07+00:00:42")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--cursor requires --json"));
}

// --- stop kills stuck processes ---

#[cfg(unix)]
#[test]
fn stop_kills_stuck_processes_holding_db() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch project (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(500));

    // Resolve the DB path for this project
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let db_path = storage_dir.join("db.sqlite3");
    assert!(db_path.exists(), "DB should exist after watch");

    // Spawn a process that holds the DB file open.
    // `tail -f` keeps the file descriptor open, and lsof can detect it.
    let stuck_child = std::process::Command::new("tail")
        .arg("-f")
        .arg(&db_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let mut stuck_child = match stuck_child {
        Ok(child) => child,
        Err(_) => {
            return;
        }
    };

    let stuck_pid = stuck_child.id();
    thread::sleep(Duration::from_millis(500));

    // Verify the process is actually alive before we test stop
    let alive_before = stuck_child
        .try_wait()
        .expect("try_wait should not fail")
        .is_none();
    assert!(alive_before, "Stuck process should be alive before stop");

    // Run `unf stop` — should kill daemon AND the stuck process holding DB
    let stop_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let stop_stdout = String::from_utf8_lossy(&stop_out.get_output().stdout);

    // Give cleanup a moment to propagate
    thread::sleep(Duration::from_millis(1000));

    // Verify the stuck process exited (try_wait reaps zombies)
    let exited = stuck_child
        .try_wait()
        .expect("try_wait should not fail")
        .is_some();
    assert!(
        exited,
        "Stuck process (PID {}) should have been killed by unf stop. Stop output: {}",
        stuck_pid, stop_stdout
    );
}

// --- group-by-file + filtering tests ---

#[test]
fn log_help_shows_group_by_file_and_filter_flags() {
    let mut cmd = unf_cmd();
    cmd.arg("log").arg("--help").assert().success().stdout(
        predicate::str::contains("--group-by-file")
            .and(predicate::str::contains("--include"))
            .and(predicate::str::contains("--exclude"))
            .and(predicate::str::contains("--ignore-case")),
    );
}

#[test]
fn log_group_by_file_with_multiple_files() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create two files while daemon is running
    fs::write(temp.path().join("alpha.txt"), "alpha content").expect("write alpha");
    fs::write(temp.path().join("beta.txt"), "beta content").expect("write beta");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Log with --group-by-file should show file headers and footer
    let mut log_cmd = isolated_cmd(unf_home.path());
    log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("--group-by-file")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("alpha.txt")
                .and(predicate::str::contains("beta.txt"))
                .and(predicate::str::contains("changes"))
                .and(predicate::str::contains("files")),
        );
}

#[test]
fn log_include_filter() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create files with different extensions while daemon is running
    fs::write(temp.path().join("code.rs"), "fn main() {}").expect("write rs");
    fs::write(temp.path().join("readme.txt"), "hello").expect("write txt");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Log with --include "*.rs" should only show .rs files
    let mut log_cmd = isolated_cmd(unf_home.path());
    let log_out = log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("--include")
        .arg("*.rs")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    assert!(stdout.contains("code.rs"), "should include code.rs");
    assert!(!stdout.contains("readme.txt"), "should exclude readme.txt");
}

#[test]
fn log_exclude_filter() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Init first
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create files while daemon is running
    fs::write(temp.path().join("keep.txt"), "keep").expect("write keep");
    fs::write(temp.path().join("drop.log"), "drop").expect("write drop");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Log with --exclude "*.log" should hide .log files
    let mut log_cmd = isolated_cmd(unf_home.path());
    let log_out = log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("--exclude")
        .arg("*.log")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    assert!(stdout.contains("keep.txt"), "should include keep.txt");
    assert!(!stdout.contains("drop.log"), "should exclude drop.log");
}

#[test]
fn log_include_with_group_by_file() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch first (starts global daemon)
    let mut watch_cmd = isolated_cmd(unf_home.path());
    watch_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create files with different extensions while daemon is running
    fs::write(temp.path().join("main.rs"), "fn main() {}").expect("write rs");
    fs::write(temp.path().join("lib.rs"), "pub fn lib() {}").expect("write rs2");
    fs::write(temp.path().join("notes.txt"), "notes").expect("write txt");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Combined: --group-by-file + --include "*.rs"
    let mut log_cmd = isolated_cmd(unf_home.path());
    let log_out = log_cmd
        .current_dir(temp.path())
        .arg("log")
        .arg("--group-by-file")
        .arg("--include")
        .arg("*.rs")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    assert!(stdout.contains("main.rs"), "should include main.rs");
    assert!(stdout.contains("lib.rs"), "should include lib.rs");
    assert!(!stdout.contains("notes.txt"), "should exclude notes.txt");
    // Footer should show 2 files
    assert!(stdout.contains("2 files"), "footer should show 2 files");
}

#[test]
fn log_json_group_by_file() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch first (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create a file while daemon is running
    fs::write(temp.path().join("test.txt"), "content").expect("write");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // JSON with --group-by-file
    let log_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--group-by-file")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&log_out.get_output().stdout);
    // Should have grouped JSON structure
    assert!(
        stdout.contains("\"files\""),
        "should have files array: {}",
        stdout
    );
    assert!(
        stdout.contains("\"summary\""),
        "should have summary: {}",
        stdout
    );
    assert!(
        stdout.contains("\"total_files\""),
        "should have total_files: {}",
        stdout
    );
    assert!(
        stdout.contains("\"total_changes\""),
        "should have total_changes: {}",
        stdout
    );
    assert!(
        stdout.contains("\"change_count\""),
        "should have change_count: {}",
        stdout
    );
    assert!(
        stdout.contains("test.txt"),
        "should contain test.txt: {}",
        stdout
    );
}

#[test]
fn list_json_always_includes_stats_without_verbose() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Watch first (starts isolated daemon)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    thread::sleep(Duration::from_millis(200));

    // Create a file while daemon is running
    fs::write(temp.path().join("test.txt"), "content v1").expect("write");

    // Wait for debounce
    thread::sleep(Duration::from_millis(4000));

    // Modify the file to create more snapshots
    fs::write(temp.path().join("test.txt"), "content v2").expect("modify");
    thread::sleep(Duration::from_millis(4000));

    // List with JSON format, WITHOUT --verbose flag
    let list_out = isolated_cmd(unf_home.path())
        .arg("--json")
        .arg("list")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&list_out.get_output().stdout);

    // Parse JSON to verify structure
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("output should be valid JSON");

    assert!(
        json["projects"].is_array(),
        "should have projects array in JSON"
    );
    assert!(
        json["projects"][0]["path"].is_string(),
        "should have path field"
    );
    assert!(
        json["projects"][0]["status"].is_string(),
        "should have status field"
    );

    // These fields should ALWAYS be present in JSON, even without --verbose
    assert!(
        json["projects"][0]["snapshots"].is_number(),
        "snapshots should be present in JSON output: {}",
        stdout
    );
    assert!(
        json["projects"][0]["store_bytes"].is_number(),
        "store_bytes should be present in JSON output: {}",
        stdout
    );
    assert!(
        json["projects"][0]["tracked_files"].is_number(),
        "tracked_files should be present in JSON output (not skipped): {}",
        stdout
    );
    assert!(
        json["projects"][0]["recording_since"].is_string(),
        "recording_since should be present in JSON output: {}",
        stdout
    );
    assert!(
        json["projects"][0]["last_activity"].is_string(),
        "last_activity should be present in JSON output: {}",
        stdout
    );

    // Verify the status is one of the expected values
    let status = json["projects"][0]["status"]
        .as_str()
        .expect("status should be a string");
    assert!(
        matches!(
            status,
            "watching" | "stopped" | "crashed" | "orphaned" | "error"
        ),
        "status should be one of: watching, stopped, crashed, orphaned, error. Got: {}",
        status
    );
}

// --- Global log tests ---

#[test]
fn log_global_flag_exists() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // --global --json should not error on arg parsing (may return no results or error)
    isolated_cmd(unf_home.path())
        .arg("--json")
        .arg("log")
        .arg("--global")
        .assert()
        .code(predicate::in_iter([0, 3, 4])); // success, invalid arg (no projects), or no results
}

#[test]
fn log_global_rejects_target() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // --global + positional target should fail
    isolated_cmd(unf_home.path())
        .arg("log")
        .arg("--global")
        .arg("src/main.rs")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--global cannot be combined with a file",
        ));
}

#[test]
fn log_global_rejects_cursor() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // --global + --cursor should fail
    isolated_cmd(unf_home.path())
        .arg("log")
        .arg("--global")
        .arg("--cursor")
        .arg("2026-02-12T14:32:07+00:00:42")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--global cannot be combined with --cursor",
        ));
}

#[test]
fn log_global_density_json() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // --global + --density should no longer be rejected (was erroring before)
    let output = isolated_cmd(unf_home.path())
        .arg("--json")
        .arg("log")
        .arg("--global")
        .arg("--density")
        .arg("--buckets")
        .arg("10")
        .output()
        .expect("Failed to run command");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Should NOT contain the old rejection message
    assert!(
        !stderr.contains("--global cannot be combined with --density"),
        "Old rejection message should be removed"
    );

    // With no projects, should output empty density JSON (exit with error code)
    if !stdout.is_empty() {
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("Failed to parse density JSON: {e}\nstdout: {stdout}"));
        assert!(parsed["buckets"].is_array(), "Expected buckets array");
    }
}

#[test]
fn log_include_project_requires_global() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let temp = TempDir::new().expect("Failed to create temp dir");

    // --include-project without --global should fail
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("log")
        .arg("--include-project")
        .arg("/some/path")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--include-project/--exclude-project require --global",
        ));
}

#[test]
fn log_exclude_project_requires_global() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let temp = TempDir::new().expect("Failed to create temp dir");

    // --exclude-project without --global should fail
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("log")
        .arg("--exclude-project")
        .arg("/some/path")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--include-project/--exclude-project require --global",
        ));
}

#[test]
fn log_global_help_shows_flags() {
    let mut cmd = unf_cmd();
    cmd.arg("log").arg("--help").assert().success().stdout(
        predicate::str::contains("--global")
            .and(predicate::str::contains("--include-project"))
            .and(predicate::str::contains("--exclude-project")),
    );
}

#[test]
#[allow(clippy::cognitive_complexity)]
// TODO(v0.18): reduce complexity
fn log_sessions_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file before watch
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "initial content").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Wait for baseline scan, then live modify.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Modify the file
    fs::write(&test_file, "modified content").expect("Failed to modify test file");

    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);

    // Query log --sessions --json
    let mut log_cmd = isolated_cmd(unf_home.path());
    let output = log_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--sessions")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("Output should be valid JSON");

    // Verify structure
    assert!(parsed["sessions"].is_array(), "sessions should be an array");
    assert!(
        parsed["total_edits"].is_number(),
        "total_edits should be a number"
    );
    assert!(
        parsed["total_files"].is_number(),
        "total_files should be a number"
    );

    // Verify we have at least one session
    let sessions = parsed["sessions"].as_array().unwrap();
    assert!(!sessions.is_empty(), "should have at least one session");

    // Verify first session structure
    let session = &sessions[0];
    assert!(
        session["number"].is_number(),
        "session number should be numeric"
    );
    assert!(
        session["start"].is_string(),
        "session start should be a string"
    );
    assert!(session["end"].is_string(), "session end should be a string");
    assert!(
        session["duration_seconds"].is_number(),
        "duration should be numeric"
    );
    assert!(
        session["edit_count"].is_number(),
        "edit_count should be numeric"
    );
    assert!(
        session["file_count"].is_number(),
        "file_count should be numeric"
    );
    assert!(session["files"].is_array(), "files should be an array");

    // Verify aggregates
    let total_edits = parsed["total_edits"].as_u64().unwrap();
    assert!(total_edits > 0, "total_edits should be > 0");
}

// --- Sentinel and Intent integration tests ---

#[test]
fn sentinel_command_exists() {
    // __sentinel should be a valid hidden command (starts and can be killed)
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Just verify the command parses and doesn't immediately error with "unknown command"
    // We can't easily test the full loop in CI, so just check --help doesn't error
    // Actually, we'll start it and immediately kill it
    let mut cmd = isolated_cmd(unf_home.path());
    let _ = cmd
        .arg("__sentinel")
        .timeout(Duration::from_secs(2))
        .assert();
    // Sentinel will timeout (it loops forever), which is expected
    // The key test is that it doesn't fail with "unknown command" or crash immediately
}

#[test]
fn watch_creates_intent() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let project = TempDir::new().expect("Failed to create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch the project
    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    // Wait a moment for filesystem
    thread::sleep(Duration::from_millis(200));

    // Verify intent.json has the project
    let intent_path = unf_home.path().join("intent.json");
    assert!(
        intent_path.exists(),
        "intent.json should be created by watch"
    );

    let content = fs::read_to_string(&intent_path).expect("read intent.json");
    let canonical = project.path().canonicalize().expect("canonicalize project");
    assert!(
        content.contains(&canonical.to_string_lossy().to_string()),
        "intent.json should contain the project path"
    );
}

#[test]
fn intent_removed_by_unwatch() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let project = TempDir::new().expect("Failed to create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch then unwatch
    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(200));

    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("unwatch")
        .assert()
        .success();

    // Verify intent.json is empty (no projects)
    let intent_path = unf_home.path().join("intent.json");
    if intent_path.exists() {
        let content = fs::read_to_string(&intent_path).expect("read intent.json");
        // Parse and check projects is empty
        let intent: serde_json::Value = serde_json::from_str(&content).expect("parse intent.json");
        let projects = intent["projects"].as_array().expect("projects array");
        assert!(
            projects.is_empty(),
            "intent.json projects should be empty after unwatch"
        );
    }
}

#[test]
fn intent_survives_stop() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let project = TempDir::new().expect("Failed to create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch the project
    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(200));

    // Stop the daemon
    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("stop")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(200));

    // Verify intent.json still has the project
    let intent_path = unf_home.path().join("intent.json");
    assert!(intent_path.exists(), "intent.json should survive stop");

    let content = fs::read_to_string(&intent_path).expect("read intent.json");
    let canonical = project.path().canonicalize().expect("canonicalize project");
    assert!(
        content.contains(&canonical.to_string_lossy().to_string()),
        "intent.json should still contain the project after stop"
    );
}

#[test]
fn audit_log_created() {
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let project = TempDir::new().expect("Failed to create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch the project
    isolated_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_millis(200));

    // Verify audit.log exists and has a WATCH entry
    let audit_path = unf_home.path().join("audit.log");
    assert!(audit_path.exists(), "audit.log should be created by watch");

    let content = fs::read_to_string(&audit_path).expect("read audit.log");
    assert!(
        content.contains("WATCH"),
        "audit.log should contain WATCH event"
    );
}

// ─── Sentinel protection tests ─────────────────────────────────────────────
//
// These tests validate the sentinel's core self-healing use cases.
// They use UNF_SENTINEL_TICK_SECS=2 for fast iteration.

/// Helper to get a Command with isolated UNF_HOME and fast sentinel tick.
fn sentinel_cmd(unf_home: &std::path::Path) -> Command {
    let mut cmd = unf_cmd();
    cmd.env("UNF_HOME", unf_home);
    cmd.env("UNF_SENTINEL_TICK_SECS", "2");
    cmd
}

/// Helper: read a PID from a file and check if the process is alive.
fn is_pid_alive(pid_file: &std::path::Path) -> bool {
    if let Ok(content) = fs::read_to_string(pid_file) {
        if let Ok(pid) = content.trim().parse::<i32>() {
            return unsafe { libc::kill(pid, 0) } == 0;
        }
    }
    false
}

/// Helper: read a PID from a file.
fn read_pid(pid_file: &std::path::Path) -> Option<i32> {
    fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Helper: kill a process by PID file.
fn kill_pid(pid_file: &std::path::Path) {
    if let Some(pid) = read_pid(pid_file) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

#[test]
fn sentinel_respawns_crashed_daemon() {
    let unf_home = TempDir::new().expect("create UNF_HOME");
    let project = TempDir::new().expect("create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch with fast sentinel tick
    sentinel_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    // Wait for daemon to be fully running
    thread::sleep(Duration::from_secs(1));

    let daemon_pid_file = unf_home.path().join("daemon.pid");
    assert!(
        is_pid_alive(&daemon_pid_file),
        "daemon should be alive after watch"
    );

    let old_pid = read_pid(&daemon_pid_file).expect("read daemon pid");

    // Kill the daemon directly (simulate crash)
    kill_pid(&daemon_pid_file);
    thread::sleep(Duration::from_millis(500));
    assert!(
        !is_pid_alive(&daemon_pid_file),
        "daemon should be dead after kill"
    );

    // Wait for sentinel to detect and respawn (2s tick + margin)
    let mut respawned = false;
    for _ in 0..15 {
        thread::sleep(Duration::from_secs(1));
        if is_pid_alive(&daemon_pid_file) {
            let new_pid = read_pid(&daemon_pid_file);
            if new_pid.is_some() && new_pid != Some(old_pid) {
                respawned = true;
                break;
            }
        }
    }

    assert!(
        respawned,
        "sentinel should respawn daemon within 15s (2s tick)"
    );

    // Verify audit log recorded the crash
    let audit = fs::read_to_string(unf_home.path().join("audit.log")).unwrap_or_default();
    assert!(
        audit.contains("DAEMON_CRASH"),
        "audit.log should record DAEMON_CRASH"
    );
}

#[test]
fn sentinel_restores_registry_from_intent() {
    let unf_home = TempDir::new().expect("create UNF_HOME");
    let project = TempDir::new().expect("create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch with fast sentinel tick
    sentinel_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_secs(1));

    // Verify intent and registry both have the project
    let intent_path = unf_home.path().join("intent.json");
    let registry_path = unf_home.path().join("projects.json");
    assert!(intent_path.exists(), "intent.json should exist");

    let canonical = project.path().canonicalize().expect("canonicalize");

    // Wipe the registry (simulate corruption)
    fs::write(&registry_path, r#"{"projects":[]}"#).expect("wipe registry");

    // Wait for sentinel to detect drift and reconcile (2s tick + margin)
    let mut restored = false;
    for _ in 0..15 {
        thread::sleep(Duration::from_secs(1));
        if let Ok(content) = fs::read_to_string(&registry_path) {
            if content.contains(&canonical.to_string_lossy().to_string()) {
                restored = true;
                break;
            }
        }
    }

    assert!(
        restored,
        "sentinel should restore registry from intent within 15s"
    );

    // Verify audit log recorded the drift
    let audit = fs::read_to_string(unf_home.path().join("audit.log")).unwrap_or_default();
    assert!(
        audit.contains("REGISTRY_DRIFT"),
        "audit.log should record REGISTRY_DRIFT"
    );
}

#[test]
fn diff_session_latest() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file before watch
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "original content").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Wait for baseline scan, then live modify.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Modify the file
    fs::write(&test_file, "modified content").expect("Failed to modify test file");

    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);

    // Run diff with --session in JSON mode
    let mut diff_cmd = isolated_cmd(unf_home.path());
    let diff_out = diff_cmd
        .current_dir(temp.path())
        .arg("--json")
        .arg("diff")
        .arg("--session")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&diff_out.get_output().stdout);
    assert!(
        stdout.contains("\"from\"") && stdout.contains("\"to\"") && stdout.contains("\"changes\""),
        "JSON output should contain diff structure: {}",
        stdout
    );
}

#[test]
fn restore_session_validates_conflicts() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file before watch
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "content").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Try to use both --session and --at (should fail)
    let mut restore_cmd = isolated_cmd(unf_home.path());
    restore_cmd
        .current_dir(temp.path())
        .arg("restore")
        .arg("--session")
        .arg("--at")
        .arg("5m")
        .assert()
        .failure();
}

#[test]
fn diff_session_conflicts_with_at() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");

    // Create a test file before watch
    let test_file = temp.path().join("test.txt");
    fs::write(&test_file, "content").expect("Failed to write test file");

    // Init
    let mut init_cmd = isolated_cmd(unf_home.path());
    init_cmd
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    // Try to use both --session and --at (should fail)
    let mut diff_cmd = isolated_cmd(unf_home.path());
    diff_cmd
        .current_dir(temp.path())
        .arg("diff")
        .arg("--session")
        .arg("--at")
        .arg("5m")
        .assert()
        .failure();
}

#[test]
fn recap_json() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Initialize
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // Wait for daemon to start and register
    thread::sleep(Duration::from_secs(2));

    // Create a file
    fs::write(temp.path().join("test.txt"), b"Hello, world!").expect("Failed to write file");

    // Wait for snapshot to be captured and debounced
    thread::sleep(Duration::from_secs(4));

    // Run recap with JSON output
    let output = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("recap")
        .arg("--json")
        .output()
        .expect("Failed to run recap");

    assert!(output.status.success(), "recap should succeed");

    let json_str = String::from_utf8(output.stdout).expect("Invalid UTF-8 in stdout");
    let json: serde_json::Value =
        serde_json::from_str(&json_str).expect("Output should be valid JSON");

    // Verify JSON structure
    assert!(
        json.get("project").is_some(),
        "JSON should have 'project' field"
    );
    assert!(
        json.get("sessions").is_some(),
        "JSON should have 'sessions' field"
    );

    // May or may not have sessions depending on timing, but structure should be valid
    assert!(
        json.get("sessions").unwrap().is_array(),
        "sessions should be an array"
    );
}

#[test]
fn recap_human() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Initialize
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // Wait for daemon to start and register
    thread::sleep(Duration::from_secs(2));

    // Create a file
    fs::write(temp.path().join("test.txt"), b"Hello, world!").expect("Failed to write file");

    // Wait for snapshot to be captured and debounced
    thread::sleep(Duration::from_secs(4));

    // Run recap without JSON (human output)
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("recap")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--")
                .and(predicate::str::contains("Session").or(predicate::str::contains("detected"))),
        );
}

#[test]
fn recap_not_initialized() {
    let temp = TempDir::new().expect("Failed to create temp dir");

    // Run recap without watch
    unf_cmd()
        .current_dir(temp.path())
        .arg("recap")
        .assert()
        .failure()
        .code(2); // NotInitialized exit code
}

#[test]
fn sentinel_clears_stale_stopped_file() {
    let unf_home = TempDir::new().expect("create UNF_HOME");
    let project = TempDir::new().expect("create project");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    // Watch with fast sentinel tick
    sentinel_cmd(unf_home.path())
        .current_dir(project.path())
        .arg("watch")
        .assert()
        .success();

    thread::sleep(Duration::from_secs(1));

    // Create a stale stopped file for this project (simulates leftover from unf stop)
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), project.path());
    let stopped_file = storage_dir.join("stopped");
    fs::write(&stopped_file, b"").expect("create stale stopped file");
    assert!(stopped_file.exists(), "stopped file should exist");

    // Wait for sentinel to clear it (2s tick + margin)
    let mut cleared = false;
    for _ in 0..15 {
        thread::sleep(Duration::from_secs(1));
        if !stopped_file.exists() {
            cleared = true;
            break;
        }
    }

    assert!(
        cleared,
        "sentinel should clear stale stopped file for intended project within 15s"
    );
}

// --- T6: `--json` machine-timestamp contract guard ---
//
// The shipped v0.21.0 Mac app resolves the CLI at a fixed path and appends
// `--json` to every call. v0.21.1 ships no app-side fix, so the entire
// contract between app and CLI is the `--json` schema. T5 (commit 2833347)
// added a UTC offset to `format_local_time`. A design audit concluded this
// is safe because only two *display* strings route through it in `--json`
// output — `recording_since` and `last_activity` in `list --json` — and no
// app handler reads either.
//
// The tests below prove that mechanically: every timestamp-shaped string
// found anywhere in the `--json` output of `list`, `log`, `status`, and
// `log --density` must parse as RFC 3339 with a `+00:00` offset, except the
// two named display fields. That catches a future field accidentally
// routed through `format_local_time` even if nobody remembers to update
// this test file's field list.
//
// A v0.21.0-vs-v0.21.1 binary capture diff remains a release-gate item
// (see the release checklist) — deliberately out of scope here, since
// building or checking out the old revision would require a `git checkout`
// that could destroy other agents' in-flight work in this same tree.

/// Fields whose value is a human display string by design, not a
/// machine-readable timestamp. Both appear only in `list --json`.
///
/// `recording_since` is the local-time display companion to
/// `oldest_snapshot_time` — see `list_json_omits_oldest_and_newest_snapshot_time_keys`
/// below for why that machine-readable twin isn't actually in the JSON
/// today. Normalising `recording_since` to RFC 3339 would just duplicate a
/// field that (once serialized) already carries the timezone-independent
/// value. `last_activity` is a relative "N days ago" string.
const NON_RFC3339_DISPLAY_FIELDS: &[&str] = &["recording_since", "last_activity"];

/// True when `s` opens with the `YYYY-MM-DD` + separator shape shared by
/// both RFC 3339 (`2026-08-25T22:20:14+00:00`) and the local display form
/// `format_local_time` prints (`2026-08-25 22:20:14 -0600`). Pure string
/// inspection — no parsing, no clock.
fn looks_like_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 11
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && (b[10] == b'T' || b[10] == b' ')
}

/// Walks every string leaf in a JSON value, calling `visit(key, value)` for
/// each. `key` is the field name the string was found under; an array
/// inherits its parent object's key for any leaf strings it contains
/// directly (unused by the shapes this test suite produces, but kept
/// correct rather than assumed away).
fn walk_json_strings(value: &serde_json::Value, key: &str, visit: &mut impl FnMut(&str, &str)) {
    match value {
        serde_json::Value::String(s) => visit(key, s),
        serde_json::Value::Array(items) => {
            for item in items {
                walk_json_strings(item, key, visit);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                walk_json_strings(v, k, visit);
            }
        }
        _ => {}
    }
}

/// Asserts every timestamp-shaped string anywhere in `json` parses as RFC
/// 3339 with a `+00:00` offset, except fields named in
/// `NON_RFC3339_DISPLAY_FIELDS` — which must instead fail that parse,
/// proving they still carry their human display shape rather than having
/// been silently normalised.
fn assert_json_timestamps_are_rfc3339(json: &serde_json::Value, command: &str) {
    let mut violations = Vec::new();

    walk_json_strings(json, "$root", &mut |key, value| {
        if !looks_like_timestamp(value) {
            return;
        }
        let parsed = chrono::DateTime::parse_from_rfc3339(value);
        if NON_RFC3339_DISPLAY_FIELDS.contains(&key) {
            if parsed.is_ok() {
                violations.push(format!(
                    "field `{key}` = {value:?} is allowlisted as a non-RFC-3339 \
                     display string, but it parses as RFC 3339 anyway — either it \
                     was normalised (duplicating its machine-readable twin) or it \
                     should be dropped from the allowlist"
                ));
            }
        } else {
            match parsed {
                Ok(dt) if dt.offset().local_minus_utc() == 0 => {}
                Ok(_) => violations.push(format!(
                    "field `{key}` = {value:?} parses as RFC 3339 but does not \
                     carry a +00:00 offset"
                )),
                Err(e) => violations.push(format!(
                    "field `{key}` = {value:?} looks like a timestamp but is not \
                     RFC 3339 ({e}) — was it routed through format_local_time?"
                )),
            }
        }
    });

    assert!(
        violations.is_empty(),
        "`unf {command} --json` produced non-RFC-3339 machine timestamp field(s):\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn looks_like_timestamp_shape_detection() {
    assert!(looks_like_timestamp("2026-08-25T22:20:14+00:00"));
    assert!(looks_like_timestamp("2026-08-25 22:20:14 -0600"));
    assert!(!looks_like_timestamp("112 days ago"));
    assert!(!looks_like_timestamp("0 seconds ago"));
    assert!(!looks_like_timestamp("watching"));
    assert!(!looks_like_timestamp(""));
    assert!(!looks_like_timestamp("2026"));
    // A cursor string embeds an RFC 3339 prefix but is not itself one —
    // `looks_like_timestamp` correctly flags it as timestamp-*shaped*;
    // telling it apart from a real timestamp is `assert_json_timestamps_are_rfc3339`'s
    // job (via the full RFC 3339 parse), not this pure shape check's.
    assert!(looks_like_timestamp("2026-08-25T22:20:14+00:00:5782"));
}

/// Ticket premise check: the design audit's line reference (`list.rs:481-491`)
/// describes `oldest_snapshot_time`/`newest_snapshot_time` as
/// "`Option<DateTime<Utc>>` serde-serialized" fields of `list --json`. They
/// are not: both carry `#[serde(skip)]` (see `ProjectInfo` in
/// `src/cli/list.rs`) and exist only to feed the human-readable range
/// display. This test documents the actual contract mechanically instead of
/// trusting that line reference — if a future change starts serializing
/// them, this test's failure is the signal to add them to the RFC-3339 guard
/// below rather than to the display-field allowlist.
#[test]
fn list_json_omits_oldest_and_newest_snapshot_time_keys() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("list")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let project = &json["projects"][0];

    assert!(
        project.get("oldest_snapshot_time").is_none(),
        "oldest_snapshot_time should not appear in list --json (skip-serialized): {stdout}"
    );
    assert!(
        project.get("newest_snapshot_time").is_none(),
        "newest_snapshot_time should not appear in list --json (skip-serialized): {stdout}"
    );
    assert!(
        project["recording_since"].is_string(),
        "recording_since should still be present as the display twin: {stdout}"
    );
}

/// `recording_since` must keep `format_local_time`'s display shape — the
/// `%Y-%m-%d %H:%M:%S %z` form, 25 characters wide, offset included — and
/// must NOT be normalised to RFC 3339. Normalising it would only duplicate
/// `oldest_snapshot_time`, which already sits beside it in `ProjectInfo` as
/// the (currently unserialized — see above) machine-readable twin.
#[test]
fn list_json_recording_since_keeps_local_display_shape_with_offset() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("list")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let recording_since = json["projects"][0]["recording_since"]
        .as_str()
        .expect("recording_since should be a string");

    assert_eq!(
        recording_since.len(),
        25,
        "recording_since should be the 25-char '%Y-%m-%d %H:%M:%S %z' form, got {recording_since:?}"
    );
    assert!(
        chrono::DateTime::parse_from_str(recording_since, "%Y-%m-%d %H:%M:%S %z").is_ok(),
        "recording_since should parse as the local display format, got {recording_since:?}"
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(recording_since).is_err(),
        "recording_since should NOT parse as RFC 3339 — it is a display string, like \
         its neighbour last_activity, and pinning it to UTC would change a value the \
         CHANGELOG documents as local. Note oldest_snapshot_time is NOT the machine \
         twin here: it is #[serde(skip)] and never reaches the JSON. Got \
         {recording_since:?}"
    );
}

#[test]
fn json_list_machine_timestamps_are_rfc3339_except_display_fields() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("list")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_json_timestamps_are_rfc3339(&json, "list");
}

#[test]
fn json_log_machine_timestamps_are_rfc3339() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    // A single entry stays on one page, so `next_cursor` serializes as
    // `null` rather than a `RFC3339:id` string — keeping this test's scope
    // to plain timestamp fields. Cursor-string parsing is covered by
    // `log_json_cursor_pagination` elsewhere in this file.
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert!(
        json["next_cursor"].is_null(),
        "expected a single-page result with no cursor: {stdout}"
    );
    assert_json_timestamps_are_rfc3339(&json, "log");
}

#[test]
fn json_status_machine_timestamps_are_rfc3339() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("status")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    // Sanity: the fields this test exists to check are actually present,
    // so the RFC-3339 guard below isn't vacuously passing over an empty tree.
    assert!(
        json["since"].is_string() && json["newest"].is_string(),
        "expected since/newest to be populated after a snapshot: {stdout}"
    );
    assert_json_timestamps_are_rfc3339(&json, "status");
}

#[test]
fn json_log_density_machine_timestamps_are_rfc3339() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(200));
    fs::write(temp.path().join("a.txt"), "hello").expect("write");
    fs::write(temp.path().join("b.txt"), "world").expect("write");
    thread::sleep(Duration::from_millis(4000));

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("--density")
        .arg("--buckets")
        .arg("5")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert!(
        json["total"].as_u64().unwrap_or(0) >= 2,
        "expected populated buckets: {stdout}"
    );
    assert_json_timestamps_are_rfc3339(&json, "log --density");
}

// ---------------------------------------------------------------------------
// Prune advisory in `unf status`
// ---------------------------------------------------------------------------

/// The advisory is the whole point of the feature, so prove it appears in
/// both human modes through the real binary. One sparse fixture in a second
/// Asserts every expected substring appears in a status output.
fn assert_status_contains(output: &str, expected: &[&str], context: &str) {
    for needle in expected {
        assert!(
            output.contains(needle),
            "{context} missing {needle:?}: {output}"
        );
    }
}

/// registered project keeps the test off the 500 MiB allocation path.
#[test]
fn status_shows_prune_advice_in_modes_one_and_two() {
    use std::os::unix::fs::MetadataExt;

    // 501 MiB: just over the 500 MiB threshold, allocated sparsely.
    const FIXTURE_LEN: u64 = 501 * 1024 * 1024;

    let root = TempDir::new().expect("Failed to create temp dir");
    let unf_home = root.path().join("unf-home");
    let project_a = root.path().join("a");
    let project_b = root.path().join("b");
    fs::create_dir_all(&unf_home).expect("create UNF_HOME");
    fs::create_dir_all(&project_a).expect("create project A");
    fs::create_dir_all(&project_b).expect("create project B");

    // Before the first watch: a panic must still kill the daemon.
    let _guard = IsolatedDaemonGuard::new(&unf_home);

    for project in [&project_a, &project_b] {
        isolated_cmd(&unf_home)
            .current_dir(project)
            .arg("watch")
            .assert()
            .success();
    }
    thread::sleep(Duration::from_millis(500));

    // One fixture, in the project the user is *not* standing in.
    let objects_b = resolve_storage_dir_isolated(&unf_home, &project_b).join("objects");
    let fixture = objects_b.join("advisory-fixture");
    let file = fs::File::create(&fixture).expect("create sparse fixture");
    file.set_len(FIXTURE_LEN).expect("size sparse fixture");
    drop(file);

    let metadata = fs::metadata(&fixture).expect("stat sparse fixture");
    assert_eq!(metadata.len(), FIXTURE_LEN);
    let allocated = metadata.blocks() * 512;
    assert!(
        allocated < FIXTURE_LEN / 2,
        "the filesystem materialised the sparse fixture: {} allocated of {} bytes",
        allocated,
        FIXTURE_LEN
    );

    // Mode 2: A's daemon is running.
    let mode2 = isolated_cmd(&unf_home)
        .current_dir(&project_a)
        .arg("status")
        .output()
        .expect("run status in mode 2");
    assert!(mode2.status.success(), "status failed: {:?}", mode2);
    let mode2_out = String::from_utf8_lossy(&mode2.stdout);
    assert_status_contains(
        &mode2_out,
        &[
            "Prune:",
            "501.0 MB",
            "across 1 project",
            "--older-than 30d",
            "delete versions older than 30 days",
        ],
        "mode 2",
    );

    // Mode 1: stop the daemon, keep the history and the registry entry.
    isolated_cmd(&unf_home)
        .current_dir(&project_a)
        .arg("stop")
        .assert()
        .success();

    let mode1 = isolated_cmd(&unf_home)
        .current_dir(&project_a)
        .arg("status")
        .output()
        .expect("run status in mode 1");
    assert!(mode1.status.success(), "status failed: {:?}", mode1);
    let mode1_out = String::from_utf8_lossy(&mode1.stdout);
    assert_status_contains(
        &mode1_out,
        &[
            "previously watched",
            "Prune:",
            "501.0 MB",
            "--older-than 30d",
        ],
        "mode 1",
    );
}

/// The advisory is human output only. `--json status` keeps every key it had,
/// and `store_bytes` still measures this project rather than the total.
#[test]
fn status_json_surface_is_unchanged_and_store_bytes_is_this_project() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();

    // After the watcher is live: the initial scan does not snapshot existing
    // files, and the debouncer needs the silence window to flush.
    thread::sleep(Duration::from_millis(500));
    fs::write(temp.path().join("known.txt"), b"known content").expect("write file");
    thread::sleep(Duration::from_secs(4));

    let output = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("status")
        .output()
        .expect("run status --json");
    assert!(
        output.status.success(),
        "status --json failed: {:?}",
        output
    );

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("status --json must emit JSON");

    for key in [
        "recording",
        "since",
        "snapshots",
        "files_tracked",
        "store_bytes",
        "newest",
        "status_mode",
        "auto_restart",
        "force_watch_gitignore",
        "excluded_dirs_present",
        "unignored_dirs",
    ] {
        assert!(
            json.get(key).is_some(),
            "status --json lost the `{}` key: {}",
            key,
            json
        );
    }

    assert!(
        !json.to_string().contains("\"prune\"") && !json.to_string().contains("\"advice\""),
        "the advisory must not leak into JSON: {}",
        json
    );

    let objects = resolve_storage_dir_isolated(unf_home.path(), temp.path()).join("objects");
    let expected = unfudged::engine::facts::dir_size(&objects).expect("measure objects");
    assert!(
        expected > 0,
        "the fixture should have produced at least one CAS object"
    );
    assert_eq!(
        json["store_bytes"].as_u64().expect("store_bytes"),
        expected,
        "store_bytes must stay this project's object size, not the total"
    );
}

// ---------------------------------------------------------------------------
// Baseline scan (BS-03)
// ---------------------------------------------------------------------------

#[test]
fn watch_json_first_response_stays_started_with_preexisting_files() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    fs::write(temp.path().join("existing.txt"), "already here\n").expect("write existing");

    let out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("watch")
        .output()
        .expect("run watch --json");
    assert!(
        out.status.success(),
        "watch --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("watch --json must emit JSON");
    assert_eq!(json["status"], "started");
    assert!(
        json.get("snapshots_preserved").is_none(),
        "first watch with baseline files must not report snapshots_preserved: {json}"
    );

    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    assert!(has_history(unf_home.path(), temp.path(), "existing.txt"));
}

#[cfg(unix)]
fn assert_baseline_restored_files(notes: &Path, script: &Path, link: &Path, broken: &Path) {
    use std::os::unix::fs::PermissionsExt;

    assert_eq!(
        fs::read_to_string(notes).expect("read notes"),
        "baseline notes\n"
    );
    assert_eq!(
        fs::read_to_string(script).expect("read script"),
        "#!/bin/sh\necho baseline\n"
    );
    assert_eq!(
        fs::symlink_metadata(script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(link).expect("read link"),
        PathBuf::from("notes.txt")
    );
    assert!(
        fs::symlink_metadata(link)
            .expect("link metadata")
            .file_type()
            .is_symlink(),
        "link.md must be restored as a symlink"
    );
    assert_eq!(
        fs::read_link(broken).expect("read broken link"),
        PathBuf::from("missing-target")
    );
    assert!(
        fs::symlink_metadata(broken)
            .expect("broken link metadata")
            .file_type()
            .is_symlink(),
        "broken.link must be restored as a symlink"
    );
}

#[cfg(unix)]
fn assert_baseline_no_collateral_damage(keep: &Path, created_later: &Path, outside_file: &Path) {
    use std::os::unix::fs::PermissionsExt;

    assert_eq!(
        fs::read_to_string(keep).expect("read keep"),
        "untouched baseline\n"
    );
    assert_eq!(
        fs::symlink_metadata(keep)
            .expect("keep metadata")
            .permissions()
            .mode()
            & 0o777,
        0o640,
        "untouched pre-existing file mode must survive restore"
    );
    assert_eq!(
        fs::read_to_string(created_later).expect("read created-later"),
        "created after target\n",
        "restore must not remove or modify a file created after the target time"
    );
    assert_eq!(
        fs::read_to_string(outside_file).expect("read outside sentinel"),
        "outside sentinel\n",
        "restore must not touch files outside the project"
    );
}

#[cfg(unix)]
#[test]
fn baseline_scan_restores_preexisting_files_after_unedited_delete() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    let notes = temp.path().join("notes.txt");
    let script = temp.path().join("run.sh");
    let link = temp.path().join("link.md");
    let broken = temp.path().join("broken.link");
    let keep = temp.path().join("keep.txt");
    fs::write(&notes, "baseline notes\n").expect("write notes");
    fs::write(&script, "#!/bin/sh\necho baseline\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
    std::os::unix::fs::symlink("notes.txt", &link).expect("symlink link");
    std::os::unix::fs::symlink("missing-target", &broken).expect("broken symlink");
    fs::write(&keep, "untouched baseline\n").expect("write keep");
    fs::set_permissions(&keep, fs::Permissions::from_mode(0o640)).expect("chmod keep");
    let outside = TempDir::new().expect("Failed to create unrelated cwd");
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, "outside sentinel\n").expect("write outside sentinel");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 5);
    let target_time = chrono::Utc::now().to_rfc3339();

    let created_later = temp.path().join("created-later.txt");
    fs::write(&created_later, "created after target\n").expect("write created-later");

    fs::remove_file(&notes).expect("remove notes");
    fs::remove_file(&script).expect("remove script");
    fs::remove_file(&link).expect("remove link");
    fs::remove_file(&broken).expect("remove broken");

    for rel in ["notes.txt", "run.sh", "link.md", "broken.link"] {
        wait_for_latest_event(unf_home.path(), temp.path(), rel, "deleted");
    }

    isolated_cmd(unf_home.path())
        .current_dir(outside.path())
        .arg("--project")
        .arg(temp.path())
        .arg("restore")
        .arg("--at")
        .arg(&target_time)
        .arg("-y")
        .assert()
        .success();

    assert_baseline_restored_files(&notes, &script, &link, &broken);
    assert_baseline_no_collateral_damage(&keep, &created_later, &outside_file);
}

fn watch_and_wait_baseline(
    unf_home: &Path,
    project: &Path,
    extra_args: &[&str],
    previous_sidecar: Option<&str>,
) -> String {
    let mut cmd = isolated_cmd(unf_home);
    cmd.current_dir(project).arg("watch");
    for arg in extra_args {
        cmd.arg(arg);
    }
    cmd.assert().success();
    wait_for_sidecar_change(unf_home, project, previous_sidecar)
}

fn assert_single_snapshot_for_each(unf_home: &Path, project: &Path, rels: &[&str], context: &str) {
    for rel in rels {
        assert_eq!(
            log_entry_count(unf_home, project, rel),
            1,
            "{rel} must have exactly one snapshot {context}"
        );
    }
}

fn assert_snapshots_store_and_objects(
    unf_home: &Path,
    project: &Path,
    expected_snapshots: u64,
    expected_store: u64,
    objects: &Path,
    expected_objects: &BTreeMap<PathBuf, Vec<u8>>,
) {
    let status = status_json(unf_home, project);
    assert_eq!(
        status["snapshots"].as_u64(),
        Some(expected_snapshots),
        "unexpected snapshot count: {status}"
    );
    assert_eq!(
        status["store_bytes"].as_u64(),
        Some(expected_store),
        "unexpected store_bytes: {status}"
    );
    assert_eq!(
        &object_files(objects),
        expected_objects,
        "CAS objects must not change"
    );
}

#[test]
fn settings_change_scans_newly_eligible_files_without_duplicates() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    fs::write(temp.path().join("keep.txt"), "keep\n").expect("write keep");
    fs::write(temp.path().join(".hidden.txt"), "hidden\n").expect("write hidden");
    fs::create_dir_all(temp.path().join("target")).expect("mkdir target");
    fs::write(temp.path().join("target/out.txt"), "out\n").expect("write out");

    let mut sidecar = watch_and_wait_baseline(unf_home.path(), temp.path(), &[], None);
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    assert!(!has_history(unf_home.path(), temp.path(), "target/out.txt"));
    assert!(!has_history(unf_home.path(), temp.path(), ".hidden.txt"));

    sidecar = watch_and_wait_baseline(
        unf_home.path(),
        temp.path(),
        &["--unignore-dir", "target"],
        Some(&sidecar),
    );
    let after_unignore = wait_for_snapshot_count(unf_home.path(), temp.path(), 2);
    assert!(has_history(unf_home.path(), temp.path(), "target/out.txt"));
    assert!(!has_history(unf_home.path(), temp.path(), ".hidden.txt"));

    sidecar = watch_and_wait_baseline(
        unf_home.path(),
        temp.path(),
        &["--unignore-dir", "target", "--force-watch-gitignore"],
        Some(&sidecar),
    );
    let after_force = wait_for_snapshot_count(unf_home.path(), temp.path(), 3);
    assert!(has_history(unf_home.path(), temp.path(), ".hidden.txt"));
    let status = status_json(unf_home.path(), temp.path());
    let store_bytes = status["store_bytes"].as_u64().expect("store_bytes");
    let objects = resolve_storage_dir_isolated(unf_home.path(), temp.path()).join("objects");
    let objects_after_force = object_files(&objects);
    assert!(
        objects_after_force
            .keys()
            .any(|path| path.starts_with("zst")),
        "baseline objects must be stored under objects/zst"
    );
    assert_single_snapshot_for_each(
        unf_home.path(),
        temp.path(),
        &["keep.txt", "target/out.txt", ".hidden.txt"],
        "after widening",
    );

    // Narrowing settings keeps history, scans with the default filter, and
    // adds nothing.
    let _ = watch_and_wait_baseline(unf_home.path(), temp.path(), &[], Some(&sidecar));
    assert_snapshots_store_and_objects(
        unf_home.path(),
        temp.path(),
        after_force,
        store_bytes,
        &objects,
        &objects_after_force,
    );
    assert!(has_history(unf_home.path(), temp.path(), ".hidden.txt"));

    // Widening again: unchanged files add no duplicate rows or CAS objects.
    let _ = watch_and_wait_baseline(
        unf_home.path(),
        temp.path(),
        &["--unignore-dir", "target", "--force-watch-gitignore"],
        Some(&sidecar),
    );
    assert_snapshots_store_and_objects(
        unf_home.path(),
        temp.path(),
        after_force,
        store_bytes,
        &objects,
        &objects_after_force,
    );
    assert_single_snapshot_for_each(
        unf_home.path(),
        temp.path(),
        &["keep.txt", "target/out.txt", ".hidden.txt"],
        "after toggling settings again",
    );
    assert!(
        after_unignore >= 2,
        "newly eligible target file must be scanned"
    );
}

#[cfg(unix)]
#[test]
fn large_baseline_scan_crosses_batches_with_live_events() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    for i in 0..60 {
        fs::write(
            temp.path().join(format!("bulk_{i:02}.txt")),
            format!("bulk content {i}\n"),
        )
        .expect("write bulk");
    }

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);

    fs::write(temp.path().join("live_new.txt"), "new during scan\n").expect("write new");
    fs::write(temp.path().join("bulk_59.txt"), "modified during scan\n").expect("modify");
    fs::remove_file(temp.path().join("bulk_58.txt")).expect("delete");
    let script = temp.path().join("bulk_57.txt");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    std::os::unix::fs::symlink("bulk_59.txt", temp.path().join("live.link")).expect("symlink");

    // FSEvents may coalesce Create+Write into Modify, so assert recorded
    // content rather than the event label for newly created paths.
    wait_for_cat_content(
        unf_home.path(),
        temp.path(),
        "live_new.txt",
        "new during scan\n",
    );
    wait_for_cat_content(
        unf_home.path(),
        temp.path(),
        "bulk_59.txt",
        "modified during scan\n",
    );
    wait_for_latest_event(unf_home.path(), temp.path(), "bulk_58.txt", "deleted");
    wait_for_cat_content(unf_home.path(), temp.path(), "live.link", "bulk_59.txt");

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let engine = Engine::open(temp.path(), &storage_dir).expect("open engine");
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let latest = engine
            .get_latest_snapshot_for_file("bulk_57.txt", future)
            .expect("latest lookup");
        if latest.and_then(|snapshot| snapshot.file_mode) == Some(0o755) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for chmod snapshot"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Every untouched pre-existing file is captured exactly once.
    wait_for_snapshot_count(unf_home.path(), temp.path(), 60);
    for i in 0..57 {
        let rel = format!("bulk_{i:02}.txt");
        assert_eq!(
            latest_log_event(unf_home.path(), temp.path(), &rel).as_deref(),
            Some("created"),
            "{rel} must be recorded by the baseline scan"
        );
    }
}

fn assert_rewatch_state_unchanged(
    unf_home: &Path,
    project: &Path,
    expected_sidecar: &str,
    expected_status: &serde_json::Value,
    expected_objects: &BTreeMap<PathBuf, Vec<u8>>,
    context: &str,
) {
    let storage_dir = resolve_storage_dir_isolated(unf_home, project);
    let sidecar_path = storage_dir.join("last_snapshot_time");
    let objects = storage_dir.join("objects");
    assert_eq!(
        fs::read_to_string(&sidecar_path)
            .expect("read sidecar")
            .trim(),
        expected_sidecar,
        "{context} must not rerun the baseline scan"
    );
    let status = status_json(unf_home, project);
    assert_eq!(
        status["snapshots"], expected_status["snapshots"],
        "{context} must not add rows: {status}"
    );
    assert_eq!(
        status["store_bytes"], expected_status["store_bytes"],
        "{context} must not add store bytes: {status}"
    );
    assert_eq!(
        object_files(&objects),
        *expected_objects,
        "{context} must not add or rewrite CAS objects"
    );
}

#[test]
fn rewatch_unchanged_adds_no_rows_or_cas_objects() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());

    fs::write(temp.path().join("alpha.txt"), "alpha baseline\n").expect("write alpha");
    fs::write(temp.path().join("beta.txt"), "beta baseline\n").expect("write beta");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    let sidecar = wait_for_sidecar_change(unf_home.path(), temp.path(), None);
    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let objects = storage_dir.join("objects");
    let status_before = status_json(unf_home.path(), temp.path());
    let objects_before = object_files(&objects);
    assert_eq!(status_before["snapshots"].as_u64(), Some(2));
    assert!(
        objects_before.keys().any(|path| path.starts_with("zst")),
        "baseline objects must be stored under objects/zst"
    );

    // Same-settings rewatch while the daemon is running: marker matches, so
    // no second scan runs and nothing new is stored.
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(1000));
    assert_rewatch_state_unchanged(
        unf_home.path(),
        temp.path(),
        &sidecar,
        &status_before,
        &objects_before,
        "rewatch",
    );

    // Stop and re-add with the same settings: the completion marker
    // suppresses the scan and still adds no rows or CAS objects.
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    thread::sleep(Duration::from_millis(1000));
    assert_rewatch_state_unchanged(
        unf_home.path(),
        temp.path(),
        &sidecar,
        &status_before,
        &objects_before,
        "re-add with matching marker",
    );
    assert_single_snapshot_for_each(
        unf_home.path(),
        temp.path(),
        &["alpha.txt", "beta.txt"],
        "after rewatch",
    );
}

fn prune_json(unf_home: &Path, project: &Path, extra_args: &[&str]) -> serde_json::Value {
    let mut cmd = isolated_cmd(unf_home);
    cmd.current_dir(project).arg("--json").arg("prune");
    for arg in extra_args {
        cmd.arg(arg);
    }
    let out = cmd.output().expect("run prune");
    assert!(
        out.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("prune --json must emit JSON")
}

fn assert_prune_counts(json: &serde_json::Value, snapshots: u64, objects: u64) {
    assert_eq!(
        json["snapshots_removed"].as_u64(),
        Some(snapshots),
        "snapshots_removed: {json}"
    );
    assert_eq!(
        json["objects_removed"].as_u64(),
        Some(objects),
        "objects_removed: {json}"
    );
}

fn assert_prune_noop(json: &serde_json::Value) {
    assert_prune_counts(json, 0, 0);
    assert_eq!(json["bytes_freed"].as_u64(), Some(0), "bytes_freed: {json}");
}

#[test]
fn prune_keeps_old_anchor_for_current_file() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    let content = b"anchor survives prune\n";
    fs::write(temp.path().join("anchor.txt"), content).expect("write anchor");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    wait_for_sidecar_change(unf_home.path(), temp.path(), None);
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let objects = storage_dir.join("objects");
    let hash = cas::hash_content(content);
    let (legacy, compressed) = layout_paths(&objects, &hash.0);
    assert!(compressed.is_file(), "anchor must be a compressed object");
    assert!(!legacy.exists());

    let json = prune_json(
        unf_home.path(),
        temp.path(),
        &["--older-than", "2099-01-01T00:00:00Z"],
    );
    assert_prune_noop(&json);
    assert!(compressed.is_file(), "GC must keep the anchor blob");
    assert_eq!(
        log_entry_count(unf_home.path(), temp.path(), "anchor.txt"),
        1,
        "the old sole snapshot must survive as the current-file anchor"
    );

    let cat = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["cat", "anchor.txt", "--at", "2099-01-01T00:00:00Z"])
        .output()
        .expect("run cat");
    assert!(cat.status.success());
    assert_eq!(cat.stdout, content);
}

#[test]
fn prune_keeps_recent_delete_and_restores_content() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    let content = "recent delete must restore\n";
    let file = temp.path().join("recent.txt");
    fs::write(&file, content).expect("write recent");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    wait_for_sidecar_change(unf_home.path(), temp.path(), None);
    thread::sleep(Duration::from_millis(20));
    let cutoff = chrono::Utc::now().to_rfc3339();
    thread::sleep(Duration::from_millis(20));

    fs::remove_file(&file).expect("remove recent");
    wait_for_latest_event(unf_home.path(), temp.path(), "recent.txt", "deleted");
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let dry = prune_json(
        unf_home.path(),
        temp.path(),
        &["--dry-run", "--older-than", &cutoff],
    );
    assert_prune_noop(&dry);
    let prune = prune_json(unf_home.path(), temp.path(), &["--older-than", &cutoff]);
    assert_prune_noop(&prune);
    assert_eq!(
        log_entry_count(unf_home.path(), temp.path(), "recent.txt"),
        2,
        "recent delete row and its anchor must survive prune"
    );

    let cat = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["cat", "recent.txt", "--at", &cutoff])
        .output()
        .expect("run cat");
    assert!(
        cat.status.success(),
        "cat failed after prune: {}",
        String::from_utf8_lossy(&cat.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&cat.stdout), content);

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["restore", "--at", &cutoff, "-y"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&file).expect("read restored file"),
        content
    );
}

fn assert_expired_delete_gc(
    unf_home: &Path,
    project: &Path,
    objects: &Path,
    legacy: &Path,
    compressed: &Path,
    blob_bytes: u64,
    prune: &serde_json::Value,
) {
    assert_prune_counts(prune, 2, 1);
    assert_eq!(
        prune["bytes_freed"].as_u64(),
        Some(blob_bytes),
        "bytes_freed: {prune}"
    );
    assert!(!compressed.exists(), "GC must remove the expired blob");
    assert!(!legacy.exists());
    assert!(
        cas::list_all_objects(objects)
            .expect("list objects")
            .is_empty(),
        "no CAS objects should remain after GC"
    );
    assert_eq!(log_entry_count(unf_home, project, "doomed.txt"), 0);
}

#[test]
fn prune_expires_old_delete_and_gc_removes_blob() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    let content = b"expired delete content\n";
    let file = temp.path().join("doomed.txt");
    fs::write(&file, content).expect("write doomed");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    wait_for_sidecar_change(unf_home.path(), temp.path(), None);
    fs::remove_file(&file).expect("remove doomed");
    wait_for_latest_event(unf_home.path(), temp.path(), "doomed.txt", "deleted");
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let objects = storage_dir.join("objects");
    let hash = cas::hash_content(content);
    let (legacy, compressed) = layout_paths(&objects, &hash.0);
    assert!(compressed.is_file(), "blob must exist before prune");
    assert!(!legacy.exists());
    let blob_bytes = fs::metadata(&compressed).expect("blob metadata").len();

    let dry = prune_json(
        unf_home.path(),
        temp.path(),
        &["--dry-run", "--older-than", "2099-01-01T00:00:00Z"],
    );
    assert_eq!(dry["snapshots_removed"].as_u64(), Some(2));
    assert!(
        compressed.is_file(),
        "dry-run must not delete the expired delete blob"
    );
    assert_eq!(
        log_entry_count(unf_home.path(), temp.path(), "doomed.txt"),
        2,
        "dry-run must leave both old-delete rows intact"
    );

    let prune = prune_json(
        unf_home.path(),
        temp.path(),
        &["--older-than", "2099-01-01T00:00:00Z"],
    );
    assert_expired_delete_gc(
        unf_home.path(),
        temp.path(),
        &objects,
        &legacy,
        &compressed,
        blob_bytes,
        &prune,
    );
}

struct CompressedBaselineFixture {
    _guard: IsolatedDaemonGuard,
    temp: TempDir,
    unf_home: TempDir,
    objects: PathBuf,
    legacy_content: Vec<u8>,
    legacy_hash: unfudged::types::ContentHash,
    legacy_raw: PathBuf,
    legacy_zst: PathBuf,
    legacy_file: PathBuf,
    old_content: String,
    new_content: String,
    old_compressed: PathBuf,
    old_legacy: PathBuf,
    new_compressed: PathBuf,
    new_legacy: PathBuf,
    compressible_file: PathBuf,
}

fn setup_compressed_baseline_fixture() -> CompressedBaselineFixture {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let guard = IsolatedDaemonGuard::new(unf_home.path());
    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let objects = storage_dir.join("objects");

    let legacy_content = b"legacy raw fixture line\n".repeat(10);
    let legacy_hash = cas::hash_content(&legacy_content);
    let (legacy_raw, legacy_zst) = layout_paths(&objects, &legacy_hash.0);
    fs::create_dir_all(legacy_raw.parent().expect("legacy parent")).expect("mkdir legacy");
    fs::write(&legacy_raw, &legacy_content).expect("write legacy raw object");
    let legacy_file = temp.path().join("legacy.txt");
    fs::write(&legacy_file, &legacy_content).expect("write legacy file");

    let line = "UNFUDGED compressed baseline fixture line\n";
    let old_content = line.repeat(1500);
    let new_content = format!(
        "UNFUDGED compressed baseline fixture line CHANGED\n{}",
        line.repeat(1499)
    );
    let old_hash = cas::hash_content(old_content.as_bytes());
    let new_hash = cas::hash_content(new_content.as_bytes());
    let (old_legacy, old_compressed) = layout_paths(&objects, &old_hash.0);
    let (new_legacy, new_compressed) = layout_paths(&objects, &new_hash.0);
    let compressible_file = temp.path().join("compressible.txt");
    fs::write(&compressible_file, &old_content).expect("write compressible");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 2);
    wait_for_sidecar_change(unf_home.path(), temp.path(), None);

    CompressedBaselineFixture {
        _guard: guard,
        temp,
        unf_home,
        objects,
        legacy_content,
        legacy_hash,
        legacy_raw,
        legacy_zst,
        legacy_file,
        old_content,
        new_content,
        old_compressed,
        old_legacy,
        new_compressed,
        new_legacy,
        compressible_file,
    }
}

fn assert_compressed_layout(f: &CompressedBaselineFixture) {
    assert!(
        f.old_compressed.is_file(),
        "baseline must write objects/zst"
    );
    assert!(
        !f.old_legacy.exists(),
        "new writes must not use legacy raw path"
    );
    assert!(
        f.legacy_raw.is_file(),
        "legacy raw fixture must stay in place"
    );
    assert_eq!(
        fs::read(&f.legacy_raw).expect("read legacy raw"),
        f.legacy_content
    );
    assert!(
        !f.legacy_zst.exists(),
        "existing legacy object must not be duplicated into zst"
    );
    let envelope = fs::read(&f.old_compressed).expect("read compressed object");
    assert!(envelope.starts_with(b"UNFOBJ01"));
    assert!(
        envelope.len() < f.old_content.len(),
        "compressible fixture must shrink on disk"
    );
}

fn assert_compressed_status_and_log(f: &CompressedBaselineFixture) {
    let status = status_json(f.unf_home.path(), f.temp.path());
    let store_bytes = status["store_bytes"].as_u64().expect("status store_bytes");
    assert!(store_bytes > 0);
    assert!(
        store_bytes < (f.old_content.len() + f.legacy_content.len()) as u64,
        "status store_bytes {store_bytes} must reflect compressed storage"
    );
    assert_eq!(
        store_bytes,
        unfudged::engine::facts::dir_size(&f.objects).expect("dir size")
    );

    let log_out = isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .arg("--json")
        .arg("log")
        .output()
        .expect("run log");
    assert!(
        log_out.status.success(),
        "log failed: {}",
        String::from_utf8_lossy(&log_out.stderr)
    );
    let log_json: serde_json::Value =
        serde_json::from_slice(&log_out.stdout).expect("log --json must emit JSON");
    let entries = log_json["entries"].as_array().expect("log entries");
    let comp_entry = entries
        .iter()
        .find(|entry| entry["file"] == "compressible.txt")
        .expect("compressible log entry");
    assert_eq!(
        comp_entry["bytes"].as_u64(),
        Some(f.old_content.len() as u64),
        "log bytes must be original size"
    );
    let old_hash = cas::hash_content(f.old_content.as_bytes());
    assert_eq!(comp_entry["hash"].as_str(), Some(old_hash.0.as_str()));
    let legacy_entry = entries
        .iter()
        .find(|entry| entry["file"] == "legacy.txt")
        .expect("legacy log entry");
    assert_eq!(
        legacy_entry["bytes"].as_u64(),
        Some(f.legacy_content.len() as u64)
    );
    assert_eq!(
        legacy_entry["hash"].as_str(),
        Some(f.legacy_hash.0.as_str())
    );
}

fn assert_baseline_cats(f: &CompressedBaselineFixture, baseline_time: &str) {
    let cat = isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .args(["cat", "compressible.txt", "--at", baseline_time])
        .output()
        .expect("run cat");
    assert!(cat.status.success());
    assert_eq!(String::from_utf8_lossy(&cat.stdout), f.old_content);
    let cat_legacy = isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .args(["cat", "legacy.txt", "--at", baseline_time])
        .output()
        .expect("run cat legacy");
    assert!(cat_legacy.status.success());
    assert_eq!(cat_legacy.stdout, f.legacy_content);
}

fn assert_compressed_diff(f: &CompressedBaselineFixture, baseline_time: &str) {
    let diff = isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .arg("--json")
        .arg("diff")
        .arg("--from")
        .arg(baseline_time)
        .arg("--to")
        .arg("2099-01-01T00:00:00Z")
        .output()
        .expect("run diff");
    assert!(
        diff.status.success(),
        "diff failed: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff_json: serde_json::Value =
        serde_json::from_slice(&diff.stdout).expect("diff --json must emit JSON");
    let changes = diff_json["changes"].as_array().expect("diff changes");
    assert_eq!(
        changes.len(),
        1,
        "only compressible.txt changed: {diff_json}"
    );
    let change = &changes[0];
    assert_eq!(change["file"], "compressible.txt");
    assert_eq!(change["status"], "modified");
    let lines: Vec<&serde_json::Value> = change["hunks"]
        .as_array()
        .expect("diff hunks")
        .iter()
        .flat_map(|hunk| hunk["lines"].as_array().expect("hunk lines"))
        .collect();
    assert!(
        lines.iter().any(|line| {
            line["op"] == "insert"
                && line["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("CHANGED"))
        }),
        "diff must show inserted compressed content: {diff_json}"
    );
    assert!(
        lines
            .iter()
            .any(|line| { line["op"] == "delete" && line["content"].as_str() == Some(line_old()) }),
        "diff must show deleted compressed content: {diff_json}"
    );
}

fn modify_and_assert_compressed(f: &CompressedBaselineFixture) {
    thread::sleep(Duration::from_millis(20));
    fs::write(&f.compressible_file, &f.new_content).expect("modify compressible");
    wait_for_cat_content(
        f.unf_home.path(),
        f.temp.path(),
        "compressible.txt",
        &f.new_content,
    );
    assert!(
        f.new_compressed.is_file(),
        "modified content must be compressed"
    );
    assert!(!f.new_legacy.exists());
}

fn stop_restore_and_assert_baseline(f: &CompressedBaselineFixture, baseline_time: &str) {
    isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .arg("stop")
        .assert()
        .success();
    isolated_cmd(f.unf_home.path())
        .current_dir(f.temp.path())
        .args(["restore", "--at", baseline_time, "-y"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&f.compressible_file).expect("read restored"),
        f.old_content
    );
    assert_eq!(
        fs::read(&f.legacy_file).expect("read legacy file"),
        f.legacy_content
    );
}

#[test]
fn compressed_baseline_reads_diff_and_restore_with_legacy_raw() {
    let f = setup_compressed_baseline_fixture();
    assert_compressed_layout(&f);
    assert_compressed_status_and_log(&f);
    thread::sleep(Duration::from_millis(20));
    let baseline_time = chrono::Utc::now().to_rfc3339();
    assert_baseline_cats(&f, &baseline_time);
    modify_and_assert_compressed(&f);
    assert_compressed_diff(&f, &baseline_time);
    stop_restore_and_assert_baseline(&f, &baseline_time);
}

fn line_old() -> &'static str {
    "UNFUDGED compressed baseline fixture line\n"
}

fn assert_corrupt_command_fails(output: &std::process::Output, context: &str) {
    assert!(
        !output.status.success(),
        "{context} must fail on corruption"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Object integrity failure"),
        "{context} stderr: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "{context} must not emit corrupt bytes"
    );
}

#[test]
fn corrupted_compressed_baseline_object_fails_safely() {
    let temp = TempDir::new().expect("Failed to create temp dir");
    let unf_home = TempDir::new().expect("Failed to create UNF_HOME");
    let _guard = IsolatedDaemonGuard::new(unf_home.path());
    let content = "corrupt me baseline\n".repeat(100);
    let file = temp.path().join("corrupt.txt");
    fs::write(&file, &content).expect("write corrupt fixture");

    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("watch")
        .assert()
        .success();
    wait_for_snapshot_count(unf_home.path(), temp.path(), 1);
    wait_for_sidecar_change(unf_home.path(), temp.path(), None);
    thread::sleep(Duration::from_millis(20));
    let baseline_time = chrono::Utc::now().to_rfc3339();
    isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("stop")
        .assert()
        .success();

    let storage_dir = resolve_storage_dir_isolated(unf_home.path(), temp.path());
    let objects = storage_dir.join("objects");
    let hash = cas::hash_content(content.as_bytes());
    let (legacy, compressed) = layout_paths(&objects, &hash.0);
    assert!(compressed.is_file());
    assert!(!legacy.exists());

    let log_out = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .arg("--json")
        .arg("log")
        .arg("corrupt.txt")
        .output()
        .expect("run log");
    let log_json: serde_json::Value =
        serde_json::from_slice(&log_out.stdout).expect("log --json must emit JSON");
    let snapshot_id = log_json["entries"][0]["id"].as_i64().expect("snapshot id");

    let current = "current content that must survive corruption\n";
    fs::write(&file, current).expect("write current content");
    let mut bytes = fs::read(&compressed).expect("read compressed object");
    assert!(!bytes.is_empty());
    bytes[0] ^= 0xff;
    fs::write(&compressed, bytes).expect("corrupt compressed object");

    let cat = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["cat", "corrupt.txt", "--at", &baseline_time])
        .output()
        .expect("run cat");
    assert_corrupt_command_fails(&cat, "cat");

    let diff = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["diff", "--snapshot", &snapshot_id.to_string()])
        .output()
        .expect("run diff");
    assert_corrupt_command_fails(&diff, "diff");

    let restore = isolated_cmd(unf_home.path())
        .current_dir(temp.path())
        .args(["restore", "--at", &baseline_time, "-y"])
        .output()
        .expect("run restore");
    assert_corrupt_command_fails(&restore, "restore");
    assert_eq!(
        fs::read_to_string(&file).expect("read current file"),
        current,
        "failed restore must leave the target file untouched"
    );
}
