//! Cursored directory traversal for baseline scans.
//!
//! [`ScanCursor`] walks a project root and yields bounded batches of
//! project-relative paths that pass [`Filter`] rules. It never reads file
//! content, never opens SQLite, and never follows symlinks.

use std::ffi::OsStr;
use std::fs::{self, FileType, ReadDir};
use std::io;
use std::path::{Path, PathBuf};

use crate::error::WatcherError;
use crate::types::WatchSettings;

use super::filter::Filter;

/// Returns a stable fingerprint of the filter-relevant watch settings.
///
/// Encodes `force_watch_gitignore` and the sorted `unignored_dirs` list with
/// length prefixes so distinct lists cannot collide. Used as the baseline
/// scan completion marker value.
pub fn scan_fingerprint(settings: &WatchSettings) -> String {
    let mut dirs: Vec<&str> = settings.unignored_dirs.iter().map(String::as_str).collect();
    dirs.sort_unstable();
    let mut fingerprint = String::from(if settings.force_watch_gitignore {
        "v1:force=1:dirs="
    } else {
        "v1:force=0:dirs="
    });
    for dir in dirs {
        fingerprint.push_str(&dir.len().to_string());
        fingerprint.push(':');
        fingerprint.push_str(dir);
        fingerprint.push(';');
    }
    fingerprint
}

/// True when a stored baseline scan marker matches the current settings.
pub fn scan_marker_matches(marker: Option<&str>, settings: &WatchSettings) -> bool {
    marker.is_some_and(|stored| stored == scan_fingerprint(settings))
}

/// One open directory frame on the traversal stack.
struct DirFrame {
    /// Project-relative path of this directory (empty for the root).
    rel: PathBuf,
    /// Remaining entries in this directory.
    entries: ReadDir,
}

/// Outcome of pulling one raw entry from the top directory frame.
enum Pull {
    Entry {
        rel: PathBuf,
        file_type: io::Result<FileType>,
    },
    Retry,
    Pop,
    Empty,
}

/// Cursor over all eligible paths under a project root.
///
/// Holds only traversal state: the root path and a stack of open directory
/// iterators (one frame per directory depth). Callers supply the [`Filter`]
/// and batch size to [`ScanCursor::next_batch`], then consume one batch per
/// tick. An empty batch means the walk is complete.
pub struct ScanCursor {
    root: PathBuf,
    dirs: Vec<DirFrame>,
}

impl ScanCursor {
    /// Opens a cursor at `root`.
    ///
    /// # Errors
    ///
    /// Returns an error when the project root itself is missing, unreadable,
    /// or not a directory. Unreadable entries encountered during traversal
    /// are skipped with a warning instead of failing the walk.
    pub fn new(root: &Path) -> Result<Self, WatcherError> {
        let entries = fs::read_dir(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            dirs: vec![DirFrame {
                rel: PathBuf::new(),
                entries,
            }],
        })
    }

    /// Returns the project root this cursor walks.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// True when no directory frames remain to traverse.
    pub fn is_finished(&self) -> bool {
        self.dirs.is_empty()
    }

    /// Returns up to `batch_size` eligible project-relative paths.
    ///
    /// Directories are descended only when [`Filter::should_enter_dir`] allows
    /// them. Regular files and symlinks (including broken symlinks) are yielded
    /// when [`Filter::should_track`] accepts them; other entry types are
    /// skipped. An empty result means the walk is complete.
    pub fn next_batch(&mut self, filter: &Filter, batch_size: usize) -> Vec<PathBuf> {
        let mut batch = Vec::new();
        while batch.len() < batch_size {
            let Some((rel, file_type)) = self.next_entry() else {
                break;
            };
            self.visit_entry(rel, file_type, filter, &mut batch);
        }
        batch
    }

    /// Classifies and records one directory entry.
    fn visit_entry(
        &mut self,
        rel: PathBuf,
        file_type: io::Result<FileType>,
        filter: &Filter,
        batch: &mut Vec<PathBuf>,
    ) {
        let file_type = match file_type {
            Ok(file_type) => file_type,
            Err(err) => {
                warn_skipped("entry", &self.root.join(&rel), &err);
                return;
            }
        };

        if file_type.is_dir() {
            self.enter_dir(rel, filter);
        } else if (file_type.is_file() || file_type.is_symlink()) && filter.should_track(&rel) {
            batch.push(rel);
        }
    }

    /// Descends into `rel` when the filter permits and the directory opens.
    fn enter_dir(&mut self, rel: PathBuf, filter: &Filter) {
        if !filter.should_enter_dir(&rel) {
            return;
        }
        let abs = self.root.join(&rel);
        match fs::read_dir(&abs) {
            Ok(entries) => self.dirs.push(DirFrame { rel, entries }),
            Err(err) => warn_skipped("directory", &abs, &err),
        }
    }

    /// Pulls the next entry from the stack, popping exhausted directories.
    fn next_entry(&mut self) -> Option<(PathBuf, io::Result<FileType>)> {
        loop {
            match self.pull() {
                Pull::Entry { rel, file_type } => return Some((rel, file_type)),
                Pull::Retry => continue,
                Pull::Pop => {
                    self.dirs.pop();
                }
                Pull::Empty => return None,
            }
        }
    }

    /// Reads one item from the current directory frame without mutating the
    /// stack, so borrows of the frame end before any push/pop.
    fn pull(&mut self) -> Pull {
        let Some(frame) = self.dirs.last_mut() else {
            return Pull::Empty;
        };
        match frame.entries.next() {
            Some(Ok(entry)) => {
                let rel = join_relative(&frame.rel, &entry.file_name());
                Pull::Entry {
                    rel,
                    file_type: entry.file_type(),
                }
            }
            Some(Err(err)) => {
                let dir = self.root.join(&frame.rel);
                warn_skipped("directory entry", &dir, &err);
                Pull::Retry
            }
            None => Pull::Pop,
        }
    }
}

/// Joins a directory-relative path and entry name without introducing a
/// leading separator for root entries.
fn join_relative(dir: &Path, name: &OsStr) -> PathBuf {
    if dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

/// Logs one warning for a path skipped during traversal.
fn warn_skipped(kind: &str, path: &Path, err: &io::Error) {
    eprintln!(
        "Warning: skipping unreadable {} {}: {}",
        kind,
        path.display(),
        err
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WatchSettings;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    fn settings(force: bool, unignored: &[&str]) -> WatchSettings {
        WatchSettings {
            force_watch_gitignore: force,
            unignored_dirs: unignored.iter().map(|dir| dir.to_string()).collect(),
        }
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive_to_both_fields() {
        let base = settings(false, &["target", "dist"]);
        assert_eq!(
            scan_fingerprint(&base),
            scan_fingerprint(&settings(false, &["dist", "target"]))
        );
        assert_ne!(
            scan_fingerprint(&base),
            scan_fingerprint(&settings(true, &["target", "dist"]))
        );
        assert_ne!(
            scan_fingerprint(&base),
            scan_fingerprint(&settings(false, &["target"]))
        );
        assert_ne!(
            scan_fingerprint(&settings(false, &["a", "b"])),
            scan_fingerprint(&settings(false, &["a;b"]))
        );
    }

    #[test]
    fn marker_matches_only_exact_current_fingerprint() {
        let current = settings(false, &["target"]);
        let marker = scan_fingerprint(&current);
        assert!(scan_marker_matches(Some(&marker), &current));
        assert!(!scan_marker_matches(None, &current));
        assert!(!scan_marker_matches(
            Some(&marker),
            &settings(false, &["target", "dist"])
        ));
    }

    /// Collects every batch until exhaustion, asserting batch bounds and
    /// exactly-once delivery.
    fn collect_paths(root: &Path, filter: &Filter, batch_size: usize) -> BTreeSet<PathBuf> {
        assert!(batch_size > 0, "batch size must be positive");
        let mut cursor = ScanCursor::new(root).expect("open scan cursor");
        let mut seen = BTreeSet::new();
        loop {
            let batch = cursor.next_batch(filter, batch_size);
            if batch.is_empty() {
                break;
            }
            assert!(
                batch.len() <= batch_size,
                "batch of {} exceeded limit {}",
                batch.len(),
                batch_size
            );
            for path in batch {
                assert!(seen.insert(path.clone()), "duplicate path: {:?}", path);
            }
        }
        assert!(cursor.is_finished(), "cursor must finish after empty batch");
        seen
    }

    fn write_fixture(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent dirs");
        }
        fs::write(path, content).expect("write fixture file");
    }

    /// Shared real-tree fixture for watcher/scanner parity checks.
    struct SharedFixture {
        temp: TempDir,
        candidates: Vec<PathBuf>,
    }

    impl SharedFixture {
        fn new() -> Self {
            let temp = TempDir::new().expect("create fixture temp dir");
            let mut fixture = Self {
                temp,
                candidates: Vec::new(),
            };
            fixture.add(
                ".gitignore",
                "*.log\n!important.log\ndata/\n/nested-cache/\n*.tmp\n",
            );
            fixture.add("README.md", "# readme\n");
            fixture.add("src/main.rs", "fn main() {}\n");
            fixture.add("src/nested/deep.txt", "deep\n");
            fixture.add(".env", "KEY=value\n");
            fixture.add(".hidden", "secret\n");
            fixture.add(".hidden_dir/visible.txt", "hidden parent\n");
            fixture.add("logs/debug.log", "debug\n");
            fixture.add("logs/important.log", "keep\n");
            fixture.add("data/skip.txt", "data\n");
            fixture.add("data/nested/more.txt", "more data\n");
            fixture.add("nested-cache/out.txt", "cache\n");
            fixture.add("nested/drop.tmp", "tmp\n");
            fixture.add("nested/keep.txt", "keep\n");
            fixture.add("node_modules/pkg/index.js", "js\n");
            fixture.add("target/debug/app.rs", "target\n");
            fixture.add("image.png", "fake png\n");
            fixture.add("libfoo.rlib", "fake rlib\n");
            fixture.add("icon.svg", "<svg/>\n");
            fixture.add(".git/hooks/pre-commit", "#!/bin/sh\n");
            fixture.add(".git/hooks/nested/deeper.sh", "#!/bin/sh\n");
            fixture.add(".git/hooks-evil/bad.sh", "#!/bin/sh\n");
            fixture.add(".git/config", "[core]\n");
            fixture.add(".git/info/exclude", "*.bak\n");
            fixture.add(".git/objects/ab/cdef", "blob\n");
            fixture.add(".git/refs/heads/main", "ref\n");
            fixture.add(".git/index", "index\n");
            #[cfg(unix)]
            fixture.add_symlinks();
            fixture
        }

        fn root(&self) -> &Path {
            self.temp.path()
        }

        fn add(&mut self, rel: &str, content: &str) {
            write_fixture(self.root(), rel, content);
            self.candidates.push(PathBuf::from(rel));
        }

        #[cfg(unix)]
        fn add_symlinks(&mut self) {
            let root = self.root();
            std::os::unix::fs::symlink("src/main.rs", root.join("link-to-file.txt"))
                .expect("symlink to file");
            std::os::unix::fs::symlink("src", root.join("link-to-src"))
                .expect("symlink to directory");
            std::os::unix::fs::symlink("missing-target", root.join("broken-link.txt"))
                .expect("broken symlink");
            std::os::unix::fs::symlink("src/main.rs", root.join("link.png"))
                .expect("ignored-extension symlink");
            for rel in [
                "link-to-file.txt",
                "link-to-src",
                "broken-link.txt",
                "link.png",
            ] {
                self.candidates.push(PathBuf::from(rel));
            }
        }
    }

    #[test]
    fn cursor_and_filter_agree_on_shared_fixture() {
        let fixture = SharedFixture::new();
        let cases = [
            ("default", settings(false, &[])),
            ("force", settings(true, &[])),
            ("unignore target", settings(false, &["target"])),
            ("unignore hooks", settings(false, &[".git/hooks"])),
            (
                "unignore info and config",
                settings(false, &[".git/info/exclude", ".git/config"]),
            ),
            (
                "force + target + hooks",
                settings(true, &["target", ".git/hooks"]),
            ),
        ];

        for (name, watch_settings) in cases {
            let filter = Filter::new(fixture.root(), watch_settings).expect("build filter");
            let actual = collect_paths(fixture.root(), &filter, 2);
            // Live watcher events pass absolute paths; assert the cursor
            // matches that exact predicate, not just relative-path lookups.
            let expected: BTreeSet<PathBuf> = fixture
                .candidates
                .iter()
                .filter(|path| filter.should_track(&fixture.root().join(path)))
                .cloned()
                .collect();
            assert_eq!(actual, expected, "parity mismatch for case '{name}'");
            assert!(!actual.contains(Path::new("link-to-src/main.rs")));
            assert!(!actual.contains(Path::new("link-to-src/nested/deep.txt")));
        }
    }

    #[test]
    fn gitignore_directory_and_negation_rules() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        write_fixture(
            root,
            ".gitignore",
            "*.log\n!important.log\ndata/\n/nested/cache/\nnested/*.tmp\n",
        );
        let files = [
            "logs/debug.log",
            "logs/important.log",
            "data/keep.txt",
            "nested/cache/out.txt",
            "nested/keep.txt",
            "nested/drop.tmp",
            "src/main.rs",
        ];
        for file in files {
            write_fixture(root, file, "x\n");
        }

        let default_filter = Filter::new(root, settings(false, &[])).expect("default filter");
        assert!(!default_filter.should_enter_dir(Path::new("data")));
        assert!(!default_filter.should_enter_dir(Path::new("nested/cache")));
        assert!(default_filter.should_enter_dir(Path::new("nested")));
        let expected_default: BTreeSet<PathBuf> = [
            ".gitignore",
            "logs/important.log",
            "nested/keep.txt",
            "src/main.rs",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(collect_paths(root, &default_filter, 2), expected_default);

        let forced_filter = Filter::new(root, settings(true, &[])).expect("forced filter");
        assert!(forced_filter.should_enter_dir(Path::new("data")));
        assert!(forced_filter.should_enter_dir(Path::new("nested/cache")));
        let expected_forced: BTreeSet<PathBuf> = std::iter::once(".gitignore")
            .chain(files)
            .map(PathBuf::from)
            .collect();
        assert_eq!(collect_paths(root, &forced_filter, 2), expected_forced);
    }

    #[test]
    fn batch_size_bounds_and_yields_all_paths_once() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        for rel in ["a.txt", "b/c.txt", "b/d/e.txt", "f.txt", "g.txt"] {
            write_fixture(root, rel, "content\n");
        }
        let filter = Filter::new(root, settings(false, &[])).expect("build filter");
        let mut cursor = ScanCursor::new(root).expect("open cursor");
        assert_eq!(cursor.root(), root);

        let mut batch_lengths = Vec::new();
        let mut seen = BTreeSet::new();
        loop {
            let batch = cursor.next_batch(&filter, 2);
            if batch.is_empty() {
                break;
            }
            batch_lengths.push(batch.len());
            for path in batch {
                assert!(seen.insert(path), "path yielded twice");
            }
        }
        assert_eq!(batch_lengths, vec![2, 2, 1]);
        assert_eq!(seen.len(), 5);
        assert!(cursor.is_finished());

        let mut zero_cursor = ScanCursor::new(root).expect("open cursor");
        assert!(zero_cursor.next_batch(&filter, 0).is_empty());
        assert!(!zero_cursor.is_finished());
        assert_eq!(zero_cursor.next_batch(&filter, 10).len(), 5);
    }

    #[test]
    fn missing_and_non_directory_roots_are_errors() {
        let temp = TempDir::new().expect("create temp dir");
        assert!(ScanCursor::new(&temp.path().join("missing")).is_err());

        let file = temp.path().join("not-a-dir");
        fs::write(&file, "x").expect("write root file");
        assert!(ScanCursor::new(&file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_yielded_without_descending() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        write_fixture(root, "real/target.txt", "target\n");
        write_fixture(root, "file.txt", "file\n");
        std::os::unix::fs::symlink("real", root.join("link-dir")).expect("symlink dir");
        std::os::unix::fs::symlink("file.txt", root.join("link-file.txt")).expect("symlink file");
        std::os::unix::fs::symlink("nowhere", root.join("broken.txt")).expect("broken symlink");

        let filter = Filter::new(root, settings(false, &[])).expect("build filter");
        let actual = collect_paths(root, &filter, 2);
        let expected: BTreeSet<PathBuf> = [
            "broken.txt",
            "file.txt",
            "link-dir",
            "link-file.txt",
            "real/target.txt",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(actual, expected);
        assert!(!actual.contains(Path::new("link-dir/target.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_skipped() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;

        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        write_fixture(root, "ok.txt", "ok\n");

        let fifo_path = root.join("fifo.txt");
        let c_path = std::ffi::CString::new(fifo_path.as_os_str().as_bytes())
            .expect("path has no nul bytes");
        // SAFETY: c_path is a valid NUL-terminated path within the temp dir.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let _listener = UnixListener::bind(root.join("socket.txt")).expect("bind unix socket");

        let filter = Filter::new(root, settings(false, &[])).expect("build filter");
        let actual = collect_paths(root, &filter, 2);
        let expected: BTreeSet<PathBuf> = std::iter::once(PathBuf::from("ok.txt")).collect();
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_is_skipped_and_walk_continues() {
        use std::os::unix::fs::PermissionsExt;

        if is_root() {
            return;
        }
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        write_fixture(root, "good/ok.txt", "ok\n");
        write_fixture(root, "locked/secret.txt", "secret\n");
        write_fixture(root, "top.txt", "top\n");
        write_fixture(root, "unreadable-file.txt", "body\n");

        let locked_dir = root.join("locked");
        let unreadable_file = root.join("unreadable-file.txt");
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000))
            .expect("chmod locked dir");
        fs::set_permissions(&unreadable_file, fs::Permissions::from_mode(0o000))
            .expect("chmod unreadable file");

        let filter = Filter::new(root, settings(false, &[])).expect("build filter");
        let actual = collect_paths(root, &filter, 2);

        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755))
            .expect("restore locked dir");
        fs::set_permissions(&unreadable_file, fs::Permissions::from_mode(0o644))
            .expect("restore unreadable file");

        let expected: BTreeSet<PathBuf> = ["good/ok.txt", "top.txt", "unreadable-file.txt"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_root_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        if is_root() {
            return;
        }
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path().join("locked-root");
        fs::create_dir(&root).expect("create locked root");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).expect("chmod locked root");

        let result = ScanCursor::new(&root);

        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("restore locked root");
        assert!(result.is_err(), "unreadable root must fail cursor creation");
    }

    #[test]
    fn hidden_files_follow_force_watch_gitignore() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        for rel in [".hidden", ".env", ".gitignore", ".envrc", "visible.txt"] {
            write_fixture(root, rel, "x\n");
        }

        let default_filter = Filter::new(root, settings(false, &[])).expect("default filter");
        let expected_default: BTreeSet<PathBuf> = [".env", ".gitignore", "visible.txt"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(collect_paths(root, &default_filter, 2), expected_default);

        let forced_filter = Filter::new(root, settings(true, &[])).expect("forced filter");
        let expected_forced: BTreeSet<PathBuf> =
            [".env", ".envrc", ".gitignore", ".hidden", "visible.txt"]
                .into_iter()
                .map(PathBuf::from)
                .collect();
        assert_eq!(collect_paths(root, &forced_filter, 2), expected_forced);
    }

    #[test]
    fn ignored_dirs_and_binary_extensions_are_skipped() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        for rel in [
            "image.png",
            "lib.rlib",
            "doc.pdf",
            "src/keep.rs",
            "node_modules/x.js",
            "target/out.rs",
            "build/out.rs",
            "dist/out.js",
            "__pycache__/x.py",
        ] {
            write_fixture(root, rel, "x\n");
        }

        let default_filter = Filter::new(root, settings(false, &[])).expect("default filter");
        let expected_default: BTreeSet<PathBuf> =
            std::iter::once(PathBuf::from("src/keep.rs")).collect();
        assert_eq!(collect_paths(root, &default_filter, 2), expected_default);

        let target_filter = Filter::new(root, settings(false, &["target"])).expect("target filter");
        let expected_target: BTreeSet<PathBuf> = ["src/keep.rs", "target/out.rs"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(collect_paths(root, &target_filter, 2), expected_target);
    }

    #[test]
    fn git_allowlist_controls_git_traversal() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        for rel in [
            ".git/hooks/pre-commit",
            ".git/hooks/nested/deep.sh",
            ".git/config",
            ".git/info/exclude",
            ".git/objects/ab/cd",
            ".git/refs/heads/main",
        ] {
            write_fixture(root, rel, "x\n");
        }

        let default_filter = Filter::new(root, settings(false, &[])).expect("default filter");
        assert!(collect_paths(root, &default_filter, 2).is_empty());

        let hooks_filter =
            Filter::new(root, settings(false, &[".git/hooks"])).expect("hooks filter");
        let expected_hooks: BTreeSet<PathBuf> =
            [".git/hooks/nested/deep.sh", ".git/hooks/pre-commit"]
                .into_iter()
                .map(PathBuf::from)
                .collect();
        assert_eq!(collect_paths(root, &hooks_filter, 2), expected_hooks);

        let info_filter =
            Filter::new(root, settings(false, &[".git/info/exclude"])).expect("info filter");
        let expected_info: BTreeSet<PathBuf> =
            std::iter::once(PathBuf::from(".git/info/exclude")).collect();
        assert_eq!(collect_paths(root, &info_filter, 2), expected_info);

        let bare_git_filter =
            Filter::new(root, settings(false, &[".git"])).expect("bare git filter");
        assert!(collect_paths(root, &bare_git_filter, 2).is_empty());
    }

    #[test]
    fn allowlisted_git_paths_remain_reachable_when_gitignored() {
        let temp = TempDir::new().expect("create temp dir");
        let root = temp.path();
        write_fixture(root, ".gitignore", ".git/\nhooks/\n");
        write_fixture(root, ".git/hooks/pre-commit", "#!/bin/sh\n");
        let filter = Filter::new(root, settings(false, &[".git/hooks"])).expect("hooks filter");
        assert!(filter.should_enter_dir(Path::new(".git")));
        assert!(filter.should_enter_dir(Path::new(".git/hooks")));
        let actual = collect_paths(root, &filter, 2);
        assert!(actual.contains(Path::new(".git/hooks/pre-commit")));
    }
}
