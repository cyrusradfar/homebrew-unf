//! Registry synchronization and project lifecycle helpers for the daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use notify::{RecursiveMode, Watcher};

use crate::engine::Engine;
use crate::error::{UnfError, WatcherError};
use crate::storage;
use crate::types::WatchSettings;

use super::daemon::{DaemonState, ProjectContext};
use super::debounce::Debouncer;
use super::filter::Filter;
use super::runner::{self, ScanState};
use super::scan::scan_fingerprint;

struct SyncPlan {
    to_remove: Vec<PathBuf>,
    to_add: Vec<(PathBuf, WatchSettings)>,
    to_reload: Vec<(PathBuf, WatchSettings)>,
}

fn registry_settings(registry: &crate::registry::Registry) -> HashMap<PathBuf, WatchSettings> {
    registry
        .projects
        .iter()
        .map(|entry| (entry.path.clone(), entry.settings.clone()))
        .collect()
}

fn plan_sync(
    projects: &HashMap<PathBuf, ProjectContext>,
    registered: &HashMap<PathBuf, WatchSettings>,
) -> SyncPlan {
    let to_remove = projects
        .keys()
        .filter(|path| !registered.contains_key(*path))
        .cloned()
        .collect();
    let to_add = registered
        .iter()
        .filter(|(path, _)| !projects.contains_key(*path))
        .map(|(path, settings)| (path.clone(), settings.clone()))
        .collect();
    let to_reload = projects
        .iter()
        .filter_map(|(path, ctx)| {
            registered.get(path).and_then(|want| {
                (want != ctx.filter.settings()).then(|| (path.clone(), want.clone()))
            })
        })
        .collect();
    SyncPlan {
        to_remove,
        to_add,
        to_reload,
    }
}

impl DaemonState {
    /// Synchronizes the daemon's project set with the registry.
    ///
    /// Removes unregistered projects, adds newly registered ones, and reloads
    /// changed settings. Individual project failures are logged and skipped.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry cannot be loaded.
    pub fn sync_with_registry(&mut self) -> Result<(), UnfError> {
        let registry = crate::registry::load()?;
        let registered = registry_settings(&registry);
        let plan = plan_sync(&self.projects, &registered);

        for path in plan.to_remove {
            self.remove_project(&path);
        }
        for (path, settings) in plan.to_add {
            if let Err(err) = self.add_project(&path, settings) {
                eprintln!("Failed to add project {}: {}", path.display(), err);
            }
        }
        for (path, settings) in plan.to_reload {
            self.reload_project(&path, settings);
        }
        Ok(())
    }

    /// Rebuilds a project's filter after its watch settings changed.
    ///
    /// Drops any pending scan cursor and starts a fresh scan when the settings
    /// fingerprint changed. The Engine, Debouncer, and OS watch stay intact.
    fn reload_project(&mut self, path: &Path, settings: WatchSettings) {
        let filter = match Filter::new(path, settings) {
            Ok(filter) => filter,
            Err(err) => {
                eprintln!("Failed to reload filter for {}: {}", path.display(), err);
                return;
            }
        };
        let Some(ctx) = self.projects.get_mut(path) else {
            return;
        };
        let old_fingerprint = scan_fingerprint(ctx.filter.settings());
        let new_fingerprint = scan_fingerprint(filter.settings());
        ctx.filter = filter;
        ctx.scan = ScanState::Idle;
        if old_fingerprint != new_fingerprint {
            runner::prepare_scan(ctx);
        }
    }

    /// Adds a new project to the daemon's watch set.
    ///
    /// Starts the OS watch before creating the baseline scan cursor so events
    /// that arrive during the scan queue in the normal watcher channel.
    ///
    /// # Arguments
    ///
    /// * `path` - Canonical path to the project root
    /// * `settings` - The registry entry's watch settings.
    ///
    /// # Errors
    ///
    /// Returns an error if storage resolution, Engine open, Filter creation, or
    /// starting the OS watcher fails.
    pub fn add_project(&mut self, path: &Path, settings: WatchSettings) -> Result<(), UnfError> {
        let storage_dir = storage::resolve_storage_dir_canonical(path)?;
        if storage::stopped_path(&storage_dir).exists() {
            return Ok(());
        }

        let engine = Engine::open(path, &storage_dir)?;
        let filter = Filter::new(path, settings)?;
        let debouncer = Debouncer::new();
        self.watcher
            .watch(path, RecursiveMode::Recursive)
            .map_err(WatcherError::from)?;

        let mut project = ProjectContext {
            root: path.to_path_buf(),
            engine,
            filter,
            debouncer,
            scan: ScanState::Idle,
        };
        runner::prepare_scan(&mut project);
        self.projects.insert(path.to_path_buf(), project);
        Ok(())
    }

    /// Removes a project from the daemon's watch set.
    ///
    /// Drops the pending scan cursor, discards pending debounced events, and
    /// unwatches the path. Unwatch errors are ignored because the path may
    /// already be gone.
    ///
    /// # Arguments
    ///
    /// * `path` - Canonical path to the project root
    pub fn remove_project(&mut self, path: &Path) {
        if let Some(mut context) = self.projects.remove(path) {
            context.scan = ScanState::Idle;
            let _ = context.debouncer.force_drain();
            let _ = self.watcher.unwatch(path);
        }
    }
}
