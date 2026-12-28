# UNFUDGED

A filesystem flight recorder. Captures every text-based file change in real-time.

**Recover from any mistake in seconds:** fat-finger deletes, botched refactors, AI agent chaos. If you saved it, `unf` has it.

- **Zero-commit workflow** — if you saved it, `unf` has it. No git overhead.
- **Hardware-level undo** — recover from autonomous agent disasters in seconds.
- **Ghost file recovery** — recover files never tracked by git.
- **Minute-by-minute diffs** — see exactly what changed.

## Install

### Homebrew (macOS & Linux)

```bash
brew install cyrusradfar/unf/unf
```

### Debian / Ubuntu

```bash
curl -fsSLO https://downloads.unfudged.io/releases/v0.23.0/unf_0.23.0_amd64.deb
sudo dpkg -i unf_0.23.0_amd64.deb
```

For ARM64:
```bash
curl -fsSLO https://downloads.unfudged.io/releases/v0.23.0/unf_0.23.0_arm64.deb
sudo dpkg -i unf_0.23.0_arm64.deb
```

### Desktop app (macOS)

```bash
brew install --cask cyrusradfar/unf/unfudged
```

### Build from source

```bash
git clone https://github.com/cyrusradfar/homebrew-unf.git
cd homebrew-unf
cargo build --release
# Binary at target/release/unf
```

## Quick start

```bash
cd ~/my-project
unf watch       # Start recording file changes (also scans existing eligible files)
# ... work normally ...
unf log src/main.rs          # See every saved version
unf diff --at "5m"           # What changed in the last 5 minutes?
unf restore --at 10m         # Roll back to 10 minutes ago
```

## CLI reference

| Command | Description |
|---------|-------------|
| `unf watch` | Start watching the current directory (registers + starts daemon, then baseline-scans existing eligible files and symlinks in the background) |
| `unf watch --force-watch-gitignore` | Also record gitignored files and hidden dotfiles |
| `unf watch --unignore-dir <NAME>` | Also record an excluded directory, such as `target`, or a git path, such as `.git/hooks` (repeatable) |
| `unf unwatch` | Stop watching the current directory |
| `unf status` | Watcher status, recent snapshot stats, and prune reminders |
| `unf log <file>` | Timeline of all recorded versions of a file |
| `unf log --since <time> --until <time>` | Filter log to a time range |
| `unf diff --at <time>` | Show changes since a point in time |
| `unf log --include <glob>` | Filter log to matching files |
| `unf log --global` | Timeline across every watched project, not just this one |
| `unf log --global --include-project <path>` | Restrict a global log to specific projects (repeatable) |
| `unf log --global --exclude-project <path>` | Drop specific projects from a global log (repeatable) |
| `unf restore --at <time>` | Restore files and symlinks to a point in time |
| `unf restore --at <time> <file>` | Restore a specific file |
| `unf cat --at <time> <file>` | Print a file's contents at a point in time |
| `unf list` | List all watched projects |
| `unf prune --older-than <time>` | Trim history older than a threshold in this project. Keeps the newest snapshot per current file; deleted-file history expires after the cutoff |
| `unf prune --all-projects` | Same, across every registered project. Cannot be undone. Asks before emptying a project; refuses without a terminal unless `--yes` |
| `unf prune --all-projects --yes` | Confirm an all-projects prune even if it would leave a project with no snapshots at all |
| `unf config` | Show storage location and disk usage |
| `unf config --move-storage <path>` | Move storage to a new location |
| `unf recap` | Summarize recent session activity |
| `unf stop` | Stop the global daemon |
| `unf restart` | Restart the global daemon |

```
Time formats: 5m (minutes), 2h (hours), 1d (days),
              "2026-08-25 21:10:03" (local), or 2026-08-25T21:10:03Z (UTC)
```

Quote the local form. Unquoted, your shell splits it and `unf` reads the
trailing offset as a flag.

## How it works

- **Daemon model** — `unf watch` starts a global daemon that watches all registered directories using OS-native APIs (FSEvents on macOS, inotify on Linux).
- **Baseline scan on watch** — When the daemon starts watching a project, it scans the existing tree in the background and records eligible files and symlinks. The scan uses the same filter rules as the live watcher: `.gitignore` (including directory patterns and negation), hidden-file rules, excluded directories, `--force-watch-gitignore`, `--unignore-dir`, ignored extensions, and binary detection. It records regular files and symlinks, including broken symlinks; never follows symlinks or descends through a symlinked directory; skips directories, sockets, FIFOs, and devices; and stores Unix permission bits with regular files. The daemon processes at most 25 paths per project per loop tick, so live events keep flowing. Existing files appear as `created` snapshots at scan time. Unchanged files (same content hash, kind, and mode) add no snapshot row and no CAS object. A completion marker stores a fingerprint of `--force-watch-gitignore` plus the sorted `--unignore-dir` list. One scan runs on first watch, when a project has no marker yet (for example as an upgrade backfill, or a store restored without a marker), and when those settings change; narrowing settings keeps old history, and interrupted scans retry and deduplicate. **Limit:** the scan is not offline reconciliation, which is deferred. If a project restarts with the same settings marker, files changed or deleted while the daemon was off are not rescanned or recorded as deletes; they wait for a future live event.
- **Content-Addressable Storage** — Files are hashed with BLAKE3. Identical content is stored once; snapshots reference it by hash. New objects are written as zstd-compressed `UNFOBJ01` envelopes under `objects/zst/<prefix>/<suffix>` (zstd level 3, or stored verbatim inside the envelope when compression would grow the payload). Reads decompress transparently and verify the BLAKE3 hash of the original bytes, so `cat`, `diff`, `restore`, `log`, and the desktop app keep receiving the original content; corrupt or truncated objects return a clear integrity error, never garbage bytes. Legacy raw objects at `objects/<prefix>/<suffix>` stay readable and are never rewritten; both layouts can coexist. Snapshot `size_bytes` and `log --json` `bytes` remain original uncompressed sizes; `unf status`/`unf config` store size reports real on-disk bytes. Schema v5 marks the compressed-object format: older databases migrate on open with snapshots intact, and a store whose schema is newer than the CLI supports is refused with an upgrade message (`brew upgrade unf`) before any migration or write. The desktop app and Cask need no changes; existing CLI `--json` shapes are unchanged.
- **SQLite metadata** — Timestamps, paths, and hashes in SQLite with WAL mode for concurrent access.
- **Smart batching** — 3-second debounce window prevents rapid saves from bloating storage, with a 15-second maximum hold so a sustained burst still gets recorded as it happens.
- **Text-only** — Binary files are detected and skipped. Only text snapshots are kept.
- **Symlinks** — Symlinks are recorded by target path and restored as symlinks; UNF does not follow them. Path filters apply to the link path.
- **Permissions** — On macOS and Linux, Unix permission bits (including the executable bit) are stored with regular files and restored.
- **Respects `.gitignore`** — Files your `.gitignore` excludes are not recorded, and hidden dotfiles are skipped. Run `unf watch --force-watch-gitignore` to record them anyway. The setting stays on for that project until you run plain `unf watch` again. Warning: secrets in ignored files, such as `.env.local`, go into the recording.
- **Excluded directories** — UNF skips `.git`, `node_modules`, `target`, `.next`, `__pycache__`, `.venv`, `venv`, `.tox`, `dist`, and `build` in every project. These directories are large and they change on every build. Run `unf watch --unignore-dir target` to record one of them in a project; repeat the flag for more. UNF skips `.git` as a whole directory, and the flag refuses that bare name. Recording git's object store while git rewrites it could damage the repository.
- **Git paths** — Git does not track the files inside `.git`, so git cannot recover them. UNF records three of them on request: `unf watch --unignore-dir .git/hooks`, `--unignore-dir .git/config`, and `--unignore-dir .git/info/exclude`. Use this when an agent writes a hook or changes a remote. Every other path inside `.git` stays refused, and the flag gives you the reason. `.git/objects` holds gigabytes that git rewrites constantly. A restore of a stale `.git/refs` entry would point the repository at the wrong commit. `.git/index`, `.git/logs`, and `.git/modules` are refused too. UNF refuses them twice: once in the flag, and again in the recorder, so an edited settings file cannot record the object store.
  - **Cost is low.** This is not like `target`. A new repository holds 14 hooks, all of them inert `.sample` files that git never changes. UNF records them once, then records a hook only when you or an agent edits it. `.git/config` changes when a remote or a setting changes, which is rare.
  - **One flag is enough.** `.gitignore` never applies inside `.git`, so a git path does not need `--force-watch-gitignore`.
  - **Submodules are not covered.** A submodule keeps its `.git` as a file, not as a directory. That file points into the parent `.git/modules` directory, and UNF refuses that path. So `--unignore-dir .git/hooks` records the hooks of the current repository only.
  - **Restore care.** `unf restore` can put back an old `.git/config` and revert a remote URL. UNF always takes a safety snapshot before it restores, so you can get the current file back.
- **Both flags together** — Most projects also list these directories in `.gitignore`, so two rules exclude the same directory. `--unignore-dir` lifts UNF's built-in rule only. For `target` in a typical Rust project, run `unf watch --unignore-dir target --force-watch-gitignore`. With one flag alone, the directory stays unrecorded. `unf watch` warns you when this happens. Expect the store to grow: `unf status` shows the size, and `unf prune --older-than 7d` frees space.
- **Pruning and retention** — `unf prune --older-than 30d` reclaims space without deleting every snapshot before the cutoff. For each file path it keeps every snapshot at or after the cutoff, plus the newest snapshot of each current file (the anchor) even when that anchor is older than the cutoff. A file deleted at or after the cutoff keeps its delete row and the newest content snapshot before it, so restoring to before the delete still works. Once a delete is older than the cutoff, the delete row and its anchor expire. `--dry-run`, the confirmation gate, and the real run share the same keep set; CAS garbage collection removes unreferenced objects and keeps objects referenced by anchors. For `unf prune --all-projects`, if the cutoff would leave any project with zero snapshots, UNF asks on a terminal or refuses without one unless you pass `--yes`; routine prunes that leave history behind run unattended. Single-project `unf prune` does not prompt or refuse. Automatic retention decay is planned.

Resource targets: <1% CPU, <100MB RAM. Local-first, zero data leaves the machine.

## Desktop app development

The macOS app is Tauri-based. To build locally:

```bash
cd app && npm ci --prefix ui
cargo install tauri-cli --locked
cargo tauri dev
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build, test, and submission guidelines.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.
