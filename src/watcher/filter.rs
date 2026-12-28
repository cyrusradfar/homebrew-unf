//! Path filtering for the filesystem watcher.
//!
//! This module provides efficient filtering of filesystem paths to determine
//! which files should be tracked by the flight recorder. It combines hardcoded
//! ignore rules with .gitignore pattern matching to skip binary files, build
//! artifacts, and other non-trackable content.
//!
//! The filtering logic follows the SUPER principle: side effects (reading
//! .gitignore from disk) happen only at construction time. The `should_track`
//! method is a pure query against cached rules.
//!
//! A project can adjust filtering via the [`WatchSettings`] passed to
//! [`Filter::new`]:
//! - `force_watch_gitignore` opts out of .gitignore and hidden-file
//!   filtering. A per-project override for cases where the interesting files
//!   are exactly the ignored ones (e.g. `.env.local`, gitignored scratch
//!   directories).
//! - `unignored_dirs` opts specific hardcoded-excluded directories (e.g.
//!   `target`) back into tracking. It can also carry `.git`-rooted paths
//!   (`.git/hooks`, `.git/config`, `.git/info/exclude` — see
//!   `GIT_RECORDABLE_PATHS`); everything else under `.git`, including the
//!   object store, is refused unconditionally.
//!
//! `should_track` re-checks a `.git` entry against `GIT_RECORDABLE_PATHS`
//! itself rather than trusting `unignored_dirs` — a hand-edited settings
//! file can never widen access to `.git` beyond the allowlist. Extension
//! rules and downstream magic-number binary detection are unaffected by
//! either setting.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ignore::gitignore::GitignoreBuilder;

use crate::error::WatcherError;
use crate::types::WatchSettings;

pub use super::filter_rules::parse_unignore_dir;

/// Directories that are excluded by default, regardless of .gitignore rules.
///
/// These are common directories containing build artifacts, dependencies,
/// and internal state that should not be part of the flight recorder. All
/// but `.git` can be opted back into tracking per-project, as a bare name,
/// via `WatchSettings::unignored_dirs`. `.git` is permanently excluded as a
/// whole directory; specific paths inside it can be opted back in via
/// `.git`-rooted entries in `unignored_dirs` — see `GIT_RECORDABLE_PATHS`
/// and the position-aware handling in `Filter::should_track`.
pub(super) const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    "dist",
    "build",
];

/// The one entry in `IGNORED_DIRS` that can never be lifted as a bare name:
/// a literal `.git` entry in `unignored_dirs` — hand-edited or otherwise —
/// never grants access to anything under it. Specific paths under `.git`
/// can still be recorded, but only via `.git`-rooted entries checked
/// against `GIT_RECORDABLE_PATHS`; see the position-aware handling at the
/// top of `Filter::should_track`.
pub(super) const PERMANENT_IGNORED_DIR: &str = ".git";

/// `.git`-rooted paths `--unignore-dir` may record, given as the remainder
/// after the `.git/` root (see [`parse_unignore_dir`]).
///
/// This is an **allowlist**, deliberately not a denylist. A denylist records
/// any *new* git internal by default as git evolves — it fails unsafe: a
/// future git version could add a sensitive file nobody has denylisted yet,
/// and it would be recorded before anyone noticed. An allowlist fails safe:
/// an unrecognised path is refused until someone deliberately adds it here.
///
/// Deliberately excluded, and why (see `docs/design/unignore-git-paths.md`
/// decision D2 for the full table):
/// - `objects` — git's object store. Measured at 2.4 GB in this repository
///   alone, and 57% of sampled loose objects evaded binary detection before
///   GP-01 — they would have been captured and line-diffed as text.
/// - `refs`, `HEAD`, `ORIG_HEAD`, `FETCH_HEAD`, `packed-refs` — restoring a
///   stale ref repoints the repository at the wrong commit.
/// - `index` — binary, and a stale index left behind by a restore is a
///   confusing broken state, not a recoverable one.
/// - `logs` — the reflog: high churn, no user-authored content.
/// - `modules` — nested submodule gitdirs; reaches into another
///   repository's internals through a path the user never named.
pub(super) const GIT_RECORDABLE_PATHS: &[&str] = &["hooks", "config", "info/exclude"];

/// Excluded directories, from `IGNORED_DIRS`, that exist as immediate
/// children of `project_root` and could be opted back into tracking with
/// `--unignore-dir`.
///
/// Performs a single `read_dir` of `project_root` — immediate children
/// only. A nested `packages/web/node_modules` is never reported; only the
/// project root's own contents are scanned. This is an I/O edge function,
/// not a pure query: call it at the CLI edge (`unf watch`, `unf status`),
/// never from `should_track`.
///
/// `.git` is deliberately omitted from the result. It exists in nearly
/// every repository, is not actionable (it can never be un-ignored — see
/// `PERMANENT_IGNORED_DIR`), and listing a permanently-excluded entry here
/// would train users to ignore the rest of the message.
///
/// Returned in `IGNORED_DIRS` order, not filesystem order, so output is
/// deterministic across runs. Values are `&'static str` borrowed from
/// `IGNORED_DIRS`, never allocated from the directory entry, so callers get
/// the canonical spelling.
///
/// Excluded directories present in the project root that this project still
/// does not record: the [`eligible_unignore_dirs`] result minus the names
/// the user opted into.
///
/// Pure — it takes the scan result rather than reading the disk itself, so
/// a caller that already has the scan does not pay for a second `read_dir`.
///
/// Lives here beside [`eligible_unignore_dirs`] because `unf watch` and
/// `unf status` both report this remainder and must agree on it. Two
/// private copies would be free to drift apart.
pub fn not_recorded_dirs<'a>(present: &[&'a str], unignored: &BTreeSet<String>) -> Vec<&'a str> {
    present
        .iter()
        .copied()
        .filter(|dir| !unignored.contains(*dir))
        .collect()
}

/// Returns an empty `Vec` if `project_root` cannot be read (missing,
/// unreadable, not a directory) rather than an error — this is a
/// discoverability aid, not a correctness check, and `unf watch` must not
/// fail because of it.
pub fn eligible_unignore_dirs(project_root: &Path) -> Vec<&'static str> {
    let entries = match std::fs::read_dir(project_root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let present: HashSet<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();

    IGNORED_DIRS
        .iter()
        .filter(|&&dir| dir != PERMANENT_IGNORED_DIR && present.contains(dir))
        .copied()
        .collect()
}

/// File extensions for binary and non-text files that should not be tracked.
///
/// The watcher only tracks text-based files. This list covers common binary
/// formats organized by category. SVG is intentionally excluded (it's text/XML).
const IGNORED_EXTENSIONS: &[&str] = &[
    // Images (raster)
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "tiff", "tif", "webp", "heic", "heif", "raw", "cr2",
    "nef", "arw", "dng", "psd", "xcf",
    // Images (vector) — SVG is text-based, keep tracking it
    "ai", "eps", // Video
    "mp4", "avi", "mkv", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "3gp", "ogv",
    // Audio
    "mp3", "wav", "flac", "aac", "ogg", "wma", "m4a", "opus", "aiff", "aif", "mid", "midi",
    // Archives & compressed
    "zip", "tar", "gz", "bz2", "xz", "7z", "rar", "zst", "lz4", "lzma", "cab", "iso", "dmg", "deb",
    "rpm", "snap", "appimage", // Executables & libraries
    "exe", "dll", "so", "dylib", "o", "a", "lib", "obj", "wasm", "elf", "bin", "com", "msi", "app",
    // Compiled/bytecode
    "pyc", "pyo", "class", "beam", "elc",
    // Rust build artifacts — .rlib starts with the ASCII `!<arch>\n` archive
    // header, which has no NUL in its first 16 bytes and isn't in
    // MAGIC_NUMBERS, so is_likely_binary alone would miss it (see the
    // rlib_header_not_caught_by_is_likely_binary test below)
    "rlib", "rmeta", "d", // Documents (binary)
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "pages",
    "numbers", "key", // Databases
    "sqlite", "sqlite3", "db", "mdb", "accdb", // Fonts
    "ttf", "otf", "woff", "woff2", "eot", // Data (binary)
    "parquet", "avro", "arrow", "protobuf", "msgpack", "npy", "npz", "h5", "hdf5",
    // Disk images & VMs
    "vmdk", "vdi", "qcow2", "vhd", "vhdx", // Certificates & keys (binary formats)
    "p12", "pfx", "jks", "der", // Other binary
    "swf", "fla", "blend", "fbx", "glb", "gltf",
];

/// Known binary file magic numbers (first bytes).
///
/// This is defense-in-depth: extension-based filtering is primary.
/// Magic number check catches extensionless binaries or mislabeled files.
const MAGIC_NUMBERS: &[&[u8]] = &[
    b"\x89PNG",            // PNG
    b"\xFF\xD8\xFF",       // JPEG
    b"GIF87a",             // GIF 87a
    b"GIF89a",             // GIF 89a
    b"PK\x03\x04",         // ZIP/DOCX/XLSX/JAR
    b"\x7FELF",            // ELF executable
    b"\xCF\xFA\xED\xFE",   // Mach-O (little-endian)
    b"\xFE\xED\xFA\xCF",   // Mach-O (big-endian)
    b"\xCA\xFE\xBA\xBE",   // Mach-O fat binary / Java class
    b"MZ",                 // DOS/PE executable
    b"%PDF",               // PDF
    b"\x1F\x8B",           // gzip
    b"BZh",                // bzip2
    b"\xFD7zXZ\x00",       // xz
    b"7z\xBC\xAF\x27\x1C", // 7-Zip
    b"Rar!\x1A\x07",       // RAR
    b"\x28\xB5\x2F\xFD",   // Zstandard
    b"SQLite format 3",    // SQLite
    b"RIFF",               // WAV/AVI/WebP
    b"\x00\x00\x01\x00",   // ICO
    b"OggS",               // OGG
    b"fLaC",               // FLAC
    b"ID3",                // MP3 with ID3 tag
    b"\xFF\xFB",           // MP3 frame sync
    b"\xFF\xF3",           // MP3 frame sync
    // Zlib stream headers: 78 01 (no/low compression), 78 9C (default
    // compression), 78 DA (best compression). A loose git object is a raw
    // zlib stream with no other container, so it carries one of these three
    // bytes-pairs and nothing else recognisable. Measured on this repo: 171
    // of 299 sampled loose objects (57%) have no NUL in their first 16 bytes
    // and matched no existing entry here, so is_likely_binary returned false
    // and they were treated as text. The gap applies to any loose object
    // anywhere on disk, not only inside .git. False positives are
    // implausible: a text file beginning `x` followed by a high control byte
    // is not valid UTF-8 prose.
    b"\x78\x01", // zlib, no/low compression
    b"\x78\x9C", // zlib, default compression
    b"\x78\xDA", // zlib, best compression
];

/// Maximum bytes to check for magic number detection.
const MAGIC_READ_SIZE: usize = 16;

/// Checks if file content starts with a known binary magic number.
///
/// Pure function: takes a byte slice, returns bool. Checks for known binary
/// file signatures and NUL bytes in the first `MAGIC_READ_SIZE` bytes.
/// This is defense-in-depth: extension-based filtering is the primary mechanism.
pub fn is_likely_binary(header: &[u8]) -> bool {
    for magic in MAGIC_NUMBERS {
        if header.len() >= magic.len() && header.starts_with(magic) {
            return true;
        }
    }
    // Also check for NUL bytes in the first MAGIC_READ_SIZE bytes
    // (text files almost never contain NUL)
    let check_len = header.len().min(MAGIC_READ_SIZE);
    header[..check_len].contains(&0)
}

/// Path filter that caches .gitignore rules and provides fast path checking.
///
/// The filter is constructed once per project root and used to check every
/// filesystem event. It combines multiple filtering strategies:
/// - Hardcoded directory exclusions (e.g., node_modules, .git)
/// - Hardcoded file extension exclusions (e.g., .png, .exe)
/// - .gitignore pattern matching (if .gitignore is present and not overridden)
/// - Hidden file filtering (with exceptions for .env files, unless overridden)
pub struct Filter {
    /// Parsed .gitignore rules, if a .gitignore file was found and loaded.
    /// Always `None` when `settings.force_watch_gitignore` is true.
    gitignore: Option<ignore::gitignore::Gitignore>,
    /// The root directory this filter was created for.
    project_root: PathBuf,
    /// Per-project overrides this filter was constructed with.
    settings: WatchSettings,
}

/// Where a path sits relative to a `.git` directory, as classified by
/// [`Filter::git_scope`] for rule 1 of [`Filter::should_track`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum GitScope {
    /// No `.git` component in the path.
    OutsideGit,
    /// Inside `.git`, on an allowlisted path the project opted into.
    Recordable,
    /// Inside `.git`, and refused: the object store, refs, everything not
    /// covered by an opted-in `GIT_RECORDABLE_PATHS` entry.
    ExcludedGitInternals,
}

impl GitScope {
    /// True when `.gitignore` rules apply to this path.
    ///
    /// Git never applies `.gitignore` to anything under `.git` — those
    /// rules govern the working tree only — so applying them to a
    /// recordable `.git` path would be wrong on git's own terms. It would
    /// also silently defeat the opt-in: a repository whose `.gitignore`
    /// happens to carry a `config` or `hooks/` rule would make
    /// `--unignore-dir .git/config` record nothing, while `unf watch`
    /// cheerfully confirmed it was recording. The allowlist in rule 1 is
    /// what bounds a recordable `.git` path, and it has already run.
    fn honors_gitignore(self) -> bool {
        !matches!(self, GitScope::Recordable)
    }
}

impl Filter {
    /// Create a new filter rooted at the given project directory.
    ///
    /// When `settings.force_watch_gitignore` is false (the default),
    /// automatically loads .gitignore if present. If the .gitignore file
    /// cannot be read or parsed, returns an error. If no .gitignore exists,
    /// the filter will still work using hardcoded rules only.
    ///
    /// When `settings.force_watch_gitignore` is true, .gitignore is not
    /// loaded at all — `should_track` never consults it, and a malformed
    /// .gitignore cannot fail construction. Hidden files are also no longer
    /// skipped. Hardcoded directory/extension rules and magic-number binary
    /// detection are unaffected by this flag.
    ///
    /// `settings.unignored_dirs` is stored verbatim and consulted by
    /// `should_track`; it has no effect on construction.
    ///
    /// # Errors
    ///
    /// Returns [`WatcherError`] if:
    /// - The project root is not a valid directory
    /// - A .gitignore file exists but cannot be parsed (only possible when
    ///   `settings.force_watch_gitignore` is false)
    pub fn new(project_root: &Path, settings: WatchSettings) -> Result<Self, WatcherError> {
        let gitignore = if settings.force_watch_gitignore {
            None
        } else {
            let gitignore_path = project_root.join(".gitignore");
            if gitignore_path.exists() {
                let mut builder = GitignoreBuilder::new(project_root);
                if let Some(err) = builder.add(&gitignore_path) {
                    return Err(WatcherError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Failed to parse .gitignore: {}", err),
                    )));
                }
                match builder.build() {
                    Ok(gi) => Some(gi),
                    Err(err) => {
                        return Err(WatcherError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("Failed to build gitignore matcher: {}", err),
                        )))
                    }
                }
            } else {
                None
            }
        };

        Ok(Self {
            gitignore,
            project_root: project_root.to_path_buf(),
            settings,
        })
    }

    /// Returns the settings this filter was constructed with.
    pub fn settings(&self) -> &WatchSettings {
        &self.settings
    }

    /// True when the loaded `.gitignore` also excludes `dir`, so lifting
    /// `IGNORED_DIRS`'s built-in exclusion via `--unignore-dir` alone will
    /// not record anything inside it (rule 3 in `should_track` still drops
    /// it). Needed for the `unf watch` warning that `--unignore-dir target`
    /// alone does nothing on a typical Rust project.
    ///
    /// Matches `dir` as a directory, not a file — `.gitignore` patterns
    /// like `/target/` only match directory-mode lookups, and passing
    /// `is_dir: false` to the `ignore` crate's matcher would silently miss
    /// them.
    ///
    /// Always false when no `.gitignore` is loaded: either
    /// `settings.force_watch_gitignore` is set (the matcher is never
    /// built), or the project has no `.gitignore` file. A filter with
    /// nothing loaded cannot be shadowing anything.
    pub fn gitignore_shadows(&self, dir: &str) -> bool {
        match &self.gitignore {
            Some(gitignore) => gitignore.matched(dir, true).is_ignore(),
            None => false,
        }
    }

    /// Returns true if this path should be tracked by the flight recorder.
    ///
    /// **Precondition:** The caller must only pass file paths, not directory paths.
    /// This method assumes `path` is a file and does not check for directories.
    ///
    /// A path is tracked if it passes all of these checks:
    /// 1. No path component matches IGNORED_DIRS, unless that component is
    ///    in `settings.unignored_dirs` — except `.git`, which is never
    ///    matched as a bare name. A `.git` component instead opens a
    ///    position-aware check: the remainder of the path after it is
    ///    tracked only when it is covered by a `.git`-rooted entry in
    ///    `settings.unignored_dirs` that is independently re-checked here
    ///    against `GIT_RECORDABLE_PATHS` (e.g. `.git/hooks`, `.git/config`).
    ///    Everything else under `.git`, including the object store and
    ///    refs, is refused unconditionally, even if `unignored_dirs`
    ///    (which may be hand-edited) claims otherwise.
    /// 2. File extension is not in IGNORED_EXTENSIONS
    /// 3. If .gitignore is loaded, the path must not be ignored by it
    ///    (never loaded when `settings.force_watch_gitignore` is true)
    /// 4. Hidden files (starting with .) are skipped, except .env and .gitignore
    ///    files (skipped entirely when `settings.force_watch_gitignore` is true)
    pub fn should_track(&self, path: &Path) -> bool {
        let components = path_components(path);

        // 1. Path components against IGNORED_DIRS, with `.git` classified
        // by position rather than matched as a bare name.
        let git_scope = self.git_scope(&components);
        if git_scope == GitScope::ExcludedGitInternals {
            return false;
        }
        if self.has_ignored_dir_component(&components) {
            return false;
        }

        // 2. File extension against IGNORED_EXTENSIONS.
        if has_ignored_extension(path) {
            return false;
        }

        // 3. .gitignore rules, where they apply.
        if git_scope.honors_gitignore() && self.is_gitignored(path, false) {
            return false;
        }

        // 4. Hidden files, unless the project opted out of hidden-file
        // filtering, so dotfiles like .env.local are tracked.
        if !self.settings.force_watch_gitignore && is_filtered_hidden_file(path) {
            return false;
        }

        // Path passes all filters
        true
    }

    /// Returns true when directory traversal should descend into `path`.
    ///
    /// This is the directory counterpart to [`Filter::should_track`] and uses
    /// the same cached rules, so a baseline scan prunes exactly what the live
    /// watcher would ignore:
    /// - `IGNORED_DIRS` entries are refused unless opted in via
    ///   `unignored_dirs` (`.git` is handled by the allowlist below, never as
    ///   a bare un-ignore name).
    /// - `.git` and its ancestors up to an opted-in allowlisted path
    ///   (`.git/hooks`, `.git/config`, `.git/info/exclude`) are traversable;
    ///   everything else under `.git` is refused unconditionally.
    /// - `.gitignore` directory rules are honored outside `.git`, including
    ///   ancestor directory patterns and negation semantics.
    ///
    /// Hidden directories are not pruned here: `should_track` decides hidden
    /// status from the file name only, so pruning them would diverge from the
    /// watcher.
    pub fn should_enter_dir(&self, path: &Path) -> bool {
        let components = path_components(path);
        let git_scope = self.git_scope(&components);

        let is_git_ancestor = git_scope == GitScope::ExcludedGitInternals
            && self.is_git_allowlist_ancestor(&components);
        if git_scope == GitScope::ExcludedGitInternals && !is_git_ancestor {
            return false;
        }
        if self.has_ignored_dir_component(&components) {
            return false;
        }
        // Git never applies .gitignore under .git; allowlisted paths and
        // their ancestors must remain reachable even if a rule matches them.
        if git_scope == GitScope::OutsideGit && self.is_gitignored(path, true) {
            return false;
        }

        true
    }

    /// Rule 1's position-aware half: classifies where `components` sit
    /// relative to a `.git` directory.
    ///
    /// `.git` gets position-aware handling, unlike every other
    /// IGNORED_DIRS entry. A bare-name entry (`target`) matches any
    /// occurrence of that exact component, but a `.git` entry in
    /// unignored_dirs is a *path* (`.git/hooks`), not a name — it must
    /// match against what comes AFTER `.git` in the path, not the `.git`
    /// component itself. So: find the first `.git` component (wherever it
    /// occurs — a nested `.git`, e.g. `sub/.git/hooks/x`, is deliberately
    /// treated identically to a top-level one, so a nested repository's
    /// hooks obey the same allowlist rather than falling through
    /// unfiltered), take everything after it as the remainder, and report
    /// [`GitScope::Recordable`] only when that remainder is prefixed by an
    /// entry that is BOTH present in unignored_dirs AND independently
    /// re-checked here against GIT_RECORDABLE_PATHS. Matching is by
    /// component, never by string prefix, so `.git/hooks-evil/x` is never
    /// mistaken for a child of an allowed `.git/hooks`. A "prefixed by"
    /// match (not exact-length) is what lets children of an allowed
    /// directory, like `.git/hooks/nested/deeper.sh`, be tracked
    /// recursively.
    ///
    /// The GIT_RECORDABLE_PATHS re-check is deliberate, as a second layer
    /// on top of CLI validation (parse_unignore_dir). A hand-edited
    /// projects.json setting unignored_dirs to include ".git/objects" must
    /// not be able to make the daemon record git's object store —
    /// GIT_RECORDABLE_PATHS is consulted directly here, never assumed from
    /// what's already in unignored_dirs. Do not "simplify" this by
    /// trusting unignored_dirs alone.
    fn git_scope(&self, components: &[&str]) -> GitScope {
        let Some(git_idx) = components.iter().position(|&c| c == PERMANENT_IGNORED_DIR) else {
            return GitScope::OutsideGit;
        };

        let remainder = &components[git_idx + 1..];
        if self.git_path_allowed(remainder) {
            GitScope::Recordable
        } else {
            GitScope::ExcludedGitInternals
        }
    }

    /// True when `remainder` starts with an opted-in allowlisted `.git` path.
    fn git_path_allowed(&self, remainder: &[&str]) -> bool {
        GIT_RECORDABLE_PATHS.iter().any(|&allowed_path| {
            let allowed_parts: Vec<&str> = allowed_path.split('/').collect();
            remainder.starts_with(allowed_parts.as_slice())
                && self.git_recordable_enabled(allowed_path)
        })
    }

    /// True when this `.git` directory is an ancestor of an opted-in
    /// allowlisted path, so traversal must descend through it.
    fn is_git_allowlist_ancestor(&self, components: &[&str]) -> bool {
        let Some(git_idx) = components.iter().position(|&c| c == PERMANENT_IGNORED_DIR) else {
            return false;
        };
        let remainder = &components[git_idx + 1..];
        GIT_RECORDABLE_PATHS.iter().any(|&allowed_path| {
            let allowed_parts: Vec<&str> = allowed_path.split('/').collect();
            allowed_parts.starts_with(remainder) && self.git_recordable_enabled(allowed_path)
        })
    }

    /// True when `allowed_path` (a `GIT_RECORDABLE_PATHS` entry) was opted
    /// into via its `.git/`-prefixed `unignored_dirs` value.
    fn git_recordable_enabled(&self, allowed_path: &str) -> bool {
        self.settings
            .unignored_dirs
            .contains(&format!("{PERMANENT_IGNORED_DIR}/{allowed_path}"))
    }

    /// Rule 1's by-name half: true when any component is an IGNORED_DIRS
    /// entry the project has not opted back into via
    /// `settings.unignored_dirs`.
    ///
    /// `.git` components are excluded from this check — they are handled
    /// entirely by [`Filter::git_scope`], so a hand-edited bare ".git"
    /// entry in unignored_dirs can never be matched as an ordinary
    /// IGNORED_DIRS name.
    fn has_ignored_dir_component(&self, components: &[&str]) -> bool {
        components.iter().any(|&comp| {
            comp != PERMANENT_IGNORED_DIR
                && IGNORED_DIRS.contains(&comp)
                && !self.settings.unignored_dirs.contains(comp)
        })
    }

    /// Rule 3: true when a loaded `.gitignore` excludes `path`, directly or
    /// through any ignored ancestor — git never descends into an excluded
    /// directory, so a bare `/whtree/currentinstall` must cover nested files.
    ///
    /// `is_dir` selects directory-mode matching for `path` itself so
    /// directory-only patterns (e.g. `tmp/`) prune a directory; ancestors
    /// are always matched in directory mode.
    ///
    /// Always false when no `.gitignore` is loaded: either
    /// `settings.force_watch_gitignore` is set (the matcher is never
    /// built), or the project has no `.gitignore` file.
    fn is_gitignored(&self, path: &Path, is_dir: bool) -> bool {
        let Some(gitignore) = self.gitignore.as_ref() else {
            return false;
        };

        // Relative to project_root when under it; otherwise the matcher
        // handles the absolute path itself.
        let check_path = path.strip_prefix(&self.project_root).unwrap_or(path);

        gitignore.matched(check_path, is_dir).is_ignore()
            || check_path
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_os_str().is_empty())
                .any(|dir| gitignore.matched(dir, true).is_ignore())
    }
}

/// Extracts path components as string slices, skipping non-UTF-8 names and
/// root/prefix components that are not directory names (`RootDir` yields "/",
/// which never matches an ignored directory name).
fn path_components(path: &Path) -> Vec<&str> {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect()
}

/// Rule 2: true when the file extension is in IGNORED_EXTENSIONS
/// (case-insensitive). Paths with no extension, or a non-UTF-8 one, are
/// not filtered here.
fn has_ignored_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| IGNORED_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
}

/// Rule 4: true when the file name marks it hidden (a leading `.`) and it
/// is not one of the two hidden names always kept, `.gitignore` and
/// `.env`.
fn is_filtered_hidden_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') && name != ".gitignore" && name != ".env")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Builds a `WatchSettings` with just `force_watch_gitignore` set,
    /// `unignored_dirs` empty. Keeps existing test call sites terse.
    fn settings(force_watch_gitignore: bool) -> WatchSettings {
        WatchSettings {
            force_watch_gitignore,
            ..Default::default()
        }
    }

    /// Builds a `WatchSettings` with the given directory names un-ignored,
    /// `force_watch_gitignore` off.
    fn settings_with_unignored(dirs: &[&str]) -> WatchSettings {
        WatchSettings {
            unignored_dirs: dirs.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// Helper to create a test filter without .gitignore
    fn filter_without_gitignore() -> Filter {
        let temp = TempDir::new().expect("create temp dir");
        Filter::new(temp.path(), settings(false)).expect("create filter")
    }

    /// Helper to create a test filter with a .gitignore file
    fn filter_with_gitignore(
        gitignore_content: &str,
        force_watch_gitignore: bool,
    ) -> (Filter, TempDir) {
        let temp = TempDir::new().expect("create temp dir");
        let gitignore_path = temp.path().join(".gitignore");
        fs::write(&gitignore_path, gitignore_content).expect("write .gitignore");
        let filter =
            Filter::new(temp.path(), settings(force_watch_gitignore)).expect("create filter");
        (filter, temp)
    }

    #[test]
    fn filter_creation_without_gitignore() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(false));
        assert!(filter.is_ok());
        assert!(filter.unwrap().gitignore.is_none());
    }

    #[test]
    fn filter_creation_with_gitignore() {
        let temp = TempDir::new().expect("create temp dir");
        let gitignore_path = temp.path().join(".gitignore");
        fs::write(&gitignore_path, "*.log\n").expect("write .gitignore");
        let filter = Filter::new(temp.path(), settings(false));
        assert!(filter.is_ok());
        assert!(filter.unwrap().gitignore.is_some());
    }

    #[test]
    fn ignored_directories_in_path() {
        let filter = filter_without_gitignore();
        assert!(!filter.should_track(Path::new("/project/node_modules/file.js")));
        assert!(!filter.should_track(Path::new("/project/.git/config")));
        assert!(!filter.should_track(Path::new("/project/target/debug/binary")));
        assert!(!filter.should_track(Path::new("/project/__pycache__/cache.pyc")));
    }

    #[test]
    fn ignored_extensions() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        // Create test files
        let png_path = temp.path().join("image.png");
        let exe_path = temp.path().join("binary.exe");
        let sqlite_path = temp.path().join("data.sqlite");

        fs::write(&png_path, b"fake png").expect("write png");
        fs::write(&exe_path, b"fake exe").expect("write exe");
        fs::write(&sqlite_path, b"fake db").expect("write sqlite");

        assert!(!filter.should_track(&png_path));
        assert!(!filter.should_track(&exe_path));
        assert!(!filter.should_track(&sqlite_path));
    }

    #[test]
    fn case_insensitive_extension_matching() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        let upper_png = temp.path().join("IMAGE.PNG");
        let mixed_jpg = temp.path().join("photo.JpG");

        fs::write(&upper_png, b"fake").expect("write upper png");
        fs::write(&mixed_jpg, b"fake").expect("write mixed jpg");

        assert!(!filter.should_track(&upper_png));
        assert!(!filter.should_track(&mixed_jpg));
    }

    #[test]
    fn unfudged_storage_is_centralized() {
        // With centralized storage, .unfudged no longer exists in the project dir.
        // The filter doesn't need to exclude it from IGNORED_DIRS anymore.
        let filter = filter_without_gitignore();
        // .git is still ignored
        assert!(!filter.should_track(Path::new("/project/.git/config")));
        // node_modules is still ignored
        assert!(!filter.should_track(Path::new("/project/node_modules/pkg.json")));
    }

    #[test]
    fn normal_text_files_pass_through() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        let rs_file = temp.path().join("main.rs");
        let js_file = temp.path().join("app.js");
        let txt_file = temp.path().join("notes.txt");
        let md_file = temp.path().join("README.md");

        fs::write(&rs_file, b"fn main() {}").expect("write rs");
        fs::write(&js_file, b"console.log()").expect("write js");
        fs::write(&txt_file, b"notes").expect("write txt");
        fs::write(&md_file, b"# Title").expect("write md");

        assert!(filter.should_track(&rs_file));
        assert!(filter.should_track(&js_file));
        assert!(filter.should_track(&txt_file));
        assert!(filter.should_track(&md_file));
    }

    #[test]
    fn hidden_files_filtered_except_env() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        let hidden = temp.path().join(".hidden");
        let env_file = temp.path().join(".env");
        let gitignore = temp.path().join(".gitignore");

        fs::write(&hidden, b"secret").expect("write hidden");
        fs::write(&env_file, b"KEY=value").expect("write env");
        fs::write(&gitignore, b"*.log").expect("write gitignore");

        assert!(!filter.should_track(&hidden));
        assert!(filter.should_track(&env_file));
        assert!(filter.should_track(&gitignore));
    }

    #[test]
    fn gitignore_patterns_respected() {
        let (filter, temp) = filter_with_gitignore("*.log\ntmp/\nsecret.txt\n", false);

        let log_file = temp.path().join("debug.log");
        let secret = temp.path().join("secret.txt");
        let normal = temp.path().join("code.rs");

        fs::write(&log_file, b"logs").expect("write log");
        fs::write(&secret, b"secret").expect("write secret");
        fs::write(&normal, b"code").expect("write normal");

        assert!(!filter.should_track(&log_file));
        assert!(!filter.should_track(&secret));
        assert!(filter.should_track(&normal));
    }

    #[test]
    fn gitignore_with_negation_patterns() {
        let (filter, temp) = filter_with_gitignore("*.log\n!important.log\n", false);

        let normal_log = temp.path().join("debug.log");
        let important_log = temp.path().join("important.log");

        fs::write(&normal_log, b"logs").expect("write normal log");
        fs::write(&important_log, b"important").expect("write important log");

        assert!(!filter.should_track(&normal_log));
        assert!(filter.should_track(&important_log));
    }

    #[test]
    fn gitignore_directory_patterns() {
        let (filter, temp) = filter_with_gitignore("tmp/\n", false);

        let tmp_dir = temp.path().join("tmp");
        fs::create_dir(&tmp_dir).expect("create tmp dir");
        let tmp_file = tmp_dir.join("file.txt");
        fs::write(&tmp_file, b"data").expect("write file");

        // The file should be ignored because it's in tmp/
        assert!(!filter.should_track(&tmp_file));
    }

    /// Regression test for issue #7: a bare directory pattern (no trailing
    /// slash, no wildcard) must exclude files nested several levels below
    /// it, as git does. Only the immediate parent used to be checked, so
    /// `/whtree/currentinstall` let `whtree/currentinstall/cache/x.js`
    /// through while `/whtree/currentinstall/*` did not.
    #[test]
    fn gitignore_bare_directory_pattern_covers_nested_files() {
        let (filter, temp) = filter_with_gitignore("/whtree/currentinstall\n", false);

        let nested_dir = temp.path().join("whtree/currentinstall/cache.typescript");
        fs::create_dir_all(&nested_dir).expect("create nested dir");
        let nested_file = nested_dir.join("bc82dc60.js");
        fs::write(&nested_file, b"js").expect("write nested file");

        let direct_file = temp.path().join("whtree/currentinstall/direct.js");
        fs::write(&direct_file, b"js").expect("write direct file");

        let sibling = temp.path().join("whtree/other.js");
        fs::write(&sibling, b"js").expect("write sibling");

        assert!(!filter.should_track(&nested_file));
        assert!(!filter.should_track(&direct_file));
        assert!(filter.should_track(&sibling));
    }

    /// A trailing-slash directory pattern must likewise reach past the
    /// immediate child directory.
    #[test]
    fn gitignore_directory_pattern_covers_deeply_nested_files() {
        let (filter, temp) = filter_with_gitignore("tmp/\n", false);

        let deep_dir = temp.path().join("tmp/a/b/c");
        fs::create_dir_all(&deep_dir).expect("create deep dir");
        let deep_file = deep_dir.join("file.txt");
        fs::write(&deep_file, b"data").expect("write file");

        assert!(!filter.should_track(&deep_file));
    }

    #[test]
    fn forced_filter_tracks_gitignored_files() {
        let (filter, temp) = filter_with_gitignore("*.log\ntmp/\n", true);

        let log_file = temp.path().join("debug.log");
        fs::write(&log_file, b"logs").expect("write log");

        let tmp_dir = temp.path().join("tmp");
        fs::create_dir(&tmp_dir).expect("create tmp dir");
        let tmp_file = tmp_dir.join("file.txt");
        fs::write(&tmp_file, b"data").expect("write file");

        assert!(filter.should_track(&log_file));
        assert!(filter.should_track(&tmp_file));
    }

    #[test]
    fn forced_filter_tracks_hidden_files() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(true)).expect("create filter");

        let hidden = temp.path().join(".hidden");
        let envrc = temp.path().join(".envrc");
        fs::write(&hidden, b"secret").expect("write hidden");
        fs::write(&envrc, b"export FOO=bar").expect("write envrc");

        assert!(filter.should_track(&hidden));
        assert!(filter.should_track(&envrc));
    }

    #[test]
    fn forced_filter_still_skips_ignored_dirs() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(true)).expect("create filter");

        assert!(!filter.should_track(Path::new("/project/node_modules/pkg.json")));
        assert!(!filter.should_track(Path::new("/project/target/debug/x")));
        assert!(!filter.should_track(Path::new("/project/.git/config")));
    }

    #[test]
    fn forced_filter_still_skips_ignored_extensions() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(true)).expect("create filter");
        let png = temp.path().join("logo.png");
        fs::write(&png, b"fake png").expect("write png");

        assert!(!filter.should_track(&png));
    }

    #[test]
    fn forced_filter_does_not_load_gitignore() {
        let temp = TempDir::new().expect("create temp dir");
        let gitignore_path = temp.path().join(".gitignore");
        fs::write(&gitignore_path, "*.log\n").expect("write .gitignore");

        let filter = Filter::new(temp.path(), settings(true)).expect("create filter");
        assert!(filter.gitignore.is_none());
    }

    #[test]
    fn forced_filter_tolerates_malformed_gitignore() {
        // A directory path used as a .gitignore "file" fails to parse in
        // non-forced mode, but forced mode never reads it at all.
        let temp = TempDir::new().expect("create temp dir");
        let gitignore_path = temp.path().join(".gitignore");
        fs::create_dir(&gitignore_path).expect("create dir named .gitignore");

        assert!(Filter::new(temp.path(), settings(false)).is_err());
        assert!(Filter::new(temp.path(), settings(true)).is_ok());
    }

    #[test]
    fn settings_accessor_reflects_constructed_value() {
        let temp = TempDir::new().expect("create temp dir");
        let off = Filter::new(temp.path(), settings(false)).expect("create filter");
        let on = Filter::new(temp.path(), settings(true)).expect("create filter");

        assert!(!off.settings().force_watch_gitignore);
        assert!(on.settings().force_watch_gitignore);
    }

    #[test]
    fn multiple_filtering_rules_combined() {
        let (filter, temp) = filter_with_gitignore("generated/\n", false);

        // File in node_modules (hardcoded ignore)
        let nm_file = temp.path().join("node_modules").join("pkg.json");

        // PNG file (hardcoded extension ignore)
        let png_file = temp.path().join("image.png");

        // File in gitignored directory
        let gen_dir = temp.path().join("generated");
        fs::create_dir(&gen_dir).expect("create generated dir");
        let gen_file = gen_dir.join("output.txt");
        fs::write(&gen_file, b"generated").expect("write generated");

        // Hidden file
        let hidden = temp.path().join(".hidden");
        fs::write(&hidden, b"hidden").expect("write hidden");

        // Normal file that should pass
        let normal = temp.path().join("code.rs");
        fs::write(&normal, b"code").expect("write normal");

        assert!(!filter.should_track(&nm_file));
        assert!(!filter.should_track(&png_file));
        assert!(!filter.should_track(&gen_file));
        assert!(!filter.should_track(&hidden));
        assert!(filter.should_track(&normal));
    }

    #[test]
    fn new_binary_extensions_ignored() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        // Video
        let mp4 = temp.path().join("video.mp4");
        fs::write(&mp4, b"fake mp4").expect("write mp4");
        assert!(!filter.should_track(&mp4));

        // Audio
        let flac = temp.path().join("song.flac");
        fs::write(&flac, b"fake flac").expect("write flac");
        assert!(!filter.should_track(&flac));

        // Documents
        let pdf = temp.path().join("doc.pdf");
        fs::write(&pdf, b"fake pdf").expect("write pdf");
        assert!(!filter.should_track(&pdf));

        // Fonts
        let woff2 = temp.path().join("font.woff2");
        fs::write(&woff2, b"fake font").expect("write woff2");
        assert!(!filter.should_track(&woff2));

        // Archives
        let zst = temp.path().join("archive.zst");
        fs::write(&zst, b"fake zst").expect("write zst");
        assert!(!filter.should_track(&zst));
    }

    #[test]
    fn rust_build_artifact_extensions_ignored() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");

        let rlib = temp.path().join("libfoo.rlib");
        let rmeta = temp.path().join("libfoo.rmeta");
        let dep_info = temp.path().join("libfoo.d");

        fs::write(&rlib, b"!<arch>\n").expect("write rlib");
        fs::write(&rmeta, b"fake rmeta").expect("write rmeta");
        fs::write(&dep_info, b"libfoo: src/lib.rs\n").expect("write d");

        assert!(!filter.should_track(&rlib));
        assert!(!filter.should_track(&rmeta));
        assert!(!filter.should_track(&dep_info));
    }

    #[test]
    fn unignored_dir_is_tracked() {
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");

        assert!(filter.should_track(Path::new("/project/target/x.rs")));
    }

    #[test]
    fn unignoring_one_dir_leaves_others_excluded() {
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");

        assert!(!filter.should_track(Path::new("/project/node_modules/x.js")));
    }

    #[test]
    fn unignore_applies_per_component_not_by_prefix() {
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");

        // Un-ignoring `target` applies to every `target` component...
        assert!(filter.should_track(Path::new("/p/a/target/b/target/c.rs")));
        // ...but does not lift `node_modules`, even nested under `target`.
        assert!(!filter.should_track(Path::new("/p/node_modules/target/x.rs")));
    }

    #[test]
    fn unignored_dir_still_subject_to_extension_rule() {
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");
        let png = temp.path().join("target").join("x.png");

        assert!(!filter.should_track(&png));
    }

    #[test]
    fn unignored_dir_still_subject_to_rlib_extension_rule() {
        // The Decision 7 regression: un-ignoring `target` does not resurrect
        // the .rlib UD-01 excluded.
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");
        let rlib = temp.path().join("target").join("libfoo.rlib");

        assert!(!filter.should_track(&rlib));
    }

    #[test]
    fn unignored_dir_still_subject_to_gitignore() {
        // The Decision 7 regression test: un-ignoring `target` alone does
        // nothing when .gitignore also excludes it.
        let temp = TempDir::new().expect("create temp dir");
        fs::write(temp.path().join(".gitignore"), "/target\n").expect("write .gitignore");
        let settings = WatchSettings {
            unignored_dirs: ["target".to_string()].into_iter().collect(),
            ..Default::default()
        };
        let filter = Filter::new(temp.path(), settings).expect("create filter");
        let file = temp.path().join("target").join("notes.rs");

        assert!(!filter.should_track(&file));
    }

    #[test]
    fn unignore_plus_force_records_gitignored_dir() {
        let temp = TempDir::new().expect("create temp dir");
        fs::write(temp.path().join(".gitignore"), "/target\n").expect("write .gitignore");
        let settings = WatchSettings {
            force_watch_gitignore: true,
            unignored_dirs: ["target".to_string()].into_iter().collect(),
        };
        let filter = Filter::new(temp.path(), settings).expect("create filter");
        let file = temp.path().join("target").join("notes.rs");

        assert!(filter.should_track(&file));
    }

    #[test]
    fn git_dir_refused_even_when_unignored() {
        // The Decision 8 defence-in-depth test: construct WatchSettings
        // directly, bypassing CLI validation, to prove should_track itself
        // refuses .git.
        let temp = TempDir::new().expect("create temp dir");
        let settings = WatchSettings {
            unignored_dirs: [".git".to_string()].into_iter().collect(),
            ..Default::default()
        };
        let filter = Filter::new(temp.path(), settings).expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/config")));
        assert!(!filter.should_track(Path::new("/project/.git/objects/ab/cd")));
    }

    // -- GP-03: should_track honours .git paths -----------------------

    #[test]
    fn git_hooks_file_tracked_when_unignored() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(filter.should_track(Path::new("/project/.git/hooks/pre-commit")));
    }

    #[test]
    fn allowed_git_path_ignores_gitignore_rules() {
        // The failure this prevents: a repository whose .gitignore happens
        // to carry a `config` or `hooks/` rule would make
        // `--unignore-dir .git/config` record NOTHING, while `unf watch`
        // confirmed it was recording. Git never applies .gitignore under
        // .git — those rules govern the working tree — so neither do we.
        let temp = TempDir::new().expect("create temp dir");
        fs::write(temp.path().join(".gitignore"), "config\nhooks/\n").expect("write .gitignore");
        let filter = Filter::new(
            temp.path(),
            settings_with_unignored(&[".git/config", ".git/hooks"]),
        )
        .expect("create filter");

        assert!(
            filter.should_track(&temp.path().join(".git/config")),
            ".gitignore `config` rule must not defeat --unignore-dir .git/config"
        );
        assert!(
            filter.should_track(&temp.path().join(".git/hooks/pre-commit")),
            ".gitignore `hooks/` rule must not defeat --unignore-dir .git/hooks"
        );
    }

    #[test]
    fn gitignore_still_applies_outside_git_when_git_path_allowed() {
        // The skip above is scoped to allowed .git paths only. An ordinary
        // working-tree file must still obey .gitignore.
        let temp = TempDir::new().expect("create temp dir");
        fs::write(temp.path().join(".gitignore"), "config\n").expect("write .gitignore");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&[".git/config"])).expect("filter");

        assert!(
            !filter.should_track(&temp.path().join("config")),
            "a working-tree file named config must still be gitignored"
        );
    }

    #[test]
    fn git_config_tracked_when_unignored() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/config"]))
            .expect("create filter");

        assert!(filter.should_track(Path::new("/project/.git/config")));
    }

    #[test]
    fn git_objects_refused_even_when_hand_edited_into_unignored_dirs() {
        // The most important test in the ticket. A hand-edited
        // projects.json can set unignored_dirs to ".git/objects" directly,
        // bypassing parse_unignore_dir entirely. should_track must still
        // refuse it: GIT_RECORDABLE_PATHS is re-checked here as the source
        // of truth, never assumed from what unignored_dirs already holds.
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/objects"]))
            .expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/objects/ab/cdef")));
    }

    #[test]
    fn git_refs_and_index_refused_while_hooks_allowed() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/refs/heads/main")));
        assert!(!filter.should_track(Path::new("/project/.git/index")));
    }

    #[test]
    fn git_hooks_evil_refused_while_hooks_allowed() {
        // Component match, never a string prefix: ".git/hooks-evil" must
        // not be mistaken for a child of the allowed ".git/hooks".
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/hooks-evil/x")));
    }

    #[test]
    fn git_hooks_children_tracked_recursively() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(filter.should_track(Path::new("/project/.git/hooks/nested/deeper.sh")));
    }

    #[test]
    fn git_paths_refused_by_default_with_empty_unignored_dirs() {
        // Baseline: an empty unignored_dirs behaves exactly like 0.20.0 —
        // everything under .git is refused, including allowlisted names,
        // because nothing has opted them in.
        let filter = filter_without_gitignore();

        assert!(!filter.should_track(Path::new("/project/.git/hooks/pre-commit")));
        assert!(!filter.should_track(Path::new("/project/.git/config")));
        assert!(!filter.should_track(Path::new("/project/.git/objects/ab/cdef")));
    }

    #[test]
    fn nested_git_dir_honours_same_allowlist_as_top_level() {
        // Decision: a nested .git (e.g. a directory tree that happens to
        // contain another repository somewhere under it) is treated
        // identically to a top-level one — the first .git component found,
        // wherever it sits in the path, opens the same position-aware
        // check. This is the safe choice: anything else would let a nested
        // .git's contents fall through unfiltered, since they would never
        // match PERMANENT_IGNORED_DIR at component index 0.
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(filter.should_track(Path::new("/project/sub/.git/hooks/pre-commit")));
        assert!(!filter.should_track(Path::new("/project/sub/.git/objects/ab/cdef")));
    }

    #[test]
    fn git_hooks_allowed_path_still_subject_to_extension_rule() {
        // Rule 2 (IGNORED_EXTENSIONS) still runs after rule 1 admits the
        // path — sitting under an allowed .git path is not a blanket pass.
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/hooks/libfoo.rlib")));
    }

    #[test]
    fn git_hooks_allowed_path_content_still_subject_to_binary_detection() {
        // should_track is path-only and has no content-based rule; binary
        // detection (is_likely_binary, GP-01) is applied independently by
        // the engine on every path that passes the filter, regardless of
        // where it sits. A zlib-compressed loose-object blob placed under
        // an allowed .git path is still caught there — being on an allowed
        // path only clears rule 1, not the downstream binary check. Same
        // real git loose-object bytes as is_likely_binary_real_git_loose_object.
        const REAL_GIT_LOOSE_OBJECT: &[u8] = b"\x78\x01\x0d\xca\x31\x0e\x80\x20\x0c\x00\x40\x67\x5f\xd1\x0f\x90\xb8\xf9\x1e\x4a\x0b\x36\x29\xd4\xd4\x32\xe8\xeb\x65\xbe\x43\x35\x84\xf3\xd8\xe6\xa8\x93\x1a\x13\x54\x95\x76\x05\x38\x17\x73\x62\x87\xe0\x27\xe0\xce\xaf\x5a\x5e\x68\x0e\x9f\x0a\x42\xcf\x4d\x4a\x1a\xb3\xe3\x2a\xc4\xc1\x25\xc4\xc6\xfe\x03\x54\xe8\x1c\x6f";

        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");
        let blob_path = Path::new("/project/.git/hooks/blob");

        // The path itself clears rule 1 ...
        assert!(filter.should_track(blob_path));
        // ... but its content would still be refused downstream.
        assert!(is_likely_binary(REAL_GIT_LOOSE_OBJECT));
    }

    #[test]
    fn git_submodule_gitlink_file_itself_refused() {
        // D4: a submodule's `.git` is a FILE (a gitlink), not a directory.
        // The remainder after the .git component is empty in that case,
        // and no GIT_RECORDABLE_PATHS entry can match an empty remainder,
        // so the gitlink file itself is refused regardless of what is in
        // unignored_dirs.
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(!filter.should_track(Path::new("/project/sub/.git")));
    }

    #[test]
    fn git_bare_entry_in_unignored_dirs_grants_nothing() {
        // Reinforces git_dir_refused_even_when_unignored with an
        // allowlisted-looking path present too: a bare ".git" entry,
        // hand-edited into unignored_dirs, must not be treated as an
        // ordinary IGNORED_DIRS name, and must not combine with
        // GIT_RECORDABLE_PATHS to grant access to anything.
        let temp = TempDir::new().expect("create temp dir");
        let filter =
            Filter::new(temp.path(), settings_with_unignored(&[".git"])).expect("create filter");

        assert!(!filter.should_track(Path::new("/project/.git/hooks/pre-commit")));
        assert!(!filter.should_track(Path::new("/project/.git/config")));
    }

    #[test]
    fn svg_is_tracked() {
        let filter = filter_without_gitignore();
        let temp = TempDir::new().expect("create temp dir");
        let svg = temp.path().join("icon.svg");
        fs::write(&svg, b"<svg></svg>").expect("write svg");
        assert!(filter.should_track(&svg));
    }

    #[test]
    fn is_likely_binary_png() {
        assert!(is_likely_binary(b"\x89PNG\r\n\x1a\nsome data"));
    }

    #[test]
    fn is_likely_binary_jpeg() {
        assert!(is_likely_binary(b"\xFF\xD8\xFFsome jpeg data"));
    }

    #[test]
    fn is_likely_binary_gif() {
        assert!(is_likely_binary(b"GIF89asome gif data"));
    }

    #[test]
    fn is_likely_binary_zip() {
        assert!(is_likely_binary(b"PK\x03\x04some zip data"));
    }

    #[test]
    fn is_likely_binary_elf() {
        assert!(is_likely_binary(b"\x7FELFsome elf data"));
    }

    #[test]
    fn is_likely_binary_pdf() {
        assert!(is_likely_binary(b"%PDF-1.4 some pdf"));
    }

    #[test]
    fn is_likely_binary_sqlite() {
        assert!(is_likely_binary(b"SQLite format 3\x00"));
    }

    #[test]
    fn is_likely_binary_pe_exe() {
        assert!(is_likely_binary(b"MZ\x90\x00some exe data"));
    }

    #[test]
    fn is_likely_binary_nul_bytes() {
        assert!(is_likely_binary(b"text\x00more data"));
    }

    #[test]
    fn is_likely_binary_plain_text() {
        assert!(!is_likely_binary(b"Hello, this is plain text\n"));
    }

    #[test]
    fn is_likely_binary_utf8_text() {
        assert!(!is_likely_binary("Héllo wörld! 日本語".as_bytes()));
    }

    #[test]
    fn is_likely_binary_empty() {
        assert!(!is_likely_binary(b""));
    }

    #[test]
    fn is_likely_binary_gzip() {
        assert!(is_likely_binary(b"\x1F\x8Bsome gzip data"));
    }

    #[test]
    fn is_likely_binary_flac() {
        assert!(is_likely_binary(b"fLaCsome flac data"));
    }

    #[test]
    fn is_likely_binary_zlib_headers() {
        assert!(is_likely_binary(
            b"\x78\x01rest of a low-compression stream"
        ));
        assert!(is_likely_binary(
            b"\x78\x9Crest of a default-compression stream"
        ));
        assert!(is_likely_binary(
            b"\x78\xDArest of a best-compression stream"
        ));
    }

    #[test]
    fn is_likely_binary_real_git_loose_object() {
        // A genuine loose git object, not a hand-written stub. Captured by
        // running, from a scratch repo:
        //   printf 'unfudged flight recorder test payload for zlib
        //   magic-number detection\n' | git hash-object -w --stdin
        // then reading the raw bytes of the resulting
        // .git/objects/3b/3ddb13fc78dd699d0436ca8d2dcefd9f5c6770 file
        // (git 2.50.1, Apple Git-155). `git cat-file -p` on that hash
        // confirms it round-trips to the payload above. The stream opens
        // with the 78 01 (no/low compression) zlib header this ticket adds
        // to MAGIC_NUMBERS.
        const REAL_GIT_LOOSE_OBJECT: &[u8] = b"\x78\x01\x0d\xca\x31\x0e\x80\x20\x0c\x00\x40\x67\x5f\xd1\x0f\x90\xb8\xf9\x1e\x4a\x0b\x36\x29\xd4\xd4\x32\xe8\xeb\x65\xbe\x43\x35\x84\xf3\xd8\xe6\xa8\x93\x1a\x13\x54\x95\x76\x05\x38\x17\x73\x62\x87\xe0\x27\xe0\xce\xaf\x5a\x5e\x68\x0e\x9f\x0a\x42\xcf\x4d\x4a\x1a\xb3\xe3\x2a\xc4\xc1\x25\xc4\xc6\xfe\x03\x54\xe8\x1c\x6f";

        assert!(is_likely_binary(REAL_GIT_LOOSE_OBJECT));
    }

    #[test]
    fn rlib_header_not_caught_by_is_likely_binary() {
        // Documents WHY the extension rule exists: a real .rlib starts with
        // this ASCII `!<arch>\n` archive header, has no NUL in its first 16
        // bytes, and `!<arch>` is not in MAGIC_NUMBERS. Magic-number
        // detection alone would treat rlibs as text.
        assert!(!is_likely_binary(b"!<arch>\n1234567890`\n"));
    }

    // -- parse_unignore_dir --------------------------------------------

    #[test]
    fn parse_unignore_dir_rejects_bare_git() {
        let err = parse_unignore_dir(".git").unwrap_err();
        assert!(
            err.contains("can never be recorded"),
            "message should give a reason, not a bare refusal: {err}"
        );
        assert!(err.contains("object store"));
        assert!(
            err.contains(".git/hooks") && err.contains(".git/config"),
            "message must route the reader to the paths that DO work: {err}"
        );
    }

    #[test]
    fn parse_unignore_dir_rejects_bare_git_with_trailing_slash() {
        // ".git/" has one path component, same as bare ".git" — same
        // refusal, not treated as ".git" + an empty remainder.
        let err = parse_unignore_dir(".git/").unwrap_err();
        assert!(err.contains("can never be recorded as a whole"));
    }

    #[test]
    fn parse_unignore_dir_rejects_git_regardless_of_case() {
        // The reason .git is refused (git rewrites its own object store)
        // holds regardless of spelling, so a case variant gets the same
        // refusal message, not a "did you mean '.git'" suggestion that
        // would wrongly imply fixing the case helps.
        let err = parse_unignore_dir(".GIT").unwrap_err();
        assert!(err.contains("can never be recorded"));
    }

    #[test]
    fn parse_unignore_dir_suggests_case_correction() {
        let err = parse_unignore_dir("Target").unwrap_err();
        assert!(
            err.contains("Did you mean 'target'"),
            "expected a lowercase suggestion, got: {err}"
        );
        assert!(err.contains("case-sensitive"));
    }

    #[test]
    fn parse_unignore_dir_rejects_unknown_name() {
        let err = parse_unignore_dir("logs").unwrap_err();
        assert!(err.contains("'logs' is not on UNF's excluded list"));
        assert!(
            err.contains("--force-watch-gitignore"),
            "unknown names should route to the likely real fix: {err}"
        );
        assert!(err.contains("Eligible directories:"));
    }

    #[test]
    fn parse_unignore_dir_accepts_every_eligible_dir() {
        for &dir in IGNORED_DIRS.iter().filter(|&&d| d != PERMANENT_IGNORED_DIR) {
            assert_eq!(parse_unignore_dir(dir), Ok(dir.to_string()));
        }
    }

    // -- parse_unignore_dir: .git-rooted paths ---------------------------

    #[test]
    fn parse_unignore_dir_accepts_every_git_recordable_path() {
        for &path in GIT_RECORDABLE_PATHS {
            assert_eq!(
                parse_unignore_dir(&format!(".git/{path}")),
                Ok(format!(".git/{path}"))
            );
        }
    }

    #[test]
    fn parse_unignore_dir_normalises_trailing_slash() {
        assert_eq!(
            parse_unignore_dir(".git/hooks/"),
            Ok(".git/hooks".to_string())
        );
    }

    #[test]
    fn parse_unignore_dir_rejects_git_objects_with_specific_reason() {
        let err = parse_unignore_dir(".git/objects").unwrap_err();
        assert!(err.contains("object store"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_git_refs_with_specific_reason() {
        let err = parse_unignore_dir(".git/refs").unwrap_err();
        assert!(err.contains("repoint"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_git_index() {
        let err = parse_unignore_dir(".git/index").unwrap_err();
        assert!(err.contains("can never be recorded"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_git_logs() {
        let err = parse_unignore_dir(".git/logs").unwrap_err();
        assert!(err.contains("can never be recorded"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_git_modules() {
        let err = parse_unignore_dir(".git/modules").unwrap_err();
        assert!(err.contains("can never be recorded"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_git_path_traversal() {
        let err = parse_unignore_dir(".git/hooks/../objects").unwrap_err();
        assert!(err.contains(".."), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_lookalike_git_path_not_as_prefix() {
        // ".git/hooks-evil" must not be treated as a prefix match on the
        // allowlisted ".git/hooks" — component matching, not string prefix.
        let err = parse_unignore_dir(".git/hooks-evil").unwrap_err();
        assert!(err.contains("can never be recorded"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_absolute_path() {
        let err = parse_unignore_dir("/etc/passwd").unwrap_err();
        assert!(err.contains("absolute path"), "got: {err}");
    }

    #[test]
    fn parse_unignore_dir_rejects_absolute_git_path() {
        let err = parse_unignore_dir("/.git/hooks").unwrap_err();
        assert!(err.contains("absolute path"), "got: {err}");
    }

    // -- gitignore_shadows -----------------------------------------------

    #[test]
    fn gitignore_shadows_matches_rule_three() {
        let (filter, _temp) = filter_with_gitignore("/target\n", false);
        assert!(filter.gitignore_shadows("target"));
        assert!(!filter.gitignore_shadows("dist"));
    }

    #[test]
    fn gitignore_shadows_false_when_forced() {
        let (filter, _temp) = filter_with_gitignore("/target\n", true);
        assert!(!filter.gitignore_shadows("target"));
    }

    #[test]
    fn gitignore_shadows_false_when_no_gitignore_loaded() {
        let filter = filter_without_gitignore();
        assert!(!filter.gitignore_shadows("target"));
    }

    // -- eligible_unignore_dirs -------------------------------------------

    #[test]
    fn eligible_unignore_dirs_finds_top_level_only() {
        let temp = TempDir::new().expect("create temp dir");
        fs::create_dir(temp.path().join("target")).expect("create target");
        fs::create_dir(temp.path().join("node_modules")).expect("create node_modules");
        fs::create_dir(temp.path().join("src")).expect("create src");
        fs::create_dir_all(temp.path().join("packages/web/node_modules"))
            .expect("create nested node_modules");

        let result = eligible_unignore_dirs(temp.path());

        assert_eq!(result, vec!["node_modules", "target"]);
    }

    #[test]
    fn eligible_unignore_dirs_omits_git() {
        let temp = TempDir::new().expect("create temp dir");
        fs::create_dir(temp.path().join(".git")).expect("create .git");
        fs::create_dir(temp.path().join("target")).expect("create target");

        let result = eligible_unignore_dirs(temp.path());

        assert!(!result.contains(&".git"));
        assert_eq!(result, vec!["target"]);
    }

    #[test]
    fn eligible_unignore_dirs_ignores_files() {
        let temp = TempDir::new().expect("create temp dir");
        // A *file* named "build" must not be reported as eligible.
        fs::write(temp.path().join("build"), b"not a directory").expect("write build file");

        let result = eligible_unignore_dirs(temp.path());

        assert!(result.is_empty());
    }

    #[test]
    fn eligible_unignore_dirs_does_not_error_on_unreadable_root() {
        let temp = TempDir::new().expect("create temp dir");
        let missing = temp.path().join("does-not-exist");

        let result = eligible_unignore_dirs(&missing);

        assert!(result.is_empty());
    }

    // -- should_enter_dir -------------------------------------------------

    #[test]
    fn should_enter_dir_prunes_ignored_dirs_and_respects_unignore() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(false)).expect("create filter");

        assert!(!filter.should_enter_dir(Path::new("node_modules")));
        assert!(!filter.should_enter_dir(Path::new("a/target/b")));
        assert!(filter.should_enter_dir(Path::new("src")));

        let unignored =
            Filter::new(temp.path(), settings_with_unignored(&["target"])).expect("create filter");
        assert!(unignored.should_enter_dir(Path::new("target")));
        assert!(!unignored.should_enter_dir(Path::new("target/node_modules")));
    }

    #[test]
    fn should_enter_dir_honors_gitignore_directory_rules() {
        let temp = TempDir::new().expect("create temp dir");
        fs::write(
            temp.path().join(".gitignore"),
            "data/\n*.log\n!important.log\n/nested/cache/\n",
        )
        .expect("write .gitignore");
        let filter = Filter::new(temp.path(), settings(false)).expect("create filter");

        assert!(!filter.should_enter_dir(Path::new("data")));
        assert!(!filter.should_enter_dir(Path::new("nested/cache")));
        assert!(!filter.should_enter_dir(&temp.path().join("data")));
        assert!(!filter.should_enter_dir(Path::new("foo.log")));
        assert!(filter.should_enter_dir(Path::new("nested")));
        assert!(filter.should_enter_dir(Path::new("logs")));

        let forced = Filter::new(temp.path(), settings(true)).expect("create filter");
        assert!(forced.should_enter_dir(Path::new("data")));
        assert!(forced.should_enter_dir(Path::new("nested/cache")));
    }

    #[test]
    fn should_enter_dir_does_not_prune_hidden_directories() {
        let temp = TempDir::new().expect("create temp dir");
        let filter = Filter::new(temp.path(), settings(false)).expect("create filter");

        // should_track filters hidden names at the file level only; pruning a
        // hidden directory here would diverge from the live watcher.
        assert!(filter.should_enter_dir(Path::new(".hidden_dir")));
        assert!(filter.should_track(Path::new(".hidden_dir/visible.txt")));
    }

    #[test]
    fn should_enter_dir_git_defaults_refuse_all_git_paths() {
        let temp = TempDir::new().expect("create temp dir");
        let default = Filter::new(temp.path(), settings(false)).expect("create filter");

        assert!(!default.should_enter_dir(Path::new(".git")));
        assert!(!default.should_enter_dir(Path::new(".git/hooks")));
        assert!(!default.should_enter_dir(Path::new(".git/objects")));
    }

    #[test]
    fn should_enter_dir_git_hooks_allowlist_traverses_only_ancestors() {
        let temp = TempDir::new().expect("create temp dir");
        let hooks = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(hooks.should_enter_dir(Path::new(".git")));
        assert!(hooks.should_enter_dir(Path::new(".git/hooks/nested")));
        assert!(!hooks.should_enter_dir(Path::new(".git/objects")));
        assert!(!hooks.should_enter_dir(Path::new(".git/info")));
        assert!(!hooks.should_enter_dir(Path::new(".git/hooks-evil")));
        assert!(hooks.should_enter_dir(Path::new("sub/.git/hooks")));
        assert!(!hooks.should_enter_dir(Path::new("sub/.git/objects")));
    }

    #[test]
    fn should_enter_dir_git_info_exclude_traverses_git_and_info() {
        let temp = TempDir::new().expect("create temp dir");
        let info = Filter::new(temp.path(), settings_with_unignored(&[".git/info/exclude"]))
            .expect("create filter");

        assert!(info.should_enter_dir(Path::new(".git")));
        assert!(info.should_enter_dir(Path::new(".git/info")));
        assert!(!info.should_enter_dir(Path::new(".git/hooks")));
        assert!(!info.should_enter_dir(Path::new(".git/refs")));
    }

    #[test]
    fn should_enter_dir_bare_git_unignore_grants_nothing() {
        let temp = TempDir::new().expect("create temp dir");
        let bare_git =
            Filter::new(temp.path(), settings_with_unignored(&[".git"])).expect("create filter");

        assert!(!bare_git.should_enter_dir(Path::new(".git")));
        assert!(!bare_git.should_enter_dir(Path::new(".git/hooks")));
    }

    #[test]
    fn should_enter_dir_skips_gitignore_for_allowlisted_git_paths() {
        let temp = TempDir::new().expect("create temp dir");
        fs::write(temp.path().join(".gitignore"), ".git/\nhooks/\n").expect("write .gitignore");
        let filter = Filter::new(temp.path(), settings_with_unignored(&[".git/hooks"]))
            .expect("create filter");

        assert!(filter.should_enter_dir(Path::new(".git")));
        assert!(filter.should_enter_dir(Path::new(".git/hooks")));
    }
}
