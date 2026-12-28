//! Shared filtering rule helpers for the watcher and baseline scanner.
//!
//! Kept separate from `filter.rs` so the baselined filter module stays within
//! its size gate while the validation and naming logic remains close to the
//! rule constants defined in [`super::filter`].

use std::path::{Component, Path};

use super::filter::{GIT_RECORDABLE_PATHS, IGNORED_DIRS, PERMANENT_IGNORED_DIR};

/// Comma-joined `IGNORED_DIRS` entries a user could plausibly un-ignore,
/// i.e. everything except `PERMANENT_IGNORED_DIR`. Shared by both
/// `parse_unignore_dir` error branches that list eligible names.
fn eligible_dirs_list() -> String {
    IGNORED_DIRS
        .iter()
        .filter(|&&dir| dir != PERMANENT_IGNORED_DIR)
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

/// `GIT_RECORDABLE_PATHS` entries rendered as full `.git/`-prefixed paths
/// and comma-joined, e.g. `".git/hooks, .git/config, .git/info/exclude"`.
/// Shared by every `parse_unignore_dir` branch that needs to show a user
/// which `.git` paths work, so the list shown to the user can never drift
/// from the constant that actually gates them.
fn git_recordable_paths_list() -> String {
    GIT_RECORDABLE_PATHS
        .iter()
        .map(|path| format!(".git/{path}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The specific reason a non-allowlisted `.git` path is unsafe to record,
/// for the handful of names a reader of issue #5 is most likely to try.
/// `None` for anything else — `parse_unignore_dir` falls back to a generic
/// "not on the allowlist" reason in that case, which is still accurate, just
/// not tailored to a path-specific risk.
fn git_path_danger_reason(remainder: &str) -> Option<&'static str> {
    match remainder {
        "objects" => Some(
            "it is git's object store — gigabytes in a typical repository, and most loose \
             objects are compressed binary that would be captured and diffed as text",
        ),
        "refs" | "HEAD" | "ORIG_HEAD" | "FETCH_HEAD" | "packed-refs" => {
            Some("restoring a stale version of it would repoint the repository at the wrong commit")
        }
        "index" => Some(
            "it is a binary file, and a stale index left behind by a restore is a confusing \
             broken state, not a recoverable one",
        ),
        "logs" => Some("it is the reflog — high churn, with no user-authored content"),
        "modules" => Some(
            "it holds nested submodule gitdirs, reaching into another repository's internals \
             through a path you never named",
        ),
        _ => None,
    }
}

/// Splits and validates an `--unignore-dir` input into path parts.
///
/// Refuses absolute paths and any `..` component before the allowlist is
/// consulted, so a traversal like `.git/hooks/../objects` can never reach the
/// object store behind an allowed-looking prefix.
fn validated_unignore_parts(name: &str, normalized: &str) -> Result<Vec<String>, String> {
    if normalized.starts_with('/') || Path::new(normalized).is_absolute() {
        return Err(format!(
            "'{name}' is an absolute path. --unignore-dir takes a bare directory name or a \
             path rooted at .git, both relative to the project root."
        ));
    }

    let components: Vec<Component> = Path::new(normalized).components().collect();
    if components.iter().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "'{name}' contains '..', which is refused outright — a path that can climb out \
             of its stated location must never be trusted near git's object store."
        ));
    }

    Ok(components
        .iter()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_string),
            _ => None,
        })
        .collect())
}

/// Validates a `.git`-rooted `--unignore-dir` path against the allowlist.
fn parse_git_unignore_dir(parts: &[String]) -> Result<String, String> {
    if parts.len() == 1 {
        // Bare `.git`, with or without a trailing slash. Name the
        // paths that DO work; a bare refusal would send the reader
        // back to guessing.
        return Err(format!(
            "'.git' can never be recorded as a whole — it would capture git's object \
             store while git rewrites it, and restoring it could corrupt the repository. \
             UNF can record specific paths inside it: {}.",
            git_recordable_paths_list()
        ));
    }

    let remainder = parts[1..].join("/");
    if GIT_RECORDABLE_PATHS.contains(&remainder.as_str()) {
        return Ok(format!(".git/{remainder}"));
    }

    let reason = git_path_danger_reason(&remainder)
        .map(|reason| format!(" — {reason}"))
        .unwrap_or_default();
    Err(format!(
        "'.git/{remainder}' can never be recorded{reason}. UNF can record: {}.",
        git_recordable_paths_list()
    ))
}

/// Validates a bare `--unignore-dir` name (not `.git`-rooted).
fn parse_bare_unignore_dir(name: &str) -> Result<String, String> {
    // Checked case-insensitively and before the exact-match check below:
    // `.GIT` / `.Git` are still permanently excluded, and the reason for
    // refusing them is the same regardless of case, so they get the
    // refusal message rather than a "did you mean '.git'" suggestion that
    // would wrongly imply fixing the case helps.
    if name.eq_ignore_ascii_case(PERMANENT_IGNORED_DIR) {
        return Err(format!(
            "{PERMANENT_IGNORED_DIR} can never be recorded. UNF would capture git's object \
             store while git rewrites it, and restoring it could corrupt the repository. \
             Eligible directories: {}",
            eligible_dirs_list()
        ));
    }

    if IGNORED_DIRS.contains(&name) {
        return Ok(name.to_string());
    }

    let lower = name.to_lowercase();
    if lower != name && IGNORED_DIRS.contains(&lower.as_str()) {
        return Err(format!(
            "unknown directory '{name}'. Did you mean '{lower}'? Names are case-sensitive."
        ));
    }

    Err(format!(
        "'{name}' is not on UNF's excluded list, so there is nothing to un-ignore. UNF \
         already records it unless .gitignore excludes it — see --force-watch-gitignore. \
         Eligible directories: {}",
        eligible_dirs_list()
    ))
}

/// Validates a `--unignore-dir NAME` value.
///
/// Pure and unit-testable with no clap dependency: it matches clap's
/// `fn(&str) -> Result<String, String>` value-parser shape, so it can be
/// used directly as `value_parser = parse_unignore_dir` on the CLI's
/// `Vec<String>` argument (wired up in UD-07).
///
/// Accepts two shapes, checked in this order:
///
/// 1. A bare `IGNORED_DIRS` name (`target`, `dist`, ...) — accepted
///    verbatim, as in 0.20.0.
/// 2. A `.git`-rooted path whose remainder is on `GIT_RECORDABLE_PATHS`
///    (`.git/hooks`, `.git/config`, `.git/info/exclude`) — accepted in
///    `/`-joined normalised form, which strips any trailing slash
///    (`.git/hooks/` -> `.git/hooks`) and, on input, treats `\` the same as
///    `/` so a path typed with Windows-style separators still normalises to
///    the canonical `/`-joined stored form.
///
/// Refusal branches, each explaining the reason rather than issuing a bare
/// rejection:
///
/// - An absolute path, or anything containing a `..` component: refused
///   outright, before any allowlist check. A traversal like
///   `.git/hooks/../objects` must never get a chance to reach the object
///   store by hiding behind an allowed-looking prefix.
/// - Bare `.git`, in any case (`.git`, `.GIT`, `.Git`, ...) with no
///   remainder: permanently excluded as a whole. This is the single most
///   likely thing a reader of issue #5 will type, so the message names the
///   paths that DO work (`.git/hooks`, `.git/config`, ...) rather than
///   leaving the reader to guess.
/// - `.git/<not on GIT_RECORDABLE_PATHS>` (`.git/objects`, `.git/refs`,
///   `.git/index`, `.git/logs`, `.git/modules`, `.git/hooks-evil`, ...):
///   refused, naming the allowlist. `objects`, `refs`, `index`, `logs`, and
///   `modules` each get their own specific reason (see
///   [`git_path_danger_reason`]) since those are the ones people will try.
///   Matched by path *component*, never by string prefix, so
///   `.git/hooks-evil` is never mistaken for a prefix of `.git/hooks`.
/// - A name that differs from an eligible `IGNORED_DIRS` entry only by
///   case, e.g. `Target`: suggests the lowercase form. `IGNORED_DIRS`
///   matching in `should_track` is exact and case-sensitive, so `Target`
///   would otherwise persist as a silent no-op.
/// - Anything else, e.g. `logs`: not on the hardcoded list at all, so there
///   is nothing for this flag to lift. Routes to `--force-watch-gitignore`,
///   the more likely real intent — a name like `logs` is almost certainly
///   being dropped by `.gitignore`, not by `IGNORED_DIRS`.
pub fn parse_unignore_dir(name: &str) -> Result<String, String> {
    let normalized = name.replace('\\', "/");
    let parts = validated_unignore_parts(name, &normalized)?;

    // Shape 2: a `.git`-rooted path. Checked before the bare-name branch
    // below — ".git/hooks" would otherwise fall through it and land on the
    // generic "unknown name" message, which is a worse answer than the
    // specific ones here.
    if parts.first().map(String::as_str) == Some(PERMANENT_IGNORED_DIR) {
        return parse_git_unignore_dir(&parts);
    }

    parse_bare_unignore_dir(name)
}
