//! `unf watch` command implementation.
//!
//! Registers a project for watching and manages the global daemon.
//! The watch command replaces the project-level logic from `unf init`
//! and integrates with the single global daemon architecture.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::cli::OutputFormat;
use crate::engine::Engine;
use crate::error::UnfError;
use crate::process::PidFile;
use crate::storage;
use crate::types::WatchSettings;
use crate::watcher::filter;

/// Runs the `unf watch` command.
///
/// Registers a project for watching and manages the global daemon. Reads the
/// pre-scan snapshot count before signaling or spawning the daemon so baseline
/// scan rows written after registration never change the first-watch response.
///
/// # Errors
///
/// Returns `UnfError` if storage resolution, engine setup, registry writes, or
/// daemon spawn/signal operations fail.
pub fn run(
    project_root: &Path,
    format: OutputFormat,
    force_watch_gitignore: bool,
    unignore_dir: &[String],
) -> Result<(), UnfError> {
    let storage_dir = storage::resolve_storage_dir(project_root)?;
    clear_stopped_markers(&storage_dir);
    let engine = open_or_init_engine(project_root, &storage_dir)?;
    // Read before signaling/spawning the daemon: baseline scan rows must not
    // turn the first watch response into `resumed`.
    let snapshot_count = engine.get_snapshot_count().unwrap_or(0);
    let settings = WatchSettings {
        force_watch_gitignore,
        unignored_dirs: unignore_dir.iter().cloned().collect::<BTreeSet<String>>(),
    };
    record_watch_intent(project_root, &settings);
    let auto_restart = install_autostart();
    let global_pid_path = storage::global_pid_path()?;
    signal_or_spawn_daemon(&global_pid_path)?;
    ensure_sentinel();
    write_watch_bookkeeping(project_root, &storage_dir, &global_pid_path);
    let excluded_present = filter::eligible_unignore_dirs(project_root);
    super::watch_output::emit(
        project_root,
        format,
        snapshot_count,
        auto_restart,
        &settings,
        &excluded_present,
    );
    Ok(())
}

/// Removes per-project and global stopped markers for re-activation.
fn clear_stopped_markers(storage_dir: &Path) {
    let stopped_path = storage::stopped_path(storage_dir);
    let _ = fs::remove_file(&stopped_path);
    if let Ok(global_stopped) = storage::global_stopped_path() {
        let _ = fs::remove_file(&global_stopped);
    }
}

/// Opens existing project storage, or initializes it on first watch.
fn open_or_init_engine(project_root: &Path, storage_dir: &Path) -> Result<Engine, UnfError> {
    if storage_dir.exists() {
        Engine::open(project_root, storage_dir)
    } else {
        Engine::init(project_root, storage_dir)
    }
}

/// Writes user intent and the global registry entry, warning but continuing.
fn record_watch_intent(project_root: &Path, settings: &WatchSettings) {
    if let Err(e) = crate::intent::add_project(project_root, Some(settings.clone())) {
        super::output::print_warning(&format!("Failed to record intent: {}", e));
    }
    if let Err(e) = crate::registry::register_project(project_root, Some(settings.clone())) {
        super::output::print_warning(&format!("Failed to register project: {}", e));
    }
}

/// Installs auto-start support and returns whether it is installed.
fn install_autostart() -> bool {
    match crate::autostart::ensure_installed() {
        Ok((_installed_now, is_installed)) => is_installed,
        Err(e) => {
            super::output::print_warning(&format!("Failed to install auto-start: {}", e));
            false
        }
    }
}

/// Signals a running daemon to reload, or spawns a new one.
fn signal_or_spawn_daemon(global_pid_path: &Path) -> Result<(), UnfError> {
    if is_global_daemon_running(global_pid_path) {
        let pid_file = PidFile::new(global_pid_path.to_path_buf());
        if let Ok(Some(pid)) = pid_file.read() {
            if let Err(e) = crate::process::send_signal(pid, signal_hook::consts::SIGUSR1) {
                super::output::print_warning(&format!("Failed to signal daemon: {}", e));
            }
        }
        Ok(())
    } else {
        spawn_global_daemon(global_pid_path)
    }
}

/// Starts the sentinel watchdog if needed, warning on failure.
fn ensure_sentinel() {
    if let Err(e) = crate::sentinel::ensure_sentinel_running() {
        super::output::print_warning(&format!("Failed to start sentinel: {}", e));
    }
}

/// Writes the audit event and legacy per-project PID file.
fn write_watch_bookkeeping(project_root: &Path, storage_dir: &Path, global_pid_path: &Path) {
    crate::audit::log_event("WATCH", &project_root.display().to_string());
    let per_project_pid = storage::pid_path(storage_dir);
    let global_pid_file = PidFile::new(global_pid_path.to_path_buf());
    if let Ok(Some(pid)) = global_pid_file.read() {
        let _ = fs::write(&per_project_pid, pid.to_string());
    }
}

/// Checks if the global daemon is running.
///
/// Reads the global PID file and checks if the process is alive.
/// Returns false if the PID file doesn't exist or the process is dead.
fn is_global_daemon_running(global_pid_path: &Path) -> bool {
    let pid_file = PidFile::new(global_pid_path.to_path_buf());
    pid_file.is_running()
}

/// Spawns the global daemon process.
///
/// Forks a new process running `unf __daemon` (without --root) and writes
/// its PID to the global PID file at `~/.unfudged/daemon.pid`.
///
/// # Arguments
///
/// * `global_pid_path` - Path to the global daemon PID file
///
/// # Errors
///
/// Returns `UnfError::Watcher` if spawning or writing the PID file fails.
fn spawn_global_daemon(global_pid_path: &Path) -> Result<(), UnfError> {
    let current_exe = env::current_exe().map_err(|e| {
        UnfError::Watcher(crate::error::WatcherError::Io(std::io::Error::other(
            format!("Failed to get current executable path: {}", e),
        )))
    })?;

    let child = Command::new(&current_exe)
        .arg("__daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0) // Detach so daemon survives parent exit
        .spawn()
        .map_err(|e| {
            UnfError::Watcher(crate::error::WatcherError::Io(std::io::Error::other(
                format!("Failed to spawn daemon: {}", e),
            )))
        })?;

    let pid = child.id();
    let pid_file = PidFile::new(global_pid_path.to_path_buf());
    pid_file.write(pid).map_err(|e| {
        UnfError::Watcher(crate::error::WatcherError::Io(std::io::Error::other(
            format!("Failed to write global PID file: {}", e),
        )))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn is_global_daemon_running_nonexistent_returns_false() {
        let temp = TempDir::new().expect("create temp dir");
        let pid_path = temp.path().join("daemon.pid");
        assert!(!is_global_daemon_running(&pid_path));
    }

    #[test]
    fn is_global_daemon_running_invalid_pid_returns_false() {
        let temp = TempDir::new().expect("create temp dir");
        let pid_path = temp.path().join("daemon.pid");
        fs::write(&pid_path, "invalid").expect("write invalid pid");
        assert!(!is_global_daemon_running(&pid_path));
    }
}
