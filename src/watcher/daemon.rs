//! Daemon state and event routing for the single-daemon architecture.
//!
//! This module defines the core types for the global daemon that manages
//! multiple watched projects with a single filesystem watcher. It also
//! provides the pure `route_event` function for dispatching filesystem
//! events to their owning project.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use notify::{Event, RecommendedWatcher};

use super::debounce::Debouncer;
use super::filter::Filter;
use super::runner::ScanState;
use crate::engine::Engine;

/// Represents a single watched project within the global daemon.
///
/// Each registered project has its own engine (CAS + SQLite), path filter,
/// and event debouncer. The daemon holds one `ProjectContext` per watched
/// directory.
pub struct ProjectContext {
    /// Canonical path to the project root.
    pub root: PathBuf,
    /// Engine instance for this project (CAS + SQLite).
    pub engine: Engine,
    /// Path filter (gitignore + extension-based).
    pub filter: Filter,
    /// Event debouncer for batching filesystem events.
    pub debouncer: Debouncer,
    /// Cooperative baseline scan state (at most one cursor per project).
    pub(crate) scan: ScanState,
}

/// Global state for the single-daemon architecture.
///
/// The daemon manages multiple projects with a single filesystem watcher.
/// Projects are dynamically added/removed via SIGUSR1 signal + registry.
pub struct DaemonState {
    /// Single filesystem watcher shared across all projects.
    pub watcher: RecommendedWatcher,
    /// Map from canonical project root to its context.
    pub projects: HashMap<PathBuf, ProjectContext>,
    /// Channel receiver for filesystem events from all watched directories.
    pub rx: Receiver<Result<Event, notify::Error>>,
}

/// Routes a filesystem event path to its owning project root.
///
/// Finds the most specific (longest prefix) project root that contains
/// the given path. Returns `None` if no project owns the path.
///
/// This selects by longest prefix so that nested projects (e.g., `/a/b`
/// inside `/a`) are correctly routed to the innermost project.
///
/// Pure function: no I/O, no side effects.
///
/// # Arguments
///
/// * `path` - The filesystem path from the watcher event
/// * `project_roots` - Slice of registered project root paths
///
/// # Returns
///
/// A reference to the matching project root, or `None` if no project
/// contains the given path.
///
/// # Examples
///
/// ```
/// use std::path::{Path, PathBuf};
/// use unfudged::watcher::daemon::route_event;
///
/// let roots = vec![
///     PathBuf::from("/home/user/project-a"),
///     PathBuf::from("/home/user/project-b"),
/// ];
/// let result = route_event(Path::new("/home/user/project-a/src/main.rs"), &roots);
/// assert_eq!(result, Some(&PathBuf::from("/home/user/project-a")));
/// ```
pub fn route_event<'a>(path: &Path, project_roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    project_roots
        .iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
}

#[cfg(test)]
mod tests {
    use super::super::runner;
    use super::*;
    use crate::storage;
    use crate::types::WatchSettings;
    use crate::watcher::scan::scan_fingerprint;
    use notify::Watcher;

    fn complete_scans_map(projects: &mut HashMap<PathBuf, ProjectContext>) {
        for _ in 0..1000 {
            let all_idle = projects
                .values()
                .all(|ctx| matches!(ctx.scan, ScanState::Idle));
            if all_idle {
                return;
            }
            runner::step_pending_scans(projects);
        }
        panic!("baseline scan did not complete");
    }

    fn complete_scans(state: &mut DaemonState) {
        complete_scans_map(&mut state.projects);
    }

    fn assert_pending(state: &DaemonState, path: &Path) {
        assert!(matches!(state.projects[path].scan, ScanState::Pending(_)));
    }

    fn assert_idle(state: &DaemonState, path: &Path) {
        assert!(matches!(state.projects[path].scan, ScanState::Idle));
    }

    fn register_and_sync(state: &mut DaemonState, path: &Path, settings: WatchSettings) {
        crate::registry::register_project(path, Some(settings)).expect("register project");
        state.sync_with_registry().expect("sync registry");
    }

    fn snapshots(state: &DaemonState, path: &Path) -> u64 {
        state.projects[path]
            .engine
            .get_snapshot_count()
            .expect("snapshot count")
    }

    #[test]
    fn route_event_no_match() {
        let roots = vec![
            PathBuf::from("/home/user/project-a"),
            PathBuf::from("/home/user/project-b"),
        ];
        let path = Path::new("/completely/different/path/file.rs");
        assert_eq!(route_event(path, &roots), None);
    }

    #[test]
    fn route_event_single_match() {
        let roots = vec![
            PathBuf::from("/home/user/project-a"),
            PathBuf::from("/home/user/project-b"),
        ];
        let path = Path::new("/home/user/project-a/src/main.rs");
        assert_eq!(
            route_event(path, &roots),
            Some(&PathBuf::from("/home/user/project-a"))
        );
    }

    #[test]
    fn route_event_nested_projects() {
        let roots = vec![
            PathBuf::from("/a"),
            PathBuf::from("/a/b"),
            PathBuf::from("/a/b/c"),
        ];
        // File in /a/b/c should route to /a/b/c (longest prefix)
        let path = Path::new("/a/b/c/file.rs");
        assert_eq!(route_event(path, &roots), Some(&PathBuf::from("/a/b/c")));

        // File in /a/b (but not /a/b/c) should route to /a/b
        let path2 = Path::new("/a/b/other.rs");
        assert_eq!(route_event(path2, &roots), Some(&PathBuf::from("/a/b")));

        // File directly in /a should route to /a
        let path3 = Path::new("/a/top-level.rs");
        assert_eq!(route_event(path3, &roots), Some(&PathBuf::from("/a")));
    }

    #[test]
    fn route_event_exact_root() {
        let roots = vec![PathBuf::from("/home/user/project")];
        // Path IS the root itself
        let path = Path::new("/home/user/project");
        assert_eq!(
            route_event(path, &roots),
            Some(&PathBuf::from("/home/user/project"))
        );
    }

    #[test]
    fn route_event_empty_projects() {
        let roots: Vec<PathBuf> = vec![];
        let path = Path::new("/any/path/file.rs");
        assert_eq!(route_event(path, &roots), None);
    }

    #[test]
    fn route_event_prefix_boundary_no_false_match() {
        // Ensure /home/user/proj does NOT match /home/user/project/file.rs
        // because starts_with checks component boundaries on PathBuf.
        let roots = vec![PathBuf::from("/home/user/proj")];
        let path = Path::new("/home/user/project/file.rs");
        assert_eq!(route_event(path, &roots), None);
    }

    #[test]
    fn route_event_multiple_candidates_picks_longest() {
        let roots = vec![
            PathBuf::from("/workspace"),
            PathBuf::from("/workspace/monorepo"),
            PathBuf::from("/workspace/monorepo/packages/core"),
        ];
        let path = Path::new("/workspace/monorepo/packages/core/src/lib.rs");
        assert_eq!(
            route_event(path, &roots),
            Some(&PathBuf::from("/workspace/monorepo/packages/core"))
        );
    }

    #[test]
    fn remove_project_nonexistent_is_noop() {
        // Create a real daemon state with notify::recommended_watcher
        let (tx, _rx) = std::sync::mpsc::channel();
        let watcher = notify::recommended_watcher(move |_| {
            let _ = tx.send(Ok(Default::default()));
        })
        .expect("create watcher");

        let mut state = DaemonState {
            watcher,
            projects: HashMap::new(),
            rx: _rx,
        };

        let path = PathBuf::from("/nonexistent/project");

        // Should not panic when removing a project that doesn't exist
        state.remove_project(&path);

        // projects map should still be empty
        assert!(state.projects.is_empty());
    }

    #[test]
    fn remove_project_existing_removes_from_map() {
        // This test verifies that remove_project removes an entry from the map.
        // We can't easily test the watcher unwatch without mocking, so we focus
        // on the map semantics.
        use tempfile::TempDir;

        let (tx, _rx) = std::sync::mpsc::channel();
        let watcher = notify::recommended_watcher(move |_| {
            let _ = tx.send(Ok(Default::default()));
        })
        .expect("create watcher");

        let mut state = DaemonState {
            watcher,
            projects: HashMap::new(),
            rx: _rx,
        };

        // Create temporary directories for the project
        let project_temp = TempDir::new().expect("create project dir");
        let storage_temp = TempDir::new().expect("create storage dir");

        let path = project_temp.path().to_path_buf();

        // Initialize engine with real project and storage dirs
        let engine =
            Engine::init(&path, storage_temp.path()).expect("initialize engine for testing");

        let context = ProjectContext {
            root: path.clone(),
            engine,
            filter: Filter::new(&path, WatchSettings::default()).expect("create filter"),
            debouncer: Debouncer::new(),
            scan: Default::default(),
        };

        state.projects.insert(path.clone(), context);
        assert_eq!(state.projects.len(), 1);

        // Remove the project
        state.remove_project(&path);

        // Should be removed from the map
        assert!(state.projects.is_empty());
    }

    /// Locks `UNF_HOME` for the duration of `f` and points it at a fresh
    /// temp dir, so `crate::registry::load`/`register_project` operate on
    /// an isolated registry rather than the real `~/.unfudged/projects.json`.
    /// Mirrors the `with_test_home` helper in `intent.rs`.
    fn with_test_registry<F: FnOnce()>(f: F) {
        let _guard = crate::test_util::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::TempDir::new().expect("create temp UNF_HOME");
        let original = std::env::var("UNF_HOME").ok();
        std::env::set_var("UNF_HOME", temp.path());

        f();

        if let Some(val) = original {
            std::env::set_var("UNF_HOME", val);
        } else {
            std::env::remove_var("UNF_HOME");
        }
    }

    /// Builds a `DaemonState` with a real `notify` watcher and no projects.
    fn new_test_state() -> DaemonState {
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = notify::recommended_watcher(move |_| {
            let _ = tx.send(Ok(Default::default()));
        })
        .expect("create watcher");

        DaemonState {
            watcher,
            projects: HashMap::new(),
            rx,
        }
    }

    #[test]
    fn sync_reloads_filter_on_flag_change() {
        use std::time::Instant;
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();

            let project_temp = TempDir::new().expect("create project dir");
            let storage_temp = TempDir::new().expect("create storage dir");
            let path = project_temp
                .path()
                .canonicalize()
                .expect("canonicalize project path");

            let engine =
                Engine::init(&path, storage_temp.path()).expect("initialize engine for testing");

            let mut context = ProjectContext {
                root: path.clone(),
                engine,
                filter: Filter::new(&path, WatchSettings::default()).expect("create filter"),
                debouncer: Debouncer::new(),
                scan: Default::default(),
            };
            // Queue a pending debounced event. If sync rebuilds the whole
            // ProjectContext (the rejected alternative) instead of just the
            // Filter, this event is lost.
            context.debouncer.push(
                PathBuf::from("test.txt"),
                crate::types::EventType::Modify,
                Instant::now(),
            );
            assert!(context.debouncer.has_pending());

            state.projects.insert(path.clone(), context);

            // Register the project with the flag off, matching the Filter above.
            crate::registry::register_project(&path, Some(WatchSettings::default()))
                .expect("register project with flag off");

            // No-op sync: flag matches, so the Filter and debouncer must be
            // left exactly as they are.
            state
                .sync_with_registry()
                .expect("sync with unchanged flag");
            assert!(
                !state.projects[&path]
                    .filter
                    .settings()
                    .force_watch_gitignore,
                "flag unchanged must leave the filter as-is"
            );
            assert!(
                state.projects[&path].debouncer.has_pending(),
                "no-op sync must not touch the debouncer"
            );

            // Flip the flag in the registry and sync again.
            crate::registry::register_project(
                &path,
                Some(WatchSettings {
                    force_watch_gitignore: true,
                    ..Default::default()
                }),
            )
            .expect("flip flag to true");
            state
                .sync_with_registry()
                .expect("sync with flag change false -> true");

            assert!(
                state.projects[&path]
                    .filter
                    .settings()
                    .force_watch_gitignore,
                "flag flip false -> true must rebuild the Filter"
            );
            assert!(
                state.projects[&path].debouncer.has_pending(),
                "reloading the Filter must not drop the pending debounced event"
            );

            // Flip back and confirm the reverse direction also rebuilds.
            crate::registry::register_project(&path, Some(WatchSettings::default()))
                .expect("flip flag back to false");
            state
                .sync_with_registry()
                .expect("sync with flag change true -> false");
            assert!(
                !state.projects[&path]
                    .filter
                    .settings()
                    .force_watch_gitignore,
                "flag flip true -> false must rebuild the Filter back"
            );

            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn sync_add_project_uses_registry_flag() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();

            let project_temp = TempDir::new().expect("create project dir");
            let path = project_temp
                .path()
                .canonicalize()
                .expect("canonicalize project path");

            // Pre-initialize storage, mirroring `unf watch` having run before
            // the daemon picks the project up on the next registry sync.
            let storage_dir =
                storage::resolve_storage_dir_canonical(&path).expect("resolve storage dir");
            Engine::init(&path, &storage_dir).expect("initialize engine for testing");

            // Register with the flag ON before the daemon has ever seen this
            // project, so `add_project` must read it rather than default to
            // `false`.
            crate::registry::register_project(
                &path,
                Some(WatchSettings {
                    force_watch_gitignore: true,
                    ..Default::default()
                }),
            )
            .expect("register project with flag on");

            state.sync_with_registry().expect("sync to add project");

            let ctx = state.projects.get(&path).expect("project was added");
            assert!(
                ctx.filter.settings().force_watch_gitignore,
                "add_project must build the Filter from the registry's flag, not hardcode false"
            );

            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn sync_reloads_filter_on_unignored_dirs_change() {
        use std::collections::BTreeSet;
        use std::time::Instant;
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();

            let project_temp = TempDir::new().expect("create project dir");
            let storage_temp = TempDir::new().expect("create storage dir");
            let path = project_temp
                .path()
                .canonicalize()
                .expect("canonicalize project path");

            let engine =
                Engine::init(&path, storage_temp.path()).expect("initialize engine for testing");

            let mut context = ProjectContext {
                root: path.clone(),
                engine,
                filter: Filter::new(&path, WatchSettings::default()).expect("create filter"),
                debouncer: Debouncer::new(),
                scan: Default::default(),
            };
            // Queue a pending debounced event. If sync rebuilds the whole
            // ProjectContext (the rejected alternative) instead of just the
            // Filter, this event is lost.
            context.debouncer.push(
                PathBuf::from("test.txt"),
                crate::types::EventType::Modify,
                Instant::now(),
            );
            assert!(context.debouncer.has_pending());

            state.projects.insert(path.clone(), context);

            // Register the project with an empty set, matching the Filter above.
            crate::registry::register_project(&path, Some(WatchSettings::default()))
                .expect("register project with empty unignored_dirs");

            // No-op sync: settings match, so the Filter and debouncer must be
            // left exactly as they are.
            state
                .sync_with_registry()
                .expect("sync with unchanged settings");
            assert!(
                state.projects[&path]
                    .filter
                    .settings()
                    .unignored_dirs
                    .is_empty(),
                "settings unchanged must leave the filter as-is"
            );
            assert!(
                state.projects[&path].debouncer.has_pending(),
                "no-op sync must not touch the debouncer"
            );

            // Add a dir to the set in the registry and sync again.
            crate::registry::register_project(
                &path,
                Some(WatchSettings {
                    unignored_dirs: BTreeSet::from(["target".to_string()]),
                    ..Default::default()
                }),
            )
            .expect("add target to unignored_dirs");
            state
                .sync_with_registry()
                .expect("sync with unignored_dirs addition");

            assert!(
                state.projects[&path]
                    .filter
                    .settings()
                    .unignored_dirs
                    .contains("target"),
                "adding a dir to unignored_dirs must rebuild the Filter"
            );
            assert!(
                state.projects[&path].debouncer.has_pending(),
                "reloading the Filter must not drop the pending debounced event"
            );

            // Remove it again and confirm the reverse direction also rebuilds.
            crate::registry::register_project(&path, Some(WatchSettings::default()))
                .expect("remove target from unignored_dirs");
            state
                .sync_with_registry()
                .expect("sync with unignored_dirs removal");
            assert!(
                state.projects[&path]
                    .filter
                    .settings()
                    .unignored_dirs
                    .is_empty(),
                "removing a dir from unignored_dirs must rebuild the Filter back"
            );

            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn sync_no_reload_when_unignored_dirs_reordered_on_disk() {
        use std::collections::BTreeSet;
        use std::fs;
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();

            let project_temp = TempDir::new().expect("create project dir");
            let storage_temp = TempDir::new().expect("create storage dir");
            let path = project_temp
                .path()
                .canonicalize()
                .expect("canonicalize project path");

            // A .gitignore that shadows "target", so gitignore_shadows
            // ("target") is observably true on a Filter built from it. This
            // is the reload probe: Filter::new is the only place that reads
            // .gitignore (should_track is pure over the cached rules), so if
            // sync mistakenly rebuilds the Filter after the file is emptied
            // below, the probe flips to false. A reorder-only registry
            // change must leave it true.
            fs::write(path.join(".gitignore"), "/target\n").expect("write .gitignore");

            let settings = WatchSettings {
                force_watch_gitignore: false,
                unignored_dirs: BTreeSet::from(["dist".to_string(), "target".to_string()]),
            };

            let engine =
                Engine::init(&path, storage_temp.path()).expect("initialize engine for testing");
            let context = ProjectContext {
                root: path.clone(),
                engine,
                filter: Filter::new(&path, settings.clone()).expect("create filter"),
                debouncer: Debouncer::new(),
                scan: Default::default(),
            };
            assert!(
                context.filter.gitignore_shadows("target"),
                "precondition: .gitignore must shadow target before the probe is armed"
            );
            state.projects.insert(path.clone(), context);

            // Hand-write the registry with the SAME set as `settings`, but in
            // reversed on-disk order, bypassing register_project (which
            // always serializes a BTreeSet in sorted order). This exercises
            // deserialization of an unsorted on-disk list, not just the
            // in-memory `!=`, mirroring UD-02's literal-JSON test style.
            let registry_path = crate::registry::registry_path().expect("registry path");
            let json = format!(
                r#"{{"projects":[{{"path":"{}","registered":"2026-01-01T00:00:00Z","force_watch_gitignore":false,"unignored_dirs":["target","dist"]}}]}}"#,
                path.display()
            );
            fs::write(&registry_path, json).expect("write reordered registry");

            // Empty the .gitignore. If sync erroneously reloads the Filter
            // because reordering was mistaken for a real change, the
            // rebuilt Filter loads this now-empty .gitignore and the probe
            // flips to false.
            fs::write(path.join(".gitignore"), "").expect("empty .gitignore");

            state
                .sync_with_registry()
                .expect("sync with reordered on-disk unignored_dirs");

            assert!(
                state.projects[&path].filter.gitignore_shadows("target"),
                "reordering unignored_dirs on disk must not rebuild the Filter"
            );
            assert_eq!(
                state.projects[&path].filter.settings().unignored_dirs,
                settings.unignored_dirs,
                "settings must still reflect the original (equal) set"
            );

            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn sync_reload_leaves_unrelated_project_untouched() {
        use std::collections::BTreeSet;
        use std::time::Instant;
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();

            // Project A: its settings will change.
            let a_temp = TempDir::new().expect("create project A dir");
            let a_storage = TempDir::new().expect("create storage A dir");
            let a_path = a_temp
                .path()
                .canonicalize()
                .expect("canonicalize project A path");
            let a_engine = Engine::init(&a_path, a_storage.path()).expect("initialize engine A");
            let mut a_context = ProjectContext {
                root: a_path.clone(),
                engine: a_engine,
                filter: Filter::new(&a_path, WatchSettings::default()).expect("create filter A"),
                debouncer: Debouncer::new(),
                scan: Default::default(),
            };
            a_context.debouncer.push(
                PathBuf::from("a.txt"),
                crate::types::EventType::Modify,
                Instant::now(),
            );

            // Project B: its settings stay the same and must be untouched by
            // A's reload.
            let b_temp = TempDir::new().expect("create project B dir");
            let b_storage = TempDir::new().expect("create storage B dir");
            let b_path = b_temp
                .path()
                .canonicalize()
                .expect("canonicalize project B path");
            let b_engine = Engine::init(&b_path, b_storage.path()).expect("initialize engine B");
            let mut b_context = ProjectContext {
                root: b_path.clone(),
                engine: b_engine,
                filter: Filter::new(&b_path, WatchSettings::default()).expect("create filter B"),
                debouncer: Debouncer::new(),
                scan: Default::default(),
            };
            b_context.debouncer.push(
                PathBuf::from("b.txt"),
                crate::types::EventType::Modify,
                Instant::now(),
            );

            state.projects.insert(a_path.clone(), a_context);
            state.projects.insert(b_path.clone(), b_context);

            crate::registry::register_project(&a_path, Some(WatchSettings::default()))
                .expect("register project A");
            crate::registry::register_project(&b_path, Some(WatchSettings::default()))
                .expect("register project B");

            // Only A's settings change.
            crate::registry::register_project(
                &a_path,
                Some(WatchSettings {
                    unignored_dirs: BTreeSet::from(["target".to_string()]),
                    ..Default::default()
                }),
            )
            .expect("change A's unignored_dirs");

            state
                .sync_with_registry()
                .expect("sync with only project A changed");

            assert!(
                state.projects[&a_path]
                    .filter
                    .settings()
                    .unignored_dirs
                    .contains("target"),
                "A's filter must be rebuilt"
            );
            assert!(
                state.projects[&b_path]
                    .filter
                    .settings()
                    .unignored_dirs
                    .is_empty(),
                "B's settings must be unaffected by A's reload"
            );
            assert!(
                state.projects[&b_path].debouncer.has_pending(),
                "B's pending debounced event must survive A's reload"
            );
            assert!(
                state.projects[&a_path].debouncer.has_pending(),
                "A's pending debounced event must survive its own reload"
            );

            let _ = state.watcher.unwatch(&a_path);
            let _ = state.watcher.unwatch(&b_path);
        });
    }
    #[test]
    fn add_project_scans_preexisting_file_and_writes_marker_and_sidecar() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();
            let project = TempDir::new().expect("project");
            let path = project.path().canonicalize().expect("canonicalize");
            std::fs::write(path.join("existing.txt"), "hello\n").expect("write");
            let storage_dir =
                storage::resolve_storage_dir_canonical(&path).expect("resolve storage");
            Engine::init(&path, &storage_dir).expect("init engine");

            state
                .add_project(&path, WatchSettings::default())
                .expect("add project");
            assert_pending(&state, &path);
            complete_scans(&mut state);

            let ctx = &state.projects[&path];
            assert!(matches!(ctx.scan, ScanState::Idle));
            assert_eq!(ctx.engine.get_snapshot_count().expect("count"), 1);
            let history = ctx
                .engine
                .get_file_history("existing.txt")
                .expect("history");
            assert_eq!(history[0].event_type, crate::types::EventType::Create);
            let expected = scan_fingerprint(&WatchSettings::default());
            assert_eq!(ctx.engine.scan_marker().expect("marker"), Some(expected));
            let sidecar = storage::last_snapshot_time_path(&storage_dir);
            let contents = std::fs::read_to_string(&sidecar).expect("read sidecar");
            contents
                .trim()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .expect("sidecar timestamp");

            state.remove_project(&path);
            std::fs::write(path.join("added-while-off.txt"), "offline\n").expect("write offline");
            state
                .add_project(&path, WatchSettings::default())
                .expect("re-add project");
            assert!(
                matches!(state.projects[&path].scan, ScanState::Idle),
                "matching marker must skip a second scan on re-add"
            );
            complete_scans(&mut state);
            assert_eq!(
                state.projects[&path]
                    .engine
                    .get_snapshot_count()
                    .expect("count"),
                1,
                "unchanged matching marker must not add rows"
            );
            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn stale_marker_triggers_backfill_scan() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();
            let project = TempDir::new().expect("project");
            let path = project.path().canonicalize().expect("canonicalize");
            std::fs::write(path.join("notes.txt"), "backfill\n").expect("write");
            let storage_dir =
                storage::resolve_storage_dir_canonical(&path).expect("resolve storage");
            let engine = Engine::init(&path, &storage_dir).expect("init engine");
            engine
                .set_scan_marker("v1:force=0:dirs=5:stale;")
                .expect("stale marker");
            drop(engine);

            state
                .add_project(&path, WatchSettings::default())
                .expect("add project");
            assert_pending(&state, &path);
            complete_scans(&mut state);

            let ctx = &state.projects[&path];
            assert_eq!(ctx.engine.get_snapshot_count().expect("count"), 1);
            assert_eq!(
                ctx.engine.scan_marker().expect("marker"),
                Some(scan_fingerprint(&WatchSettings::default()))
            );
            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn settings_reload_replaces_cursor_and_toggle_adds_no_duplicates() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();
            let project = TempDir::new().expect("project");
            let path = project.path().canonicalize().expect("canonicalize");
            std::fs::write(path.join("visible.txt"), "visible\n").expect("write visible");
            std::fs::write(path.join(".hidden.txt"), "hidden\n").expect("write hidden");
            let storage_dir =
                storage::resolve_storage_dir_canonical(&path).expect("resolve storage");
            Engine::init(&path, &storage_dir).expect("init engine");

            let default = WatchSettings::default();
            let forced = WatchSettings {
                force_watch_gitignore: true,
                ..Default::default()
            };
            register_and_sync(&mut state, &path, default.clone());
            assert_pending(&state, &path);

            // Interrupt after one batch: visible is captured, hidden is not,
            // and no completion marker is written yet.
            runner::step_pending_scans(&mut state.projects);
            assert_eq!(
                state.projects[&path].engine.scan_marker().expect("marker"),
                None
            );
            assert_eq!(snapshots(&state, &path), 1);

            // Settings reload replaces the pending cursor rather than stacking.
            register_and_sync(&mut state, &path, forced.clone());
            let ScanState::Pending(scan) = &state.projects[&path].scan else {
                panic!("reload must start a fresh scan");
            };
            assert_eq!(scan.fingerprint, scan_fingerprint(&forced));
            assert_eq!(scan.paths_processed, 0, "old cursor must be dropped");
            complete_scans(&mut state);

            assert_eq!(snapshots(&state, &path), 2);
            let store_size = state.projects[&path]
                .engine
                .get_store_size()
                .expect("store size");

            // Narrowing keeps history and dedups unchanged files on the scan.
            register_and_sync(&mut state, &path, default);
            assert_pending(&state, &path);
            complete_scans(&mut state);
            assert_eq!(snapshots(&state, &path), 2);
            assert_eq!(
                state.projects[&path]
                    .engine
                    .get_file_history(".hidden.txt")
                    .expect("hidden history")
                    .len(),
                1,
                "narrowing must keep prior history"
            );

            // Turning the setting back on adds no duplicate rows or objects.
            register_and_sync(&mut state, &path, forced.clone());
            assert_pending(&state, &path);
            complete_scans(&mut state);
            assert_eq!(snapshots(&state, &path), 2);
            assert_eq!(
                state.projects[&path]
                    .engine
                    .get_store_size()
                    .expect("store size"),
                store_size
            );
            assert_eq!(
                state.projects[&path].engine.scan_marker().expect("marker"),
                Some(scan_fingerprint(&forced))
            );
            let _ = state.watcher.unwatch(&path);
        });
    }

    #[test]
    fn missing_root_leaves_marker_unwritten_and_retries() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let parent = TempDir::new().expect("parent");
            let project_root = parent.path().join("later-project");
            let storage_dir =
                storage::resolve_storage_dir_canonical(&project_root).expect("resolve storage");
            let engine = Engine::init(&project_root, &storage_dir).expect("init engine");
            let filter =
                Filter::new(&project_root, WatchSettings::default()).expect("create filter");
            let mut projects = HashMap::new();
            projects.insert(
                project_root.clone(),
                ProjectContext {
                    root: project_root.clone(),
                    engine,
                    filter,
                    debouncer: Debouncer::new(),
                    scan: ScanState::Idle,
                },
            );

            runner::prepare_scan(projects.get_mut(&project_root).expect("context"));
            assert!(matches!(projects[&project_root].scan, ScanState::Retry));
            assert_eq!(
                projects[&project_root]
                    .engine
                    .scan_marker()
                    .expect("marker"),
                None
            );

            std::fs::create_dir(&project_root).expect("create root");
            std::fs::write(project_root.join("late.txt"), "late\n").expect("write");
            complete_scans_map(&mut projects);
            assert_eq!(
                projects[&project_root]
                    .engine
                    .get_snapshot_count()
                    .expect("count"),
                1
            );
            assert_eq!(
                projects[&project_root]
                    .engine
                    .scan_marker()
                    .expect("marker"),
                Some(scan_fingerprint(&WatchSettings::default()))
            );
            assert!(storage::last_snapshot_time_path(&storage_dir).exists());
        });
    }

    #[test]
    fn bounded_scan_yields_batches_and_remove_drops_cursor() {
        use tempfile::TempDir;

        with_test_registry(|| {
            let mut state = new_test_state();
            let project = TempDir::new().expect("project");
            let path = project.path().canonicalize().expect("canonicalize");
            for i in 0..30 {
                std::fs::write(path.join(format!("file_{i:02}.txt")), format!("file {i}\n"))
                    .expect("write");
            }
            let storage_dir =
                storage::resolve_storage_dir_canonical(&path).expect("resolve storage");
            Engine::init(&path, &storage_dir).expect("init engine");

            state
                .add_project(&path, WatchSettings::default())
                .expect("add project");
            assert_pending(&state, &path);
            runner::step_pending_scans(&mut state.projects);
            assert!(
                matches!(state.projects[&path].scan, ScanState::Pending(_)),
                "30 files must span multiple bounded batches"
            );
            assert_eq!(
                snapshots(&state, &path),
                runner::SCAN_BATCH_SIZE as u64,
                "one tick processes exactly one bounded batch"
            );

            state.remove_project(&path);
            assert!(!state.projects.contains_key(&path));
            let engine = Engine::open(&path, &storage_dir).expect("reopen");
            assert_eq!(
                engine.scan_marker().expect("marker"),
                None,
                "removing mid-scan must leave the marker unwritten"
            );

            state
                .add_project(&path, WatchSettings::default())
                .expect("retry project");
            assert_pending(&state, &path);

            let other = TempDir::new().expect("other project");
            let other_path = other.path().canonicalize().expect("canonicalize other");
            std::fs::write(other_path.join("other.txt"), "other\n").expect("write other");
            let other_storage =
                storage::resolve_storage_dir_canonical(&other_path).expect("other storage");
            Engine::init(&other_path, &other_storage).expect("init other engine");
            state
                .add_project(&other_path, WatchSettings::default())
                .expect("add other");

            complete_scans(&mut state);
            assert_eq!(
                snapshots(&state, &path),
                30,
                "interrupted scan retry must dedup the 25 files already captured"
            );
            assert_eq!(
                state.projects[&path]
                    .engine
                    .get_file_history("file_00.txt")
                    .expect("history")
                    .len(),
                1
            );
            assert_eq!(
                snapshots(&state, &other_path),
                1,
                "daemon must keep scanning other projects after a removal"
            );
            let _ = state.watcher.unwatch(&path);
            let _ = state.watcher.unwatch(&other_path);
        });
    }

    #[cfg(unix)]
    fn setup_bulk_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
        use tempfile::TempDir;
        let project = TempDir::new().expect("project");
        let path = project.path().canonicalize().expect("canonicalize");
        for i in 0..30 {
            std::fs::write(path.join(format!("file_{i:02}.txt")), format!("file {i}\n"))
                .expect("write");
        }
        let storage_dir = storage::resolve_storage_dir_canonical(&path).expect("resolve storage");
        Engine::init(&path, &storage_dir).expect("init engine");
        (project, path, storage_dir)
    }

    #[cfg(unix)]
    fn push_live_events_during_scan(state: &mut DaemonState, path: &Path) {
        use crate::types::EventType;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let live_new = path.join("live_new.txt");
        std::fs::write(&live_new, "new\n").expect("write new");
        std::fs::write(path.join("file_00.txt"), "modified\n").expect("modify");
        std::fs::remove_file(path.join("file_01.txt")).expect("remove");
        std::fs::set_permissions(
            path.join("file_02.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let link = path.join("live.link");
        std::os::unix::fs::symlink("file_00.txt", &link).expect("symlink");

        let now = Instant::now();
        let ctx = state.projects.get_mut(path).expect("context");
        ctx.debouncer.push(live_new, EventType::Create, now);
        ctx.debouncer
            .push(path.join("file_00.txt"), EventType::Modify, now);
        // FSEvents can deliver Remove followed by a trailing Modify; the
        // debouncer keeps the last event, so this must still be a Delete.
        ctx.debouncer
            .push(path.join("file_01.txt"), EventType::Modify, now);
        ctx.debouncer
            .push(path.join("file_02.txt"), EventType::Modify, now);
        ctx.debouncer.push(link.clone(), EventType::Create, now);
        runner::flush_all_pending(&mut state.projects);

        // Retarget the symlink while the scan cursor is still pending.
        std::fs::remove_file(&link).expect("remove link");
        std::os::unix::fs::symlink("live_new.txt", &link).expect("retarget");
        state
            .projects
            .get_mut(path)
            .expect("context")
            .debouncer
            .push(link, EventType::Modify, Instant::now());
        runner::flush_all_pending(&mut state.projects);
    }

    #[cfg(unix)]
    fn assert_bulk_and_new_history(ctx: &ProjectContext) {
        use crate::types::EventType;
        for i in 3..30 {
            let rel = format!("file_{i:02}.txt");
            let history = ctx.engine.get_file_history(&rel).expect("history");
            assert_eq!(history.len(), 1, "{rel} must not be duplicated");
            assert_eq!(history[0].event_type, EventType::Create);
        }
        let new_history = ctx
            .engine
            .get_file_history("live_new.txt")
            .expect("history");
        assert_eq!(new_history.len(), 1);
        assert_eq!(new_history[0].event_type, EventType::Create);
    }

    #[cfg(unix)]
    fn assert_modified_and_deleted_history(ctx: &ProjectContext) {
        use crate::types::EventType;
        let modified = ctx.engine.get_file_history("file_00.txt").expect("history");
        assert!(modified.len() <= 2);
        assert_eq!(modified[0].event_type, EventType::Modify);
        assert_eq!(
            modified[0].content_hash,
            crate::engine::cas::hash_content(b"modified\n")
        );

        let deleted = ctx.engine.get_file_history("file_01.txt").expect("history");
        assert!(deleted.len() <= 2);
        assert_eq!(deleted[0].event_type, EventType::Delete);
    }

    #[cfg(unix)]
    fn assert_chmod_and_symlink_history(ctx: &ProjectContext) {
        use crate::types::EventType;
        let chmodded = ctx.engine.get_file_history("file_02.txt").expect("history");
        assert!(chmodded.len() <= 2);
        assert_eq!(chmodded[0].file_mode, Some(0o755));

        let symlink_history = ctx.engine.get_file_history("live.link").expect("history");
        assert_eq!(symlink_history.len(), 2);
        assert_eq!(symlink_history[0].event_type, EventType::Modify);
        assert_eq!(
            ctx.engine
                .load_content(&symlink_history[0].content_hash)
                .expect("link content"),
            b"live_new.txt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_events_during_scan_are_not_lost_or_duplicated() {
        with_test_registry(|| {
            let (_project, path, _storage_dir) = setup_bulk_project();
            let mut state = new_test_state();
            state
                .add_project(&path, WatchSettings::default())
                .expect("add project");
            runner::step_pending_scans(&mut state.projects);
            assert_pending(&state, &path);
            assert_eq!(snapshots(&state, &path), runner::SCAN_BATCH_SIZE as u64);

            push_live_events_during_scan(&mut state, &path);
            complete_scans(&mut state);
            assert_idle(&state, &path);
            let ctx = &state.projects[&path];
            assert!(ctx.engine.scan_marker().expect("marker").is_some());
            assert_bulk_and_new_history(ctx);
            assert_modified_and_deleted_history(ctx);
            assert_chmod_and_symlink_history(ctx);
            let _ = state.watcher.unwatch(&path);
        });
    }
}
