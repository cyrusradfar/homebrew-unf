# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.23.0] - 2026-12-28
### ⚠ Backward-compatibility warning
- **After 0.23.0 upgrades a store to schema v5 with compressed objects, do not downgrade to 0.22.0 or earlier.** Older CLIs do not know the `objects/zst/` layout and cannot read compressed snapshots: `unf cat`, `unf diff`, and `unf restore` return missing-object errors for them. They also cannot delete compressed objects. If you downgrade, upgrade again (for example, `brew upgrade unf`) to restore access. Legacy raw objects stay readable in both versions. This release also refuses to open a store with a schema newer than v5 (`StoreTooNew`) and tells you to upgrade.

### Added
- **Baseline scans on `unf watch`.** `unf watch` now records eligible files and symlinks that already exist when a project starts being watched, so deleting an untouched file no longer leaves nothing to restore. The daemon scans in bounded background batches (25 paths per project per tick) using the same filters as live capture: `.gitignore` rules, hidden-file rules, excluded directories, `--force-watch-gitignore`, `--unignore-dir` (including the `.git` path allowlist), ignored extensions, and binary detection. Regular files and symlinks, including broken symlinks, are captured without following links; directories, sockets, FIFOs, and devices are skipped; Unix permission bits are stored. Existing files appear as `created` snapshots at scan time. A completion marker stores a fingerprint of `--force-watch-gitignore` and the sorted `--unignore-dir` list: one scan runs on first watch, for an upgrade backfill when the marker is missing, and when those settings change. Unchanged files add no snapshot row or CAS object; interrupted scans retry and deduplicate. Offline reconciliation is deferred: files changed or deleted while the daemon was off are not rescanned on a restart with the same settings marker. `unf watch --json` still reports `started` with no `snapshots_preserved` when pre-scan history is empty.
- **Prune keeps newest-per-current-file anchors and expires deleted history.** `unf prune` no longer deletes every snapshot older than the cutoff. For each file path it keeps snapshots at or after the cutoff plus the newest non-delete snapshot of each current file (its anchor), even when that snapshot is older than the cutoff. A delete at or after the cutoff keeps the delete row and the newest content snapshot before it, so restore to before the delete still works. Once a delete is older than the cutoff, the delete row and its anchor expire. `--dry-run`, the `--all-projects` gate, and the real run share one keep predicate, and GC keeps objects referenced by surviving anchors while removing only unreferenced objects. Human output states the rule; existing prune JSON fields are unchanged. The catastrophic `--all-projects` gate still asks on a terminal or refuses without a terminal (or with `--json`) unless `--yes` when a project would be emptied; routine prunes still run unattended.
- **Transparent zstd compression for new CAS objects.** New objects are stored as a `UNFOBJ01` envelope under `objects/zst/<prefix>/<suffix>`: zstd level 3 when it shrinks the payload, or a verbatim tag inside the envelope when compression would grow it. Reads decompress transparently and verify the BLAKE3 hash of the original bytes for both compressed and legacy raw objects; corrupt, truncated, or mismatched data fails with a clear `CasError::IntegrityFailure` instead of returning garbage or overwriting files on restore. Legacy raw objects at `objects/<prefix>/<suffix>` stay readable and are never rewritten; mixed stores are valid. Existence checks, object listing, deletion, GC, store-size reporting, `status`/`config` store bytes, and `migrate` cover both layouts. Snapshot `size_bytes` and `log --json` `bytes` remain original uncompressed sizes; only on-disk `store_bytes` shrinks.
- **Schema v5 and the `StoreTooNew` guard.** `SCHEMA_VERSION` moves from 4 to 5 to mark the compressed-object format. Existing v1-v4 databases migrate on open to v5 with all snapshots preserved and no object rewrite. A store whose schema version is newer than the CLI supports is refused with `UnfError::StoreTooNew`, naming both versions and `brew upgrade unf`, before any migration, query, or write.

### Changed
- **Transparent CLI and desktop-app compatibility.** Baseline scans and compressed objects are internal to the CLI: no `code/app/**` or `code/Casks/**` files changed. App-used `--json` field names, types, and meanings stay unchanged; `log` `bytes` and `hash` remain original content properties, `status`/`list`/`watch` keep their shapes, and prune keeps its existing JSON fields.

## [0.22.0] - 2026-12-27
### Added
- **Symlinks are recorded and restored as symlinks.** A symlink's target path is stored instead of following the link, and `unf restore` recreates the link with the same target. Path filters apply to the link path. Schema v4 adds `file_kind` and `file_mode`; existing databases migrate on open and old snapshots restore content as before.
### Fixed
- **Restoring a file now keeps its Unix permission bits, including the executable bit.** Modes are stored with each regular-file snapshot and applied on restore. A permission-only change (for example, `chmod +x`) is now recorded even when the file content is unchanged.
- **A `.gitignore` directory pattern now excludes everything beneath it, as git does.** A bare entry such as `/whtree/currentinstall` (no trailing slash, no wildcard) only took effect for files directly inside that directory; anything nested deeper, like `whtree/currentinstall/cache.typescript/x.js`, was still recorded. The filter checked the file and its immediate parent only. It now checks every ancestor directory, so the `/*` workaround is no longer needed. Fixes [#7](https://github.com/cyrusradfar/homebrew-unf/issues/7).

## [0.21.4] - 2026-10-31
### Added
- **`unf status` now reminds you to prune.** Human output gains a `Prune:` line when the registered stores total more than 500 MB, and a `Warning:` line when any project has gone 60 days without a prune. Both name `unf prune --all-projects --older-than 30d` and say that it deletes versions older than 30 days — the reported total is storage, not the amount a prune would reclaim, because newer history is kept. The warning adds `--dry-run`, because pruning every project at once is irreversible. Nothing is pruned automatically, and `--json` is unchanged — the desktop app polls it every 5 seconds, so the advisory is human output only. `store_bytes` still means this project's object store, not the total.

## [0.21.3] - 2026-09-01
### Changed
- **`unf prune` now stops before it erases a project's entire recorded history.** Prune writes no safety snapshot and there is no trash directory, so a snapshot it deletes is gone. It now measures what a run would actually do and steps in only when the answer is "this project ends up with nothing left".

  - If the prune would leave at least one project with **zero snapshots**, it stops. On a terminal it prints the per-project preview, names the projects it would empty, and waits for `y`. With no terminal — a script, a cron job, a CI step, a coding agent — it **fails with exit code 3**, deletes nothing, and names both the affected projects and `--yes` in the error.
  - **Every other prune is unaffected.** `unf prune --all-projects --older-than 30d` that trims aged-out snapshots and leaves history behind runs unattended exactly as before, in any output format, terminal or not. Nothing to add to existing scripts.
  - Single-project `unf prune` is unchanged in every case.
  - `--yes` proceeds without asking, whatever the impact. `--dry-run` prints the preview and exits 0, as before.

  The preview shown before a confirmation lists, per project, the snapshots and objects going, the bytes freed, and the date range that survives — or `keep nothing: this removes the project's entire history` for a project that would be emptied.

  This exists because the unattended form had no brake. A single `unf prune --all-projects` whose threshold is wider than a project's history removes that project's entire recording, irreversibly, with nothing on screen between the command and the deletion. That is the exact shape now refused.

### Fixed
- The "not a time" error now names the offset form, `"2026-08-25 21:10:03 -0600"`. It listed the other three and skipped that one — the exact form `unf log` prints — so a user who pasted a timestamp out of their own log got an error whose advice did not mention what they had typed.

### Internal
- `src/cli/mod.rs` held two unrelated jobs. Time parsing and rendering moved to `src/cli/time.rs`, leaving `mod.rs` with `OutputFormat` and the human formatters — 359 production lines down to 133. Call sites are unchanged; `parse_time_spec` and `format_local_time` are re-exported.
- Two `shorten_home` tests read `HOME` without holding the shared env lock, so they raced any test that overrode it. The race was latent for months and only surfaced when a new module shifted test ordering.

## [0.21.2] - 2026-08-30
### Internal
- No user-facing change. `Filter::should_track` — the function that decides which files get recorded — was refactored from one branching body into five named guards, one per documented rule. Behaviour is identical and all tests pass unmodified; the extraction exists so the next change to recording policy is readable rather than archaeological.
- Added file-length, function-length, and cognitive-complexity gates to CI, with existing code baselined so nothing is forced into a rewrite. The complexity threshold had been sitting in `clippy.toml` for months with nothing enabling it, so it was silently doing nothing.

## [0.21.1] - 2026-08-30
### Changed
- Human-readable timestamps now carry their UTC offset: `unf log` prints `2026-08-25 21:10:03 -0600` where it printed `2026-08-25 21:10:03`. The old output did not say which zone it meant, so you could not tell a local time from a UTC one, and you could not paste it back into `--at`. **The timestamp column in human `unf log` output is now 6 characters wider.** Anything that scrapes human output by column offset needs to move.

  Machine timestamps in `--json` are unchanged — every one is still RFC 3339 UTC. **One `--json` value does change:** `unf list --json` reports `recording_since` as `"2026-08-25 21:10:03 -0600"` instead of `"2026-08-25 21:10:03"`. It is a display string, like its neighbour `last_activity` (`"2 hours ago"`), and it has never been RFC 3339 — but if you parse it, widen your parser. No field was added, removed, or renamed.
- `--at`, `--since`, `--until`, and `--older-than` now accept four forms:
  1. Relative: `5m`, `2h`, `3d`
  2. RFC 3339: `2026-08-25T21:10:03Z`, `...+00:00`, `...-06:00` — as stated
  3. The form `unf log` prints: `"2026-08-25 21:10:03 -0600"` — as stated
  4. No offset: `"2026-08-25 21:10:03"` or `2026-08-25T21:10:03` — read as **local** time

  Form 3 closes the round trip: a timestamp you read out of `unf log` is now valid input. Quote the forms that contain a space; unquoted, the shell splits them and the trailing `-0600` is read as a flag. Date-only (`2026-08-25`) and minute-precision (`2026-08-25 21:10`) are still rejected — seconds are required.
- Every rejected time spec now produces the same error message, instead of one that differed depending on which parser failed last — so the advice you got no longer depends on what you typed. (The message named three of the four accepted forms; the offset form was added in the next release.)

### Fixed
- **A sustained burst of file changes could lose every pending event.** The debouncer emitted a batch only after 3 seconds of silence, and each new event reset that timer. While files kept changing faster than every 3 seconds — an AI agent rewriting a tree, a large checkout, a bulk find-and-replace — the silence window never elapsed, so nothing was ever written to disk.

  The events were not merely delayed. They accumulated in memory, and the watchdog then destroyed them: `unf` force-restarts the daemon when snapshots go stale while the filesystem is visibly changing, which is exactly the state a stalled debouncer produces. Anything still pending was lost with the process.

  Batches are now also flushed after a maximum hold of 15 seconds, whether or not the changes have stopped. Worst-case exposure during a burst is bounded at 15 seconds instead of the whole burst. The existing 3-second silence behaviour is unchanged for normal editing.

  No configuration or output changed. If you were recording during heavy bursts, you were losing history and had no signal that it was happening.
- `unf restart` now reinstalls the auto-start entry when it is missing, and prints `Enabled  auto-restart on login` when it does. Before, a daemon whose launchd/systemd entry had been removed restarted for that session only and went away again at the next login, with nothing in the output to say so.
- `unf status` on Linux could report auto-start as `enabled` after `systemctl --user enable` silently failed (e.g. no active user D-Bus session, common over plain SSH) — the unit file it wrote before failing still existed, and `is_installed()` checked only that file. It now also checks `systemctl --user is-enabled`, so `unf status` may now correctly report `disabled` where it previously reported `enabled`.

## [0.21.0] - 2026-08-24
### Added
- `unf watch --unignore-dir <NAME>` records a directory UNF normally skips. Repeat the flag for more; plain `unf watch` turns it back off. Works with `node_modules`, `target`, `.next`, `__pycache__`, `.venv`, `venv`, `.tox`, `dist`, and `build`.
- The same flag opens three paths inside `.git`: `.git/hooks`, `.git/config`, and `.git/info/exclude`. Git does not track the files inside `.git`, so git cannot recover them — this covers the case where an agent writes a hook or changes a remote. Every other `.git` path stays refused, in the flag and again in the recorder, and the refusal gives the reason. `.gitignore` never applies inside `.git`, so these need no `--force-watch-gitignore`.
- `unf watch` and `unf status` name the excluded directories they find in your project, and warn when a directory is excluded by `.gitignore` as well — that is a separate rule, and `--unignore-dir` alone does not lift it.

### Fixed
- Rust build archives (`.rlib`, `.rmeta`, `.d`) are now detected as binary and skipped. Closes #5 — thanks to @edwardsnjd for the report.
- Non-interactive `unf restore` no longer claimed `-y` was required when it was not.

## [0.20.0] - 2026-08-22
### Fixed
- `brew install` failed on a `conflicts_with` rule in the argument parser. Removed.

## [0.19.1] - 2026-08-20
### Internal
- Fixed a race in the `--force-watch-gitignore` integration test that failed on the Linux CI runner. The test waited a fixed 300ms after `unf watch` before asserting a file was not recorded, but `unf watch` returns as soon as it signals the daemon — it does not wait for the reload to rebuild the watcher's filter. The test now polls for direct evidence that the new filter is live.

**0.19.0 was tagged but never released.** 0.19.1 is the first published build containing the gitignore override; its feature list is below.

## [0.19.0] - 2026-08-20
### Added
- `unf watch --force-watch-gitignore` records the files `.gitignore` excludes, plus hidden dotfiles that are normally skipped. Off by default; the setting persists per project and plain `unf watch` turns it back off. `.git`, `node_modules`, `target`, `.next`, `__pycache__`, `.venv`, `venv`, `.tox`, `dist`, `build`, and binary files are never recorded, with or without the flag. Using the flag prints a stderr warning, because secrets in ignored files (`.env.local`, credential files) go into the recording.
- `unf status` prints a `Gitignore:` line when a project has the override on. `unf list` marks the row with `*` and prints a footnote; `unf list -v` adds a `GITIGNORE` column. `unf watch --json`, `unf status --json`, and `unf list --json` all carry a `force_watch_gitignore` boolean, always serialized so consumers never read absence as false.

### Fixed
- Watcher: `.gitignore` is no longer parsed at all when the override is on, so a malformed `.gitignore` can no longer fail watcher construction for those projects.
- `unf status` loaded the project registry twice per invocation; now once.

## [0.18.5] - 2026-04-21
### Fixed
- Desktop app: macOS main-thread hang under slow subprocess spawns (reported via 0.18.4 stackshot 2026-04-20). All 17 `#[tauri::command]` functions are now `async fn`; subprocess work runs through `tauri::async_runtime::spawn_blocking` instead of blocking the WKWebView URL-scheme-handler thread (= main thread on macOS). UI stays interactive during data loads, including on machines with EndpointSecurity in the `open()` path.
- Desktop app: tab hover fill covered only the text button, leaving the close `[x]` unlit on inactive tabs. Hover fill moved up to the tab container so the whole tab reacts as one surface.
- Docs: `README.md` Debian install example had drifted — `curl` downloaded the current release but `sudo dpkg -i` referenced an older filename. `scripts/release.sh` (wrapper) now rewrites both patterns together.

### Changed
- Desktop app: cold-start critical path no longer awaits the file-tree load. Timeline and density render first; the file tree fills in after (one fewer subprocess gating first-paint).
- Desktop app: on-mount empty-state text now shows "Loading your projects…" while the initial `listProjects` call is in flight, replacing the misleading "Select a project" text that briefly flashed in 0.18.4 after the hang fix exposed it.

### Internal
- New test-time guard (`app/src/commands/mod.rs`) scans every `.rs` under `commands/` and fails `cargo test` if any `#[tauri::command]` is declared without `async fn`. Seven fixture tests cover doc comments, stacked attributes, rename-form, visibility variants, and the block-comment edge case.
- New concurrency proof (`UNF_SLOW_MS` debug-build shim + `#[test] fn concurrent_run_unf_global_parallelizes`) asserts `spawn_blocking` actually offloads: two concurrent 1.5s calls complete in <2.5s, not 3s. Any regression that serializes the blocking work on one thread fails the test with a timing message.
- `AppError::JoinFailed` variant added for `tokio::task::JoinError` (distinct from `SpawnFailed` = `Command::new` failure). Preserves panic payload for diagnostics.

## [0.18.3] - 2026-04-01
### Fixed
- Desktop app: white screen on launch (Biome --unsafe removed Svelte template imports)
- Desktop app: "All" tab showed capped 5,000 instead of true snapshot total
- Desktop app: large diffs (>5K lines) no longer crash the WebView — shows truncated message with opt-in
- Desktop app: long file paths in diff toolbar now truncate with ellipsis instead of wrapping

## [0.18.2] - 2026-04-01
### Performance
- Startup: eliminated tab waterfall (N×4 → 4 CLI process spawns)
- Tab switch: show cached data immediately, skip redundant IPC calls (4 → 1)
- Eliminated all race conditions via request generation counter
- Filter changes debounced (150ms) to prevent rapid-fire IPC
- Diff view: replaced `max-content` grid with `1fr` to avoid per-line layout measurement
- File tree query limit reduced from 100,000 to 5,000 entries
- `find_unf()` binary path cached for process lifetime (OnceLock)
- Tab state persisted to localStorage for instant app restart (stale-while-revalidate)

### Changed
- CSS architecture: new `reset.css`, `fonts.css`, `layout.css` separation
- Data-loading logic extracted from App.svelte to `data-loader.ts`
- Diff rendering helpers extracted to `diff-helpers.ts`
- App.svelte reduced from 468 to 190 lines

### Fixed
- Global tab polling was silently skipped (selectedProject guard)
- Biome linter now checks all 28 TypeScript/Svelte files (was only 5 config files)

## [0.18.1] - 2026-03-31
### Fixed
- `unf restart` no longer leaves a duplicate sentinel running
- `unf config` now reports the correct project count (was undercounting)
- `unf status` in an unwatched directory no longer says "stopped unexpectedly." Three cases now: never watched, previously watched but inactive, and actively watching

## [0.18.0] - 2026-03-31
### Changed
- Desktop app: "All" tab is now permanent (can't be closed). New "+" button to add project tabs
- Internal: split large modules (`log`, `db`) into smaller files. No behavior change

### Fixed
- Corrected `--include` flag reference in README (belongs to `log`, not `diff`)
- Fixed invalid time format in website demo (`14:32:07` is not a valid `--at` value)
- Website no longer claims every mutating command supports `--dry-run` (only `restore` and `prune` do)
- Stale Debian install URLs in README

### Added
- CI workflow on GitHub Actions

## [0.17.16] - 2026-03-28
### Fixed
- Sentinel detects and respawns zombie daemons (crashed processes that `kill(pid,0)` couldn't distinguish from alive)
- `flock` guard prevents multiple sentinels from accumulating
- `spawn_daemon()` retains `Child` handle to prevent zombie creation

### Added
- Data freshness check: sentinel verifies snapshots are actively being recorded, restarts daemon on first staleness
- E2E tests for zombie detection, flock, and stop-no-loop (Linux + macOS)

## [0.17.11] - 2026-03-18
### Fixed
- Histogram time range: drag-to-create was immediately cleared by $effect (session selection unaffected)
### Added
- Range selection state machine extracted to `rangeSelection.ts` with 21 unit tests (vitest)
- Resource leak tests refined (removed flaky health check from SQLite FD test)

## [0.17.9] - 2026-03-18
### Added
- Linux ARM64 (aarch64-unknown-linux-gnu) build target and .deb package
- CHANGELOG.md, CONTRIBUTING.md
- Dual MIT/Apache-2.0 license (matching ripgrep/bat/fd)
### Changed
- Homebrew formula supports ARM64 Linux
- All docs polished for OSS readiness

## [0.17.8] - 2026-03-17
### Added
- .deb package in staging and release pipelines
- Public CLAUDE.md for contributors
- Download analytics tooling (CloudFront logs)

### Changed
- Source-available release on homebrew-unf
- Resource leak tests (FD, RSS, SQLite cleanup)
- Website: Google Analytics, OG image, clean URLs, mobile nav

## [0.17.7] - 2026-02-25
### Changed
- Website: SFW/NSFW toggle with neumorphic UI, cross-tab sync

## [0.17.6] - 2026-02-19
### Changed
- Website: hero animation polish, two-pane app mockup redesign

## [0.17.5] - 2026-02-19
### Fixed
- Commands now work from subdirectories of watched projects (ancestor walk)
- Desktop app resolves `unf` binary path for GUI launch

## [0.17.4] - 2026-02-18
### Fixed
- Desktop app: resolve `unf` binary path (macOS GUI apps don't inherit shell PATH)

## [0.17.3] - 2026-02-18
### Changed
- Shared test infrastructure, E2E script fixes

## [0.17.2] - 2026-02-18
### Changed
- `unf list` output rewritten with dynamic column alignment, colored status, time ranges

## [0.17.1] - 2026-02-18
### Changed
- Website: CSS extraction, contact page, unified terminal styling

## [0.17.0] - 2026-02-17
### Added
- AWS infrastructure: S3 buckets, CloudFront, ACM cert, Route 53 DNS
- Release pipeline: staging-to-production promotion (no rebuild)
- CloudFront access logging for download analytics

### Changed
- Homebrew formulas point to downloads.unfudged.io

## [0.16.2] - 2026-02-17
### Fixed
- Flaky concurrent worktree load test marked `#[ignore]` on CI

## [0.16.1] - 2026-02-17
### Changed
- Website: eliminated AI writing patterns, sharpened narrative

## [0.16.0] - 2026-02-17
### Added
- Tech whitepaper page (tech.html)
- Use case carousel with AI agent disaster scenarios

## [0.15.0] - 2026-02-16
### Added
- Tauri desktop app (macOS, universal DMG)
- Homebrew Cask: `brew install --cask cyrusradfar/unf/unfudged`
- Landing page

## [0.14.0] - 2026-02-16
### Changed
- Release binaries hosted on public homebrew-unf repo

## [0.13.0] - 2026-02-16
### Added
- `unf recap` command for AI agent context reconstruction (--json, --global, --since)

## [0.12.0] - 2026-02-15
### Added
- Session detection: `unf log --sessions`, `unf diff --session`, `unf restore --session`

## [0.11.0] - 2026-02-15
### Added
- Desktop app: global density histogram
- Interactive time-range filtering

### Fixed
- Per-row scrollbars in diff/raw view

## [0.10.0] - 2026-02-15
### Added
- Sentinel watchdog (two-process reliability)
- Intent registry (intent.json)
- Audit log (audit.log)

## [0.9.0] - 2026-02-15
### Added
- `unf log --global` with cross-project merge
- `--include-project` / `--exclude-project` filters
- Desktop app: Global tab, project-aware views

## [0.8.1] - 2026-02-14
### Fixed
- Flaky load tests: fixed JSON parsing for paginated output, poll-based waits

## [0.8.0] - 2026-02-13
### Added
- Desktop app: multi-filter autocomplete with keyboard nav

## [0.7.1] - 2026-02-13
### Added
- Unified filter status bar

### Fixed
- Diff view infinite loop
- Search breaking row expansion

## [0.7.0] - 2026-02-13
### Added
- Contextual diff viewer with Shiki syntax highlighting
- Word-level intra-line diffs, language-aware context
- Session detection on histogram

## [0.6.1] - 2026-02-13
### Fixed
- Tab switch stale data
- Svelte 5 effect contamination
- File tree entry cap removed

## [0.6.0] - 2026-02-12
### Changed
- UI: 2-column + topbar layout
- Resizable sidebar, histogram range selector, tab persistence

## [0.5.7] - 2026-02-12
### Fixed
- `unf diff --at` single-point comparison
- Unified diff output with hunk headers and context
- Test isolation with UNF_HOME

## [0.5.6] - 2026-02-11
### Changed
- Removed per-project PID fallbacks
- Hidden legacy `init` command (use `watch` instead)

## [0.5.5] - 2026-02-11
### Fixed
- Boot resilience: clear stopped sentinels
- Orphan cleanup: prune missing projects

## [0.5.4] - 2026-02-11
### Fixed
- `unf stop` preserves registry and autostart

## [0.5.3] - 2026-02-11
### Changed
- Unified CLI output patterns
- Registry auto-recovery from corrupt files

## [0.5.2] - 2026-02-11
### Changed
- `unf watch` 386x faster on large repos

## [0.5.1] - 2026-02-11
### Changed
- Always show line deltas in `unf log` output (no more hidden columns)

## [0.5.0] - 2026-02-11
### Added
- Enhanced `unf log` with inline stats
- Magic-number binary detection
- Single global daemon

### Changed
- 398 tests passing

## [0.4.4] - 2026-02-11
### Fixed
- `unf stop` kills stuck CLI processes
- Infinite loop in `unf log` with glob filters

## [0.4.3] - 2026-02-10
### Added
- Load/stress tests (burst capture, debounce, multi-worktree)

## [0.4.2] - 2026-02-10
### Added
- `--project` global flag for remote project management
- `unf list --verbose` with tracked files and activity times

## [0.4.1] - 2026-02-10
### Added
- Self-documenting `--help` with examples
- E2E test infrastructure

## [0.3.0] - 2026-02-09
### Added
- Developer README
- Stress test validation

## [0.2.0] - 2026-02-09
### Added
- `unf log` with keyset pagination, file/directory/project scoping
- `--since` time filter, TTY-aware output

## [0.1.0] - 2026-02-09
### Added
- Initial release: 6 CLI commands
- Background daemon with OS-native file watching
- BLAKE3 content-addressable storage
- SQLite metadata with WAL mode
- .gitignore filtering, 3-second debounce
- 158 tests
