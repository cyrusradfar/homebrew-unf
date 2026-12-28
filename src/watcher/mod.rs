//! Filesystem watcher for the UNFUDGED flight recorder.
//!
//! This module contains the core watcher subsystems:
//! - Path filtering with .gitignore support
//! - Event debouncer for batching filesystem events
//! - OS-specific watcher implementations (future)

use std::collections::HashMap;
use std::sync::mpsc::channel;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use notify::{Config, EventKind, RecommendedWatcher, Watcher};

use crate::error::{UnfError, WatcherError};
use crate::types::EventType;

pub mod daemon;
pub mod debounce;
pub mod filter;
mod filter_rules;
mod runner;
pub mod scan;
mod sync;

/// Maps notify event kinds to our domain EventType.
///
/// Returns `None` for event kinds we don't care about (Access, Other, etc.).
/// Renames are not explicitly handled here; they appear as separate Delete + Create events.
fn map_notify_event(kind: &EventKind) -> Option<EventType> {
    match kind {
        EventKind::Create(_) => Some(EventType::Create),
        EventKind::Modify(_) => Some(EventType::Modify),
        EventKind::Remove(_) => Some(EventType::Delete),
        _ => None, // Ignore Access, Other events
    }
}

/// Run the global multi-project daemon loop. Blocks until shutdown signal.
///
/// This is the main event loop for the daemon process. It manages multiple watched
/// projects loaded from the registry, routes filesystem events to the correct project,
/// and creates snapshots via each project's Engine.
///
/// The daemon:
/// - Watches all registered projects simultaneously with a single `notify::RecommendedWatcher`
/// - Loads the initial project set from the registry
/// - Responds to SIGTERM for graceful shutdown
/// - Responds to SIGUSR1 to reload the registry and add/remove projects dynamically
/// - Runs with a 500ms timeout for event polling to balance responsiveness with CPU usage
///
/// # Returns
///
/// Returns `Ok(())` on clean shutdown via SIGTERM.
/// Returns `Err` if the watcher or registry initialization fails.
///
/// # Errors
///
/// - `UnfError::Registry` if the registry cannot be loaded initially
/// - `UnfError::Watcher` if the filesystem watcher fails to start
/// - `UnfError::Db` or `UnfError::Cas` if engine initialization fails for a project
///
/// # Example
///
/// ```no_run
/// use unfudged::watcher::run_daemon;
///
/// // Called by the daemon process (not tied to any specific project)
/// run_daemon().expect("Daemon failed");
/// ```
pub fn run_daemon() -> Result<(), UnfError> {
    // 1. Create watcher with channel
    let (tx, rx) = channel();
    let watcher = RecommendedWatcher::new(tx, Config::default()).map_err(WatcherError::Notify)?;

    // 2. Create DaemonState
    let mut state = daemon::DaemonState {
        watcher,
        projects: HashMap::new(),
        rx,
    };

    // 3. Initial sync with registry (populates projects)
    state.sync_with_registry()?;

    // 4. Set up signal handlers using signal-hook
    let shutdown = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));

    // SIGTERM -> shutdown
    signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone())
        .map_err(|e| UnfError::Watcher(WatcherError::Io(e)))?;
    // SIGUSR1 -> reload registry (add/remove projects)
    signal_hook::flag::register(signal_hook::consts::SIGUSR1, reload.clone())
        .map_err(|e| UnfError::Watcher(WatcherError::Io(e)))?;

    // 5. Event loop
    loop {
        if shutdown.load(Ordering::SeqCst) {
            runner::flush_all_pending(&mut state.projects);
            return Ok(());
        }
        if reload.swap(false, Ordering::SeqCst) {
            if let Err(e) = state.sync_with_registry() {
                eprintln!("Failed to sync registry: {}", e);
            }
        }
        runner::tick(&mut state)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_notify_event_create() {
        let kind = EventKind::Create(notify::event::CreateKind::File);
        assert_eq!(map_notify_event(&kind), Some(EventType::Create));
    }

    #[test]
    fn map_notify_event_modify() {
        let kind = EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Any,
        ));
        assert_eq!(map_notify_event(&kind), Some(EventType::Modify));
    }

    #[test]
    fn map_notify_event_remove() {
        let kind = EventKind::Remove(notify::event::RemoveKind::File);
        assert_eq!(map_notify_event(&kind), Some(EventType::Delete));
    }

    #[test]
    fn map_notify_event_access_ignored() {
        let kind = EventKind::Access(notify::event::AccessKind::Read);
        assert_eq!(map_notify_event(&kind), None);
    }

    #[test]
    fn map_notify_event_other_ignored() {
        let kind = EventKind::Other;
        assert_eq!(map_notify_event(&kind), None);
    }
}
