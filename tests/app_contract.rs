//! BS-08: frozen Mac app CLI compatibility contract.
//!
//! Invokes the real `unf` binary the same way `app/src/commands/unf.rs` does:
//! project commands run in the project directory with `--json` appended last;
//! global commands run outside project context with `--json` appended last and
//! NDJSON last-line parsing for `config --move-storage`.
//!
//! The fixture is an isolated temp project/UNF_HOME with pre-existing files
//! before the first watch (baseline scan active), a seeded legacy raw CAS
//! object, and newly written compressed CAS objects.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use unfudged::engine::{cas, facts};

mod common;
use common::{isolated_cmd, resolve_storage_dir_isolated, IsolatedDaemonGuard};

const LEGACY_CONTENT: &str = "legacy raw line one\nlegacy raw line two\nlegacy raw line three\n";
const COMPRESSED_LINE: &str = "UNFUDGED baseline fixture repeated line for zstd compression\n";

const WATCH_ALLOWED_FIELDS: &[&str] = &[
    "status",
    "snapshots_preserved",
    "auto_restart",
    "force_watch_gitignore",
    "unignored_dirs",
    "excluded_dirs_present",
];

const STATUS_ALLOWED_FIELDS: &[&str] = &[
    "recording",
    "since",
    "snapshots",
    "files_tracked",
    "store_bytes",
    "newest",
    "reason",
    "status_mode",
    "auto_restart",
    "force_watch_gitignore",
    "excluded_dirs_present",
    "unignored_dirs",
];

const LIST_PROJECT_ALLOWED_FIELDS: &[&str] = &[
    "path",
    "status",
    "snapshots",
    "store_bytes",
    "tracked_files",
    "recording_since",
    "last_activity",
    "force_watch_gitignore",
    "unignored_dirs",
];

const LOG_ENTRY_FIELDS: &[(&str, Kind)] = &[
    ("id", Kind::Num),
    ("file", Kind::Str),
    ("event", Kind::Str),
    ("bytes", Kind::Num),
    ("size_human", Kind::Str),
    ("timestamp", Kind::Str),
    ("hash", Kind::Str),
    ("lines", Kind::Num),
    ("lines_added", Kind::Num),
    ("lines_removed", Kind::Num),
];

const MOVE_EVENTS: &[&str] = &[
    "started",
    "daemon_stopped",
    "project_start",
    "project_done",
    "config_swapped",
    "verified",
    "daemon_restarted",
    "done",
    "error",
];

#[derive(Clone, Copy, Debug)]
enum Kind {
    Str,
    Num,
    Bool,
    Array,
    Object,
    NullableStr,
}

struct Fixture {
    // Keep the guard before the TempDir so cleanup kills daemons first.
    _guard: IsolatedDaemonGuard,
    root: TempDir,
    project: PathBuf,
    unf_home: PathBuf,
    moved_storage: PathBuf,
    objects: PathBuf,
    canonical_project: String,
    legacy_hash: String,
    compressed_hash: String,
    compressed_content: String,
    legacy_object: PathBuf,
    legacy_compressed_path: PathBuf,
    compressed_object: PathBuf,
    compressed_legacy_path: PathBuf,
}

struct BaselineSummary {
    snapshot_count: u64,
    store_bytes: u64,
    tracked_files: u64,
}

struct LogRefs {
    legacy_id: i64,
    legacy_timestamp: String,
    compressed_id: i64,
    compressed_timestamp: String,
}

fn compressed_fixture() -> String {
    COMPRESSED_LINE.repeat(300)
}

fn setup_fixture() -> Fixture {
    let root = TempDir::new().expect("root tempdir");
    let project = root.path().join("project");
    let unf_home = root.path().join("unf-home");
    let moved_storage = root.path().join("moved-storage");
    fs::create_dir_all(&project).expect("create project dir");
    let guard = IsolatedDaemonGuard::new(&unf_home);

    let legacy_content = LEGACY_CONTENT.as_bytes();
    let legacy_hash = cas::hash_content(legacy_content);
    let compressed_content = compressed_fixture();
    let compressed_hash = cas::hash_content(compressed_content.as_bytes());

    // Seed a legacy raw CAS object before watch; no DB row exists yet, so the
    // baseline scan will create the snapshot and reuse this raw object without
    // duplicating it into objects/zst.
    let storage_dir = resolve_storage_dir_isolated(&unf_home, &project);
    let objects = storage_dir.join("objects");
    let legacy_object = objects.join(&legacy_hash.0[..2]).join(&legacy_hash.0[2..]);
    fs::create_dir_all(legacy_object.parent().expect("legacy parent")).expect("mkdir legacy");
    fs::write(&legacy_object, legacy_content).expect("write legacy raw object");

    // Pre-existing baseline files: both must be captured by the first watch.
    fs::write(project.join("legacy.txt"), legacy_content).expect("write legacy file");
    fs::write(
        project.join("compressed.txt"),
        compressed_content.as_bytes(),
    )
    .expect("write compressed file");

    let canonical_project = project.canonicalize().expect("canonicalize project");
    let canonical_project = canonical_project.display().to_string();
    let legacy_compressed_path = objects
        .join("zst")
        .join(&legacy_hash.0[..2])
        .join(&legacy_hash.0[2..]);
    let compressed_object = objects
        .join("zst")
        .join(&compressed_hash.0[..2])
        .join(&compressed_hash.0[2..]);
    let compressed_legacy_path = objects
        .join(&compressed_hash.0[..2])
        .join(&compressed_hash.0[2..]);

    Fixture {
        _guard: guard,
        root,
        project,
        unf_home,
        moved_storage,
        objects,
        canonical_project,
        legacy_hash: legacy_hash.0,
        compressed_hash: compressed_hash.0,
        compressed_content,
        legacy_object,
        legacy_compressed_path,
        compressed_object,
        compressed_legacy_path,
    }
}

fn run_cli(unf_home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = isolated_cmd(unf_home);
    cmd.current_dir(cwd);
    for arg in args {
        cmd.arg(arg);
    }
    // The app always appends `--json` after the command arguments.
    cmd.arg("--json");
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to run unf {args:?}: {e}"));
    assert!(
        out.status.success(),
        "unf {args:?} --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn run_project_json(fixture: &Fixture, args: &[&str], ctx: &str) -> Value {
    let out = run_cli(&fixture.unf_home, &fixture.project, args);
    parse_stdout_json(&out.stdout, ctx)
}

fn run_global_json(fixture: &Fixture, args: &[&str], ctx: &str) -> Value {
    let out = run_cli(&fixture.unf_home, fixture.root.path(), args);
    parse_stdout_json(&out.stdout, ctx)
}

fn parse_stdout_json(stdout: &[u8], ctx: &str) -> Value {
    serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "{ctx}: stdout is not valid JSON ({e}): {}",
            String::from_utf8_lossy(stdout)
        )
    })
}

fn kind_ok(value: &Value, kind: Kind) -> bool {
    match kind {
        Kind::Str => value.is_string(),
        Kind::Num => value.is_number(),
        Kind::Bool => value.is_boolean(),
        Kind::Array => value.is_array(),
        Kind::Object => value.is_object(),
        Kind::NullableStr => value.is_null() || value.is_string(),
    }
}

fn require_field<'a>(value: &'a Value, key: &str, kind: Kind, ctx: &str) -> &'a Value {
    let map = value
        .as_object()
        .unwrap_or_else(|| panic!("{ctx}: expected JSON object, got {value}"));
    let field = map
        .get(key)
        .unwrap_or_else(|| panic!("{ctx}: missing required field `{key}`: {value}"));
    assert!(
        kind_ok(field, kind),
        "{ctx}.{key}: expected {kind:?}, got {field}: {value}"
    );
    field
}

fn require_fields(value: &Value, fields: &[(&str, Kind)], ctx: &str) {
    for (key, kind) in fields {
        require_field(value, key, *kind, ctx);
    }
}

fn assert_allowed_fields(value: &Value, allowed: &[&str], ctx: &str) {
    let map = value
        .as_object()
        .unwrap_or_else(|| panic!("{ctx}: expected JSON object, got {value}"));
    for key in map.keys() {
        assert!(
            allowed.contains(&key.as_str()),
            "{ctx}: unexpected new/changed field `{key}`: {value}"
        );
    }
}

fn expect_string_array(value: &Value, ctx: &str) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{ctx}: expected array, got {value}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("{ctx}: expected string array item, got {item}"))
                .to_string()
        })
        .collect()
}

fn wait_for_snapshots(fixture: &Fixture, min: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let json = run_project_json(fixture, &["status"], "status --json");
        if json["snapshots"].as_u64().unwrap_or(0) >= min {
            return json;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {min} snapshots; last status: {json}");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn assert_watch_shape(json: &Value, expected_status: &str) {
    assert_allowed_fields(json, WATCH_ALLOWED_FIELDS, "watch --json");
    require_fields(
        json,
        &[
            ("status", Kind::Str),
            ("auto_restart", Kind::Bool),
            ("force_watch_gitignore", Kind::Bool),
            ("unignored_dirs", Kind::Array),
            ("excluded_dirs_present", Kind::Array),
        ],
        "watch --json",
    );
    assert_eq!(json["status"].as_str(), Some(expected_status));
    assert_eq!(json["force_watch_gitignore"].as_bool(), Some(false));
    assert!(expect_string_array(&json["unignored_dirs"], "watch.unignored_dirs").is_empty());
    assert!(expect_string_array(
        &json["excluded_dirs_present"],
        "watch.excluded_dirs_present"
    )
    .is_empty());
}

fn assert_active_status_shape(json: &Value) {
    assert_allowed_fields(json, STATUS_ALLOWED_FIELDS, "status --json");
    require_fields(
        json,
        &[
            ("recording", Kind::Bool),
            ("since", Kind::Str),
            ("snapshots", Kind::Num),
            ("files_tracked", Kind::Num),
            ("store_bytes", Kind::Num),
            ("newest", Kind::Str),
            ("status_mode", Kind::Num),
            ("auto_restart", Kind::Bool),
            ("force_watch_gitignore", Kind::Bool),
            ("excluded_dirs_present", Kind::Array),
            ("unignored_dirs", Kind::Array),
        ],
        "status --json",
    );
    assert_eq!(json["recording"].as_bool(), Some(true));
    assert_eq!(json["status_mode"].as_u64(), Some(2));
    assert!(json["store_bytes"].as_u64().expect("store_bytes") > 0);
    assert!(expect_string_array(&json["unignored_dirs"], "status.unignored_dirs").is_empty());
}

fn assert_never_watched_status_shape(json: &Value) {
    assert_allowed_fields(json, STATUS_ALLOWED_FIELDS, "global status --json");
    require_fields(
        json,
        &[
            ("recording", Kind::Bool),
            ("reason", Kind::Str),
            ("status_mode", Kind::Num),
            ("auto_restart", Kind::Bool),
            ("force_watch_gitignore", Kind::Bool),
            ("excluded_dirs_present", Kind::Array),
            ("unignored_dirs", Kind::Array),
        ],
        "global status --json",
    );
    assert_eq!(json["recording"].as_bool(), Some(false));
    assert_eq!(json["reason"].as_str(), Some("never_watched"));
    assert_eq!(json["status_mode"].as_u64(), Some(0));
}

fn assert_project_list_entry_shape(entry: &Value) {
    assert_allowed_fields(entry, LIST_PROJECT_ALLOWED_FIELDS, "list project entry");
    require_fields(
        entry,
        &[
            ("path", Kind::Str),
            ("status", Kind::Str),
            ("snapshots", Kind::Num),
            ("store_bytes", Kind::Num),
            ("tracked_files", Kind::Num),
            ("recording_since", Kind::Str),
            ("last_activity", Kind::Str),
            ("force_watch_gitignore", Kind::Bool),
            ("unignored_dirs", Kind::Array),
        ],
        "list project entry",
    );
}

fn validate_log_entry(entry: &Value, ctx: &str) {
    require_fields(entry, LOG_ENTRY_FIELDS, ctx);
    let event = entry["event"].as_str().expect("event string");
    assert!(
        matches!(event, "created" | "modified" | "deleted"),
        "{ctx}: invalid event `{event}`: {entry}"
    );
    let timestamp = entry["timestamp"].as_str().expect("timestamp string");
    assert!(
        chrono::DateTime::parse_from_rfc3339(timestamp).is_ok(),
        "{ctx}: timestamp is not RFC 3339: {timestamp}"
    );
    let hash = entry["hash"].as_str().expect("hash string");
    assert_eq!(hash.len(), 64, "{ctx}: hash should be a BLAKE3 hex digest");
}

fn validate_paginated_log<'a>(json: &'a Value, ctx: &str) -> &'a [Value] {
    require_fields(
        json,
        &[("entries", Kind::Array), ("next_cursor", Kind::NullableStr)],
        ctx,
    );
    let entries = json["entries"].as_array().expect("entries array");
    for (idx, entry) in entries.iter().enumerate() {
        validate_log_entry(entry, &format!("{ctx}.entries[{idx}]"));
    }
    entries
}

fn find_entry<'a>(entries: &'a [Value], file: &str, ctx: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| entry["file"].as_str() == Some(file))
        .unwrap_or_else(|| panic!("{ctx}: missing entry for {file}: {entries:?}"))
}

fn find_global_entry<'a>(entries: &'a [Value], project: &str, file: &str, ctx: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| {
            entry["project"].as_str() == Some(project) && entry["file"].as_str() == Some(file)
        })
        .unwrap_or_else(|| panic!("{ctx}: missing entry for {file}: {entries:?}"))
}

fn find_grouped_file<'a>(files: &'a [Value], file: &str, ctx: &str) -> &'a Value {
    files
        .iter()
        .find(|entry| entry["path"].as_str() == Some(file))
        .unwrap_or_else(|| panic!("{ctx}: missing grouped file {file}: {files:?}"))
}

fn assert_log_entry_matches(
    entry: &Value,
    file: &str,
    content_bytes: u64,
    content_hash: &str,
    lines: u64,
    ctx: &str,
) {
    assert_eq!(entry["file"].as_str(), Some(file), "{ctx}");
    assert_eq!(entry["event"].as_str(), Some("created"), "{ctx}");
    assert_eq!(
        entry["bytes"].as_u64(),
        Some(content_bytes),
        "{ctx}: bytes must stay original uncompressed size"
    );
    assert_eq!(
        entry["hash"].as_str(),
        Some(content_hash),
        "{ctx}: hash must stay original content hash"
    );
    assert_eq!(entry["lines"].as_u64(), Some(lines), "{ctx}");
    assert_eq!(entry["lines_added"].as_u64(), Some(lines), "{ctx}");
    assert_eq!(entry["lines_removed"].as_u64(), Some(0), "{ctx}");
}

fn validate_grouped_file(file: &Value, ctx: &str) {
    require_fields(
        file,
        &[
            ("path", Kind::Str),
            ("change_count", Kind::Num),
            ("entries", Kind::Array),
        ],
        ctx,
    );
    let entries = file["entries"].as_array().expect("entries array");
    assert!(!entries.is_empty(), "{ctx}: entries should not be empty");
    assert_eq!(
        file["change_count"].as_u64(),
        Some(entries.len() as u64),
        "{ctx}: change_count must equal entries length"
    );
    for (idx, entry) in entries.iter().enumerate() {
        validate_log_entry(entry, &format!("{ctx}.entries[{idx}]"));
    }
}

fn validate_project_grouped_log(json: &Value, ctx: &str) {
    require_fields(
        json,
        &[("files", Kind::Array), ("summary", Kind::Object)],
        ctx,
    );
    let files = json["files"].as_array().expect("files array");
    assert!(!files.is_empty(), "{ctx}: files should not be empty");
    for (idx, file) in files.iter().enumerate() {
        validate_grouped_file(file, &format!("{ctx}.files[{idx}]"));
    }
    let summary = &json["summary"];
    require_fields(
        summary,
        &[("total_files", Kind::Num), ("total_changes", Kind::Num)],
        &format!("{ctx}.summary"),
    );
    assert!(summary["total_files"].as_u64().expect("total_files") >= 1);
}

fn validate_global_grouped_log(json: &Value, ctx: &str) {
    require_fields(
        json,
        &[("projects", Kind::Array), ("summary", Kind::Object)],
        ctx,
    );
    let projects = json["projects"].as_array().expect("projects array");
    assert!(!projects.is_empty(), "{ctx}: projects should not be empty");
    for (idx, project) in projects.iter().enumerate() {
        let project_ctx = format!("{ctx}.projects[{idx}]");
        require_fields(
            project,
            &[("project", Kind::Str), ("files", Kind::Array)],
            &project_ctx,
        );
        for (file_idx, file) in project["files"]
            .as_array()
            .expect("files array")
            .iter()
            .enumerate()
        {
            validate_grouped_file(file, &format!("{project_ctx}.files[{file_idx}]"));
        }
    }
    let summary = &json["summary"];
    require_fields(
        summary,
        &[
            ("total_projects", Kind::Num),
            ("total_files", Kind::Num),
            ("total_changes", Kind::Num),
        ],
        &format!("{ctx}.summary"),
    );
    assert!(summary["total_projects"].as_u64().expect("total_projects") >= 1);
}

fn validate_density(json: &Value, min_total: u64, ctx: &str) {
    require_fields(
        json,
        &[
            ("buckets", Kind::Array),
            ("total", Kind::Num),
            ("from", Kind::Str),
            ("to", Kind::Str),
        ],
        ctx,
    );
    assert!(
        json["total"].as_u64().expect("total") >= min_total,
        "{ctx}: expected total >= {min_total}: {json}"
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(json["from"].as_str().expect("from")).is_ok(),
        "{ctx}: from must be RFC 3339"
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(json["to"].as_str().expect("to")).is_ok(),
        "{ctx}: to must be RFC 3339"
    );
    let buckets = json["buckets"].as_array().expect("buckets array");
    assert!(!buckets.is_empty(), "{ctx}: buckets should not be empty");
    for (idx, bucket) in buckets.iter().enumerate() {
        require_fields(
            bucket,
            &[
                ("start", Kind::Str),
                ("end", Kind::Str),
                ("count", Kind::Num),
            ],
            &format!("{ctx}.buckets[{idx}]"),
        );
    }
}

fn validate_hunks(hunks: &Value, ctx: &str) {
    let hunks = hunks
        .as_array()
        .unwrap_or_else(|| panic!("{ctx}: hunks should be an array"));
    for (idx, hunk) in hunks.iter().enumerate() {
        let hunk_ctx = format!("{ctx}.hunks[{idx}]");
        require_fields(
            hunk,
            &[
                ("old_start", Kind::Num),
                ("old_count", Kind::Num),
                ("new_start", Kind::Num),
                ("new_count", Kind::Num),
                ("lines", Kind::Array),
            ],
            &hunk_ctx,
        );
        for (line_idx, line) in hunk["lines"]
            .as_array()
            .expect("hunk lines")
            .iter()
            .enumerate()
        {
            let line_ctx = format!("{hunk_ctx}.lines[{line_idx}]");
            require_fields(
                line,
                &[("op", Kind::Str), ("content", Kind::Str)],
                &line_ctx,
            );
            let op = line["op"].as_str().expect("op string");
            assert!(
                matches!(op, "insert" | "delete" | "equal"),
                "{line_ctx}: invalid op `{op}`"
            );
            if let Some(old_num) = line.get("old_num") {
                assert!(
                    old_num.is_number(),
                    "{line_ctx}: old_num must be numeric: {line}"
                );
            }
            if let Some(new_num) = line.get("new_num") {
                assert!(
                    new_num.is_number(),
                    "{line_ctx}: new_num must be numeric: {line}"
                );
            }
        }
    }
}

fn validate_diff_change(change: &Value, ctx: &str) {
    require_fields(change, &[("file", Kind::Str), ("status", Kind::Str)], ctx);
    let status = change["status"].as_str().expect("status string");
    assert!(
        matches!(status, "created" | "modified" | "deleted"),
        "{ctx}: invalid status `{status}`"
    );
    if let Some(lines) = change.get("diff") {
        if !lines.is_null() {
            for (idx, line) in lines
                .as_array()
                .unwrap_or_else(|| panic!("{ctx}: diff must be array or null"))
                .iter()
                .enumerate()
            {
                let line_ctx = format!("{ctx}.diff[{idx}]");
                require_fields(
                    line,
                    &[("op", Kind::Str), ("content", Kind::Str)],
                    &line_ctx,
                );
                let op = line["op"].as_str().expect("op string");
                assert!(
                    matches!(op, "insert" | "delete" | "equal"),
                    "{line_ctx}: invalid op `{op}`"
                );
            }
        }
    }
    if let Some(hunks) = change.get("hunks") {
        if !hunks.is_null() {
            validate_hunks(hunks, ctx);
        }
    }
}

fn validate_diff<'a>(json: &'a Value, ctx: &str) -> &'a [Value] {
    require_fields(
        json,
        &[
            ("from", Kind::Str),
            ("to", Kind::Str),
            ("changes", Kind::Array),
        ],
        ctx,
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(json["to"].as_str().expect("to")).is_ok(),
        "{ctx}: to must be RFC 3339"
    );
    let changes = json["changes"].as_array().expect("changes array");
    for (idx, change) in changes.iter().enumerate() {
        validate_diff_change(change, &format!("{ctx}.changes[{idx}]"));
    }
    changes
}

fn reconstruct_hunk_side(hunks: &Value, new_side: bool) -> String {
    let mut out = String::new();
    for hunk in hunks.as_array().expect("hunks array") {
        for line in hunk["lines"].as_array().expect("hunk lines") {
            let op = line["op"].as_str().expect("op string");
            let include = match op {
                "delete" => !new_side,
                "insert" => new_side,
                "equal" => true,
                other => panic!("invalid hunk op: {other}"),
            };
            if include {
                out.push_str(line["content"].as_str().expect("content string"));
            }
        }
    }
    out
}

fn reconstruct_diff_array(changes_entry: &Value, op_filter: &str) -> String {
    let mut out = String::new();
    for line in changes_entry["diff"]
        .as_array()
        .expect("diff array should be present")
    {
        if line["op"].as_str() == Some(op_filter) {
            out.push_str(line["content"].as_str().expect("content string"));
        }
    }
    out
}

fn assert_snapshot_diff_matches(
    json: &Value,
    file: &str,
    expected_status: &str,
    expected_content: &str,
    ctx: &str,
) {
    let changes = validate_diff(json, ctx);
    assert_eq!(changes.len(), 1, "{ctx}: expected one change");
    let change = &changes[0];
    assert_eq!(change["file"].as_str(), Some(file), "{ctx}");
    assert_eq!(change["status"].as_str(), Some(expected_status), "{ctx}");

    let hunks = match change.get("hunks") {
        Some(value) if !value.is_null() => value,
        _ => panic!("{ctx}: snapshot diff should carry hunks: {change}"),
    };
    assert_eq!(
        reconstruct_hunk_side(hunks, true),
        expected_content,
        "{ctx}: new-side hunks must be byte-identical to pre-compression bytes"
    );
    assert_eq!(
        reconstruct_hunk_side(hunks, false),
        "",
        "{ctx}: created snapshot has no old-side content"
    );
    assert_eq!(
        reconstruct_diff_array(change, "insert"),
        expected_content,
        "{ctx}: legacy diff lines must be byte-identical to pre-compression bytes"
    );
    assert_eq!(
        reconstruct_diff_array(change, "delete"),
        "",
        "{ctx}: created snapshot has no deleted lines"
    );
}

fn assert_cat_matches(
    json: &Value,
    file: &str,
    snapshot_id: i64,
    expected_content: &str,
    expected_hash: &str,
    ctx: &str,
) {
    require_fields(
        json,
        &[
            ("file", Kind::Str),
            ("snapshot_id", Kind::Num),
            ("timestamp", Kind::Str),
            ("hash", Kind::Str),
            ("bytes", Kind::Num),
            ("content", Kind::Str),
        ],
        ctx,
    );
    if let Some(encoding) = json.get("encoding") {
        assert!(
            encoding.is_string(),
            "{ctx}: encoding must be a string when present: {json}"
        );
    }
    assert_eq!(json["file"].as_str(), Some(file), "{ctx}");
    assert_eq!(json["snapshot_id"].as_i64(), Some(snapshot_id), "{ctx}");
    assert_eq!(json["hash"].as_str(), Some(expected_hash), "{ctx}");
    assert_eq!(
        json["bytes"].as_u64(),
        Some(expected_content.len() as u64),
        "{ctx}: bytes must stay original uncompressed size"
    );
    assert_eq!(
        json["content"].as_str(),
        Some(expected_content),
        "{ctx}: content must be byte-identical to pre-compression bytes"
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(json["timestamp"].as_str().expect("timestamp"))
            .is_ok(),
        "{ctx}: timestamp must be RFC 3339"
    );
}

fn assert_prune_shape(json: &Value, ctx: &str) {
    assert_allowed_fields(
        json,
        &[
            "dry_run",
            "snapshots_removed",
            "objects_removed",
            "bytes_freed",
            "registry_entries_cleaned",
        ],
        ctx,
    );
    require_fields(
        json,
        &[
            ("dry_run", Kind::Bool),
            ("snapshots_removed", Kind::Num),
            ("objects_removed", Kind::Num),
            ("bytes_freed", Kind::Num),
        ],
        ctx,
    );
    assert_eq!(json["dry_run"].as_bool(), Some(true), "{ctx}");
    if let Some(cleaned) = json.get("registry_entries_cleaned") {
        assert!(
            cleaned.is_number(),
            "{ctx}: registry_entries_cleaned must be numeric when present"
        );
    }
}

fn assert_mixed_store(fixture: &Fixture) {
    assert!(
        fixture.legacy_object.is_file(),
        "legacy raw fixture must still exist"
    );
    assert_eq!(
        fs::read(&fixture.legacy_object).expect("read legacy raw object"),
        LEGACY_CONTENT.as_bytes(),
        "legacy raw object bytes must be unchanged"
    );
    assert!(
        !fixture.legacy_compressed_path.exists(),
        "legacy raw object must not be duplicated into zst"
    );
    assert!(
        fixture.compressed_object.is_file(),
        "new baseline object must be stored under objects/zst"
    );
    assert!(
        !fixture.compressed_legacy_path.exists(),
        "compressed object must not also exist at the legacy raw path"
    );
    let compressed_disk_bytes = fs::metadata(&fixture.compressed_object)
        .expect("compressed metadata")
        .len();
    assert!(
        compressed_disk_bytes < fixture.compressed_content.len() as u64,
        "compressible fixture should shrink on disk: {compressed_disk_bytes} >= {}",
        fixture.compressed_content.len()
    );
    assert!(
        fs::read(&fixture.compressed_object)
            .expect("read compressed object")
            .starts_with(b"UNFOBJ01"),
        "compressed object should be a UNFOBJ01 envelope"
    );
}

fn assert_watch_started_and_baseline(fixture: &Fixture) -> BaselineSummary {
    let watch = run_project_json(fixture, &["watch"], "watch --json");
    assert_watch_shape(&watch, "started");
    assert!(
        watch.get("snapshots_preserved").is_none(),
        "first watch with pre-existing baseline files must not report snapshots_preserved: {watch}"
    );

    let baseline_status = wait_for_snapshots(fixture, 2);
    assert_active_status_shape(&baseline_status);
    assert_mixed_store(fixture);

    let status = run_project_json(fixture, &["status"], "status --json");
    assert_active_status_shape(&status);
    let store_bytes = status["store_bytes"].as_u64().expect("status store_bytes");
    let expected_store = facts::dir_size(&fixture.objects).expect("dir size of objects");
    assert_eq!(
        store_bytes, expected_store,
        "status store_bytes must match on-disk objects size including zst"
    );
    assert!(
        store_bytes < fixture.compressed_content.len() as u64,
        "status store_bytes {store_bytes} should reflect compressed store, smaller than raw {}",
        fixture.compressed_content.len()
    );
    let snapshot_count = status["snapshots"].as_u64().expect("status snapshots");
    let tracked_files = status["files_tracked"]
        .as_u64()
        .expect("status files_tracked");
    assert!(snapshot_count >= 2);
    assert!(tracked_files >= 2);
    BaselineSummary {
        snapshot_count,
        store_bytes,
        tracked_files,
    }
}

fn assert_status_list_config(fixture: &Fixture, baseline: &BaselineSummary) {
    let global_status = run_global_json(fixture, &["status"], "global status --json");
    assert_never_watched_status_shape(&global_status);

    let list = run_global_json(fixture, &["list"], "list --json");
    assert_allowed_fields(&list, &["projects"], "list --json");
    require_fields(&list, &[("projects", Kind::Array)], "list --json");
    let projects = list["projects"].as_array().expect("projects array");
    let listed = projects
        .iter()
        .find(|entry| entry["path"].as_str() == Some(fixture.canonical_project.as_str()))
        .unwrap_or_else(|| panic!("project missing from list --json: {list}"));
    assert_project_list_entry_shape(listed);
    assert_eq!(listed["status"].as_str(), Some("watching"));
    assert_eq!(listed["snapshots"].as_u64(), Some(baseline.snapshot_count));
    assert_eq!(listed["store_bytes"].as_u64(), Some(baseline.store_bytes));
    assert_eq!(
        listed["tracked_files"].as_u64(),
        Some(baseline.tracked_files)
    );
    assert_eq!(listed["force_watch_gitignore"].as_bool(), Some(false));
    assert!(expect_string_array(&listed["unignored_dirs"], "list.unignored_dirs").is_empty());

    let config = run_global_json(fixture, &["config"], "config --json");
    require_fields(
        &config,
        &[
            ("storage_dir", Kind::NullableStr),
            ("storage_dir_display", Kind::Str),
            ("is_default", Kind::Bool),
            ("disk_usage_bytes", Kind::Num),
            ("project_count", Kind::Num),
        ],
        "config --json",
    );
    let disk_usage = config["disk_usage_bytes"]
        .as_u64()
        .expect("config disk_usage_bytes");
    assert!(
        disk_usage >= baseline.store_bytes && disk_usage > 0,
        "config disk usage {disk_usage} must include compressed store {}",
        baseline.store_bytes
    );
    assert!(config["project_count"].as_u64().expect("project_count") >= 1);
}

fn assert_project_log_outputs(fixture: &Fixture) -> LogRefs {
    let log = run_project_json(fixture, &["log"], "log --json");
    let entries = validate_paginated_log(&log, "log --json");
    assert!(entries.len() >= 2, "expected both baseline entries: {log}");
    let legacy_entry = find_entry(entries, "legacy.txt", "log --json");
    let compressed_entry = find_entry(entries, "compressed.txt", "log --json");
    let legacy_lines = LEGACY_CONTENT.matches('\n').count() as u64;
    let compressed_lines = fixture.compressed_content.matches('\n').count() as u64;
    assert_log_entry_matches(
        legacy_entry,
        "legacy.txt",
        LEGACY_CONTENT.len() as u64,
        &fixture.legacy_hash,
        legacy_lines,
        "legacy log entry",
    );
    assert_log_entry_matches(
        compressed_entry,
        "compressed.txt",
        fixture.compressed_content.len() as u64,
        &fixture.compressed_hash,
        compressed_lines,
        "compressed log entry",
    );

    let filtered = run_project_json(
        fixture,
        &[
            "log",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "50",
            "--include",
            "*.txt",
        ],
        "log filtered --json",
    );
    let filtered_entries = validate_paginated_log(&filtered, "log filtered --json");
    find_entry(filtered_entries, "legacy.txt", "log filtered");
    find_entry(filtered_entries, "compressed.txt", "log filtered");

    let page1 = run_project_json(fixture, &["log", "--limit", "1"], "log page1 --json");
    let page1_entries = validate_paginated_log(&page1, "log page1 --json");
    assert_eq!(page1_entries.len(), 1);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("limit 1 should return a string next_cursor")
        .to_string();
    let page2 = run_project_json(
        fixture,
        &["log", "--limit", "1", "--cursor", &cursor],
        "log page2 --json",
    );
    let page2_entries = validate_paginated_log(&page2, "log page2 --json");
    assert_eq!(page2_entries.len(), 1);
    assert_ne!(
        page1_entries[0]["id"], page2_entries[0]["id"],
        "cursor page must advance"
    );

    let grouped = run_project_json(
        fixture,
        &["log", "--limit", "5000", "--group-by-file"],
        "log grouped --json",
    );
    validate_project_grouped_log(&grouped, "log grouped --json");
    let grouped_files = grouped["files"].as_array().expect("grouped files");
    let grouped_compressed = find_grouped_file(grouped_files, "compressed.txt", "grouped log");
    assert_log_entry_matches(
        &grouped_compressed["entries"][0],
        "compressed.txt",
        fixture.compressed_content.len() as u64,
        &fixture.compressed_hash,
        compressed_lines,
        "grouped compressed entry",
    );

    let density = run_project_json(
        fixture,
        &["log", "--density", "--buckets", "100"],
        "log density --json",
    );
    validate_density(&density, 2, "log density --json");

    LogRefs {
        legacy_id: legacy_entry["id"].as_i64().expect("legacy id"),
        legacy_timestamp: legacy_entry["timestamp"]
            .as_str()
            .expect("legacy timestamp")
            .to_string(),
        compressed_id: compressed_entry["id"].as_i64().expect("compressed id"),
        compressed_timestamp: compressed_entry["timestamp"]
            .as_str()
            .expect("compressed timestamp")
            .to_string(),
    }
}

fn assert_global_log_outputs(fixture: &Fixture) {
    let legacy_lines = LEGACY_CONTENT.matches('\n').count() as u64;
    let compressed_lines = fixture.compressed_content.matches('\n').count() as u64;

    let global_log = run_global_json(
        fixture,
        &["log", "--global", "--limit", "200"],
        "log global --json",
    );
    require_fields(
        &global_log,
        &[("entries", Kind::Array)],
        "log global --json",
    );
    let global_entries = global_log["entries"].as_array().expect("entries array");
    assert!(
        global_entries.len() >= 2,
        "expected both baseline entries in global log: {global_log}"
    );
    for (idx, entry) in global_entries.iter().enumerate() {
        let ctx = format!("log global entries[{idx}]");
        require_fields(entry, &[("project", Kind::Str)], &ctx);
        validate_log_entry(entry, &ctx);
    }
    let global_legacy = find_global_entry(
        global_entries,
        &fixture.canonical_project,
        "legacy.txt",
        "log global --json",
    );
    let global_compressed = find_global_entry(
        global_entries,
        &fixture.canonical_project,
        "compressed.txt",
        "log global --json",
    );
    assert_log_entry_matches(
        global_legacy,
        "legacy.txt",
        LEGACY_CONTENT.len() as u64,
        &fixture.legacy_hash,
        legacy_lines,
        "global legacy log entry",
    );
    assert_log_entry_matches(
        global_compressed,
        "compressed.txt",
        fixture.compressed_content.len() as u64,
        &fixture.compressed_hash,
        compressed_lines,
        "global compressed log entry",
    );

    let global_grouped = run_global_json(
        fixture,
        &["log", "--global", "--limit", "5000", "--group-by-file"],
        "log global grouped --json",
    );
    validate_global_grouped_log(&global_grouped, "log global grouped --json");
    let grouped_project = global_grouped["projects"]
        .as_array()
        .expect("projects array")
        .iter()
        .find(|project| project["project"].as_str() == Some(fixture.canonical_project.as_str()))
        .unwrap_or_else(|| panic!("project missing from global grouped log: {global_grouped}"));
    let grouped_files = grouped_project["files"].as_array().expect("files array");
    let grouped_compressed =
        find_grouped_file(grouped_files, "compressed.txt", "global grouped log");
    assert_log_entry_matches(
        &grouped_compressed["entries"][0],
        "compressed.txt",
        fixture.compressed_content.len() as u64,
        &fixture.compressed_hash,
        compressed_lines,
        "global grouped compressed entry",
    );

    let global_density = run_global_json(
        fixture,
        &["log", "--global", "--density", "--buckets", "100"],
        "log global density --json",
    );
    validate_density(&global_density, 2, "log global density --json");
}

fn assert_cat_and_diff_outputs(fixture: &Fixture, logs: &LogRefs) {
    let cat_legacy_at = run_project_json(
        fixture,
        &["cat", "legacy.txt", "--at", &logs.legacy_timestamp],
        "cat legacy --at --json",
    );
    assert_cat_matches(
        &cat_legacy_at,
        "legacy.txt",
        logs.legacy_id,
        LEGACY_CONTENT,
        &fixture.legacy_hash,
        "cat legacy --at --json",
    );

    let cat_compressed_at = run_project_json(
        fixture,
        &["cat", "compressed.txt", "--at", &logs.compressed_timestamp],
        "cat compressed --at --json",
    );
    assert_cat_matches(
        &cat_compressed_at,
        "compressed.txt",
        logs.compressed_id,
        &fixture.compressed_content,
        &fixture.compressed_hash,
        "cat compressed --at --json",
    );

    let compressed_id_str = logs.compressed_id.to_string();
    let cat_compressed_snapshot = run_project_json(
        fixture,
        &["cat", "compressed.txt", "--snapshot", &compressed_id_str],
        "cat compressed --snapshot --json",
    );
    assert_cat_matches(
        &cat_compressed_snapshot,
        "compressed.txt",
        logs.compressed_id,
        &fixture.compressed_content,
        &fixture.compressed_hash,
        "cat compressed --snapshot --json",
    );

    let diff_compressed = run_project_json(
        fixture,
        &["diff", "--snapshot", &compressed_id_str],
        "diff compressed --json",
    );
    assert_snapshot_diff_matches(
        &diff_compressed,
        "compressed.txt",
        "created",
        &fixture.compressed_content,
        "diff compressed --snapshot --json",
    );

    let legacy_id_str = logs.legacy_id.to_string();
    let diff_legacy = run_project_json(
        fixture,
        &["diff", "--snapshot", &legacy_id_str],
        "diff legacy --json",
    );
    assert_snapshot_diff_matches(
        &diff_legacy,
        "legacy.txt",
        "created",
        LEGACY_CONTENT,
        "diff legacy --snapshot --json",
    );

    let diff_at = run_project_json(
        fixture,
        &["diff", "--at", "2000-01-01T00:00:00Z"],
        "diff --at --json",
    );
    let diff_at_changes = validate_diff(&diff_at, "diff --at --json");
    assert!(
        diff_at_changes.iter().any(|change| {
            change["file"].as_str() == Some("compressed.txt")
                && change["status"].as_str() == Some("created")
        }),
        "diff --at should report compressed.txt as created: {diff_at}"
    );
    assert!(
        diff_at_changes.iter().any(|change| {
            change["file"].as_str() == Some("legacy.txt")
                && change["status"].as_str() == Some("created")
        }),
        "diff --at should report legacy.txt as created: {diff_at}"
    );
}

fn assert_prune_contract(fixture: &Fixture) {
    let prune_dry_run = run_project_json(
        fixture,
        &["prune", "--older-than", "30d", "--dry-run"],
        "prune --dry-run --json",
    );
    assert_prune_shape(&prune_dry_run, "prune --dry-run --json");
    assert_eq!(prune_dry_run["snapshots_removed"].as_u64(), Some(0));
    assert_eq!(prune_dry_run["objects_removed"].as_u64(), Some(0));
    assert_eq!(prune_dry_run["bytes_freed"].as_u64(), Some(0));

    let prune_all_dry_run = run_global_json(
        fixture,
        &[
            "prune",
            "--all-projects",
            "--older-than",
            "30d",
            "--dry-run",
        ],
        "prune --all-projects --dry-run --json",
    );
    assert_prune_shape(&prune_all_dry_run, "prune --all-projects --dry-run --json");
}

fn assert_resumed_watch(fixture: &Fixture, snapshot_count: u64) {
    let resumed_watch = run_project_json(fixture, &["watch"], "second watch --json");
    assert_watch_shape(&resumed_watch, "resumed");
    assert_eq!(
        resumed_watch["snapshots_preserved"].as_u64(),
        Some(snapshot_count),
        "second watch should preserve pre-scan snapshot count"
    );
}

fn assert_daemon_control(fixture: &Fixture) {
    let stop = run_global_json(fixture, &["stop"], "stop --json");
    assert_allowed_fields(&stop, &["status", "stuck_processes_killed"], "stop --json");
    require_fields(&stop, &[("status", Kind::Str)], "stop --json");
    assert_eq!(stop["status"].as_str(), Some("stopped"));
    if let Some(killed) = stop.get("stuck_processes_killed") {
        assert!(
            killed.is_number(),
            "stop.stuck_processes_killed must be numeric when present"
        );
    }

    let restart = run_global_json(fixture, &["restart"], "restart --json");
    assert_allowed_fields(
        &restart,
        &["status", "auto_restart", "auto_restart_enabled"],
        "restart --json",
    );
    require_fields(
        &restart,
        &[
            ("status", Kind::Str),
            ("auto_restart", Kind::Bool),
            ("auto_restart_enabled", Kind::Bool),
        ],
        "restart --json",
    );
    assert_eq!(restart["status"].as_str(), Some("restarted"));

    let unwatch = run_global_json(
        fixture,
        &["unwatch", "--project", &fixture.canonical_project],
        "unwatch --json",
    );
    assert_allowed_fields(&unwatch, &["status"], "unwatch --json");
    require_fields(&unwatch, &[("status", Kind::Str)], "unwatch --json");
    assert_eq!(unwatch["status"].as_str(), Some("unwatched"));

    let list_empty = run_global_json(fixture, &["list"], "list empty --json");
    assert_allowed_fields(&list_empty, &["projects"], "list empty --json");
    require_fields(
        &list_empty,
        &[("projects", Kind::Array)],
        "list empty --json",
    );
    assert!(
        list_empty["projects"]
            .as_array()
            .expect("projects array")
            .is_empty(),
        "unwatch should remove project from list: {list_empty}"
    );
}

fn parse_move_storage_like_app(stdout: &str) -> Value {
    match serde_json::from_str::<Value>(stdout) {
        Ok(value) => value,
        Err(_) => {
            let last_line = stdout
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            serde_json::from_str(last_line).unwrap_or_else(|e| {
                panic!("config --move-storage: last output line is not JSON ({e}): {stdout}")
            })
        }
    }
}

fn validate_move_event(event: &Value, idx: usize) {
    let ctx = format!("config --move-storage event[{idx}]");
    require_fields(event, &[("event", Kind::Str)], &ctx);
    let name = event["event"].as_str().expect("event string");
    assert!(MOVE_EVENTS.contains(&name), "{ctx}: invalid event `{name}`");
    assert_ne!(name, "error", "{ctx}: migration failed: {event}");
}

fn validate_move_events(events: &[Value]) -> &Value {
    assert!(
        events.len() >= 2,
        "move-storage should emit NDJSON progress events: {events:?}"
    );
    for (idx, event) in events.iter().enumerate() {
        validate_move_event(event, idx);
    }
    let started = &events[0];
    assert_eq!(started["event"].as_str(), Some("started"));
    require_fields(
        started,
        &[("total_bytes", Kind::Num), ("project_count", Kind::Num)],
        "config --move-storage started event",
    );
    let event_names: Vec<&str> = events
        .iter()
        .map(|event| event["event"].as_str().expect("event string"))
        .collect();
    for required in [
        "started",
        "daemon_stopped",
        "config_swapped",
        "verified",
        "daemon_restarted",
        "done",
    ] {
        assert!(
            event_names.contains(&required),
            "move-storage missing `{required}` event: {events:?}"
        );
    }
    let final_event = events.last().expect("at least one event");
    require_fields(
        final_event,
        &[
            ("event", Kind::Str),
            ("elapsed_secs", Kind::Num),
            ("backup_path", Kind::Str),
        ],
        "config --move-storage done event",
    );
    assert_eq!(final_event["event"].as_str(), Some("done"));
    assert!(
        final_event["backup_path"]
            .as_str()
            .expect("backup_path")
            .ends_with(".migrated"),
        "done event should name the backup path: {final_event}"
    );
    final_event
}

fn assert_move_storage_contract(fixture: &Fixture) {
    let moved_storage_str = fixture.moved_storage.to_string_lossy().to_string();
    let move_out = run_cli(
        &fixture.unf_home,
        fixture.root.path(),
        &["config", "--move-storage", &moved_storage_str, "--force"],
    );
    let move_stdout = String::from_utf8_lossy(&move_out.stdout).into_owned();
    let events: Vec<Value> = move_stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap_or_else(|e| {
                panic!("config --move-storage emitted non-JSON line ({e}): {line}")
            })
        })
        .collect();
    let final_event = validate_move_events(&events);
    assert_eq!(
        parse_move_storage_like_app(&move_stdout),
        *final_event,
        "app's last-line fallback must parse the done event"
    );
    assert!(
        fixture.moved_storage.join("projects.json").is_file()
            && fixture.moved_storage.join("data").is_dir(),
        "move-storage should copy registry and data to destination"
    );
}

#[test]
fn app_cli_contract_with_mixed_legacy_and_compressed_objects() {
    let fixture = setup_fixture();
    let baseline = assert_watch_started_and_baseline(&fixture);
    assert_status_list_config(&fixture, &baseline);
    let logs = assert_project_log_outputs(&fixture);
    assert_global_log_outputs(&fixture);
    assert_cat_and_diff_outputs(&fixture, &logs);
    assert_prune_contract(&fixture);
    assert_resumed_watch(&fixture, baseline.snapshot_count);
    assert_daemon_control(&fixture);
    assert_move_storage_contract(&fixture);
}
