//! Snapshot batch processing, baseline scan stepping, and daemon loop helpers.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use crate::engine::Engine;
use crate::error::{UnfError, WatcherError};
use crate::types::EventType;

use super::daemon::{DaemonState, ProjectContext};
use super::scan::{scan_fingerprint, scan_marker_matches, ScanCursor};

pub(super) const SCAN_BATCH_SIZE: usize = 25;
pub(super) const SCANNING_RECV_TIMEOUT: Duration = Duration::from_millis(25);
pub(super) const IDLE_RECV_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) enum ScanState {
    #[default]
    Idle,
    Pending(PendingScan),
    Retry,
}

pub(crate) struct PendingScan {
    pub cursor: ScanCursor,
    pub fingerprint: String,
    pub paths_processed: u64,
    pub snapshots_created: u64,
    pub errors: u64,
}

/// Writes the current UTC timestamp to the freshness sidecar file.
pub(super) fn update_last_snapshot_time(storage_dir: &Path) {
    let path = crate::storage::last_snapshot_time_path(storage_dir);
    let now = chrono::Utc::now().to_rfc3339();
    let _ = std::fs::write(&path, now.as_bytes());
}

/// Processes a batch of debounced events, creating snapshots for each.
/// A Create/Modify event for a missing path becomes a Delete snapshot.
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
        let event_type = effective_live_event(event_type, &path);
        match engine.create_snapshot(&rel_path, event_type) {
            Ok(Some(_snapshot)) => {}
            Ok(None) => {}
            Err(e) => {
                eprintln!("Failed to create snapshot for {}: {}", rel_path, e);
            }
        }
    }
}

/// Maps a trailing Modify on a removed path to a Delete tombstone.
fn effective_live_event(event_type: EventType, path: &Path) -> EventType {
    if event_type == EventType::Delete {
        return event_type;
    }
    match std::fs::symlink_metadata(path) {
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            EventType::Delete
        }
        _ => event_type,
    }
}

pub(super) fn prepare_scan(ctx: &mut ProjectContext) {
    ctx.scan = ScanState::Idle;
    match marker_matches_settings(ctx) {
        Ok(true) => {}
        Ok(false) => begin_scan(ctx),
        Err(err) => {
            eprintln!(
                "Baseline scan marker check failed for {}: {}",
                ctx.root.display(),
                err
            );
            ctx.scan = ScanState::Retry;
        }
    }
}

fn marker_matches_settings(ctx: &ProjectContext) -> Result<bool, UnfError> {
    let marker = ctx.engine.scan_marker()?;
    Ok(scan_marker_matches(
        marker.as_deref(),
        ctx.filter.settings(),
    ))
}

fn begin_scan(ctx: &mut ProjectContext) {
    match ScanCursor::new(&ctx.root) {
        Ok(cursor) => {
            ctx.scan = ScanState::Pending(PendingScan {
                cursor,
                fingerprint: scan_fingerprint(ctx.filter.settings()),
                paths_processed: 0,
                snapshots_created: 0,
                errors: 0,
            });
        }
        Err(err) => {
            eprintln!(
                "Baseline scan cannot read {}: {}; will retry",
                ctx.root.display(),
                err
            );
            ctx.scan = ScanState::Retry;
        }
    }
}

pub(super) fn step_pending_scans(projects: &mut HashMap<PathBuf, ProjectContext>) {
    for ctx in projects.values_mut() {
        step_project_scan(ctx);
    }
}

fn step_project_scan(ctx: &mut ProjectContext) {
    let state = std::mem::replace(&mut ctx.scan, ScanState::Idle);
    match state {
        ScanState::Idle => {}
        ScanState::Retry => prepare_scan(ctx),
        pending @ ScanState::Pending(_) => process_pending_scan(ctx, pending),
    }
}

fn process_pending_scan(ctx: &mut ProjectContext, state: ScanState) {
    let ScanState::Pending(mut scan) = state else {
        return;
    };
    let batch = scan.cursor.next_batch(&ctx.filter, SCAN_BATCH_SIZE);
    if batch.is_empty() {
        finish_scan(ctx, scan);
        return;
    }
    for rel in batch {
        scan.paths_processed += 1;
        capture_scanned_path(ctx, &mut scan, &rel);
    }
    ctx.scan = ScanState::Pending(scan);
}

fn capture_scanned_path(ctx: &ProjectContext, scan: &mut PendingScan, rel: &Path) {
    let rel_path = rel.to_string_lossy();
    match ctx.engine.capture_scan_path(&rel_path) {
        Ok(Some(_)) => scan.snapshots_created += 1,
        Ok(None) => {}
        Err(err) => {
            scan.errors += 1;
            eprintln!(
                "Warning: baseline scan skipped {} in {}: {}",
                rel.display(),
                ctx.root.display(),
                err
            );
        }
    }
}

fn finish_scan(ctx: &mut ProjectContext, scan: PendingScan) {
    if let Err(err) = ctx.engine.set_scan_marker(&scan.fingerprint) {
        eprintln!(
            "Failed to write baseline scan marker for {}: {}",
            ctx.root.display(),
            err
        );
        ctx.scan = ScanState::Retry;
        return;
    }
    if let Ok(storage_dir) = crate::storage::resolve_storage_dir_canonical(&ctx.root) {
        update_last_snapshot_time(&storage_dir);
    }
    eprintln!(
        "Baseline scan complete for {}: {} paths, {} snapshots, {} errors",
        ctx.root.display(),
        scan.paths_processed,
        scan.snapshots_created,
        scan.errors
    );
    ctx.scan = ScanState::Idle;
}

pub(super) fn any_pending_scan(projects: &HashMap<PathBuf, ProjectContext>) -> bool {
    projects
        .values()
        .any(|ctx| matches!(ctx.scan, ScanState::Pending(_)))
}

fn receive_timeout(projects: &HashMap<PathBuf, ProjectContext>) -> Duration {
    if any_pending_scan(projects) {
        SCANNING_RECV_TIMEOUT
    } else {
        IDLE_RECV_TIMEOUT
    }
}

pub(super) fn tick(state: &mut DaemonState) -> Result<(), UnfError> {
    step_pending_scans(&mut state.projects);
    drain_events(state)?;
    drain_ready_debouncers(&mut state.projects);
    Ok(())
}

fn drain_events(state: &mut DaemonState) -> Result<(), UnfError> {
    let timeout = receive_timeout(&state.projects);
    match state.rx.recv_timeout(timeout) {
        Ok(result) => route_notify_result(state, result),
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return Err(disconnect(state)),
    }
    drain_queued_events(state)
}

fn drain_queued_events(state: &mut DaemonState) -> Result<(), UnfError> {
    loop {
        match state.rx.try_recv() {
            Ok(result) => route_notify_result(state, result),
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => return Err(disconnect(state)),
        }
    }
}

fn disconnect(state: &mut DaemonState) -> UnfError {
    flush_all_pending(&mut state.projects);
    UnfError::Watcher(WatcherError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "Watcher channel disconnected",
    )))
}

fn route_notify_result(state: &mut DaemonState, result: Result<notify::Event, notify::Error>) {
    match result {
        Ok(event) => route_event_paths(state, event),
        Err(err) => eprintln!("Watcher error: {}", err),
    }
}

fn route_event_paths(state: &mut DaemonState, event: notify::Event) {
    let Some(event_type) = super::map_notify_event(&event.kind) else {
        return;
    };
    let project_roots: Vec<PathBuf> = state.projects.keys().cloned().collect();
    for path in event.paths {
        let Some(project_root) = super::daemon::route_event(&path, &project_roots) else {
            continue;
        };
        let Some(ctx) = state.projects.get_mut(project_root) else {
            continue;
        };
        if ctx.filter.should_track(&path) {
            ctx.debouncer.push(path, event_type.clone(), Instant::now());
        }
    }
}

pub(super) fn drain_ready_debouncers(projects: &mut HashMap<PathBuf, ProjectContext>) {
    let now = Instant::now();
    for ctx in projects.values_mut() {
        if let Some(batch) = ctx.debouncer.drain_if_ready(now) {
            if !batch.is_empty() {
                process_batch(batch, &ctx.engine, &ctx.root);
                if let Ok(storage_dir) = crate::storage::resolve_storage_dir_canonical(&ctx.root) {
                    update_last_snapshot_time(&storage_dir);
                }
            }
        }
    }
}

pub(super) fn flush_all_pending(projects: &mut HashMap<PathBuf, ProjectContext>) {
    for ctx in projects.values_mut() {
        if ctx.debouncer.has_pending() {
            if let Some(batch) = ctx.debouncer.force_drain() {
                process_batch(batch, &ctx.engine, &ctx.root);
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

    #[test]
    fn modify_event_for_vanished_path_records_delete() {
        let project = tempfile::TempDir::new().expect("project");
        let storage = tempfile::TempDir::new().expect("storage");
        let engine = Engine::init(project.path(), storage.path()).expect("engine");
        let path = project.path().join("gone.txt");
        std::fs::write(&path, "content\n").expect("write");
        engine
            .create_snapshot("gone.txt", EventType::Create)
            .expect("create")
            .expect("snapshot");

        std::fs::remove_file(&path).expect("remove");
        process_batch(vec![(path, EventType::Modify)], &engine, project.path());

        let history = engine.get_file_history("gone.txt").expect("history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].event_type, EventType::Delete);
        assert_eq!(history[1].event_type, EventType::Create);
    }

    #[test]
    fn modify_event_for_existing_path_still_records_modify() {
        let project = tempfile::TempDir::new().expect("project");
        let storage = tempfile::TempDir::new().expect("storage");
        let engine = Engine::init(project.path(), storage.path()).expect("engine");
        let path = project.path().join("live.txt");
        std::fs::write(&path, "v1\n").expect("write");
        engine
            .create_snapshot("live.txt", EventType::Create)
            .expect("create")
            .expect("snapshot");

        std::fs::write(&path, "v2\n").expect("rewrite");
        process_batch(vec![(path, EventType::Modify)], &engine, project.path());
        let history = engine.get_file_history("live.txt").expect("history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].event_type, EventType::Modify);
    }
}
