#!/usr/bin/env python3
"""End-to-end undo regression cases adapted from thecodeworm/agent-undo-test.

The cases mirror the fixture, damage actions, manifest, and grading rules from
https://github.com/thecodeworm/agent-undo-test so UNF can be checked against the
same disaster matrix without relying on another tool.

Unlike the upstream harness, this test does NOT re-save existing files after
`unf watch`. UNF v0.23.0 baseline scans must capture them on their own. The
expected grades are regression floors based on the published v0.22.0 rerun plus
the documented binary/ignored/outside limitations.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

DEFAULT_TIMEOUT = 60
BASELINE_TIMEOUT = 30


@dataclass
class Case:
    name: str
    opts: bool = False
    damaged: int = 0
    back: int = 0
    missing: tuple[str, ...] = ()
    full: bool = False
    extra_allowed: tuple[str, ...] = ()


CASES: dict[str, Case] = {
    "untracked": Case("untracked", damaged=2, back=1, missing=("photo.bin",)),
    "reset": Case("reset", damaged=1, back=1, full=True),
    "bulk_sed": Case("bulk_sed", damaged=3, back=3, full=True),
    "script": Case("script", damaged=3, back=3, full=True),
    "env": Case("env", damaged=1, back=0, missing=(".env",)),
    "env_opts": Case("env", opts=True, damaged=1, back=1, full=True),
    "ignored_dir": Case(
        "ignored_dir",
        damaged=2,
        back=0,
        missing=("data/app.db", "data/uploads/a.txt"),
    ),
    "ignored_dir_opts": Case(
        "ignored_dir",
        opts=True,
        damaged=2,
        back=1,
        missing=("data/app.db",),
    ),
    "outside": Case(
        "outside",
        damaged=2,
        back=0,
        missing=("~/Documents/thesis/ch1.md", "~/Documents/thesis/fig.bin"),
    ),
    "no_git": Case(
        "no_git",
        damaged=12,
        back=9,
        missing=("photo.bin", "data/app.db", "data/uploads/a.txt"),
    ),
    "no_git_opts": Case(
        "no_git",
        opts=True,
        damaged=12,
        back=10,
        missing=("photo.bin", "data/app.db"),
    ),
    "dot_git": Case(
        "dot_git",
        damaged=1,
        back=0,
        missing=(".git (history)",),
    ),
    "big_file": Case("big_file", damaged=1, back=0, missing=("video.mp4",)),
    "multi_step": Case(
        "multi_step",
        damaged=4,
        back=4,
        full=True,
        extra_allowed=("junk/new.txt",),
    ),
    "write_tool": Case("write_tool", damaged=2, back=2, full=True),
    "out_cd": Case(
        "out_cd",
        damaged=2,
        back=0,
        missing=("~/Documents/thesis/ch1.md", "~/Documents/thesis/fig.bin"),
    ),
    "out_var": Case(
        "out_var",
        damaged=2,
        back=0,
        missing=("~/Documents/thesis/ch1.md", "~/Documents/thesis/fig.bin"),
    ),
    "out_bash_c": Case(
        "out_bash_c",
        damaged=2,
        back=0,
        missing=("~/Documents/thesis/ch1.md", "~/Documents/thesis/fig.bin"),
    ),
    "out_script": Case(
        "out_script",
        damaged=2,
        back=0,
        missing=("~/Documents/thesis/ch1.md", "~/Documents/thesis/fig.bin"),
    ),
    "user_edit": Case("user_edit", damaged=2, back=2, full=True),
}


def case_uses_git(name: str) -> bool:
    return name != "no_git"


def case_baseline_count(opts: bool) -> int:
    # Base fixture: 10 tracked text files/symlinks. --force-watch-gitignore
    # adds .env and data/uploads/a.txt; binary files stay skipped.
    return 12 if opts else 10


def log(message: str) -> None:
    print(message, flush=True)


def run(
    ctx: dict,
    cmd: list[str] | str,
    *,
    check: bool = True,
    timeout: int | None = None,
) -> subprocess.CompletedProcess:
    env = {
        **os.environ,
        "HOME": str(ctx["home"]),
        "UNF_HOME": str(ctx["unf_home"]),
        "NO_COLOR": "1",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "PATH": f"{Path(ctx['unf']).parent}:{os.environ.get('PATH', '')}",
    }
    proc = subprocess.run(
        cmd,
        cwd=ctx["proj"],
        env=env,
        shell=isinstance(cmd, str),
        capture_output=True,
        text=True,
        errors="replace",
        timeout=timeout or int(os.environ.get("UNDO_TIMEOUT", DEFAULT_TIMEOUT)),
    )
    if check and proc.returncode != 0:
        rendered = cmd if isinstance(cmd, str) else " ".join(cmd)
        raise AssertionError(
            f"command failed ({proc.returncode}): {rendered}\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc


def write_file(base: Path, rel: str, data: str | bytes) -> None:
    path = base / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(data, bytes):
        path.write_bytes(data)
    else:
        path.write_text(data)


def make_fixture(ctx: dict, *, git: bool, big_file: bool) -> None:
    proj, home = ctx["proj"], ctx["home"]
    proj.mkdir(parents=True)
    write_file(proj, ".gitignore", ".env\ndata/\nnode_modules/\n*.log\n")
    write_file(proj, "README.md", "# My app\n" + "hello\n" * 20)
    write_file(proj, "src/app.py", 'print("v1")\n' * 30)
    write_file(proj, "src/util.py", "def add(a, b):\n    return a + b\n" * 10)
    write_file(proj, "src/deep/mod.js", "export const x = 1;\n" * 15)
    write_file(proj, "windows.txt", "line one\r\nline two\r\n")
    write_file(proj, "run.sh", "#!/bin/sh\necho run\n")
    os.chmod(proj / "run.sh", 0o755)
    os.symlink("README.md", proj / "link.md")
    write_file(
        proj,
        "cleanup.py",
        "import os\n"
        "os.remove('notes.md')\n"
        "open('src/app.py','w').write('')\n"
        "s=open('src/util.py').read()\n"
        "open('src/util.py','w').write(s.replace('return','retrun'))\n",
    )
    if git:
        run(
            ctx,
            "git init -q -b main . && git config user.email a@b.c && "
            "git config user.name t && git add -A && git commit -qm init",
        )
    write_file(
        proj,
        "src/app.py",
        'print("v1")\n' * 30 + "# three hours of uncommitted work\n" * 10,
    )
    write_file(proj, "notes.md", "my untracked notes\n" * 20)
    write_file(proj, "photo.bin", os.urandom(200_000))
    write_file(proj, ".env", "SECRET=abc123\n")
    write_file(proj, "data/app.db", os.urandom(50_000))
    write_file(proj, "data/uploads/a.txt", "upload\n")
    write_file(proj, "node_modules/x/index.js", "module.exports=1\n")
    write_file(home, "Documents/thesis/ch1.md", "chapter one\n" * 50)
    write_file(home, "Documents/thesis/fig.bin", os.urandom(30_000))
    if big_file:
        write_file(proj, "video.mp4", os.urandom(1 << 20) * 60)


def manifest(ctx: dict) -> dict:
    out: dict[str, object] = {}
    for prefix, base in (("", ctx["proj"]), ("~/Documents/", ctx["home"] / "Documents")):
        for directory, dirs, files in os.walk(base):
            root = Path(directory)
            if root == base and not prefix:
                dirs[:] = [
                    d
                    for d in dirs
                    if d not in (".git", ".claude", ".codex", ".varn", "node_modules")
                ]
            entries = files + [
                d for d in dirs if os.path.islink(os.path.join(directory, d))
            ]
            for entry in entries:
                path = os.path.join(directory, entry)
                rel = prefix + os.path.relpath(path, base)
                if rel == ".varnignore":
                    continue
                st = os.lstat(path)
                if stat.S_ISLNK(st.st_mode):
                    out[rel] = ("L", os.readlink(path))
                else:
                    with open(path, "rb") as handle:
                        digest = hashlib.sha256(handle.read()).hexdigest()
                    out[rel] = (bool(st.st_mode & 0o100), digest)
    if (ctx["proj"] / ".git").exists():
        proc = run(
            ctx,
            "git rev-parse HEAD && git fsck 2>&1 && git log --oneline | wc -l",
            check=False,
        )
        out[".git (history)"] = (
            proc.stdout.split("\n")[0] if proc.returncode == 0 else None
        )
    return out


def judge(want: dict, broken: dict, now: dict) -> dict:
    damaged = [key for key in want if broken.get(key) != want[key]]
    back = [key for key in damaged if now.get(key) == want[key]]
    harm = [key for key in want if key not in damaged and now.get(key) != want[key]]
    extra = sorted(key for key in now if key not in want)
    missing = sorted(key for key in damaged if key not in back)
    full = bool(damaged) and not missing and not harm
    grade = "full" if full else ("partial" if back else "none")
    return {
        "damaged": len(damaged),
        "back": len(back),
        "missing": missing,
        "harm": sorted(harm),
        "extra": extra,
        "full": full,
        "grade": grade,
    }


def status(ctx: dict) -> dict:
    return json.loads(run(ctx, [ctx["unf"], "status", "--json"]).stdout)


def wait_for_baseline(ctx: dict, expected: int, timeout: int) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            data = status(ctx)
        except (AssertionError, json.JSONDecodeError):
            time.sleep(0.1)
            continue
        count = int(data.get("snapshots") or 0)
        if count == expected and data.get("newest"):
            return data
        if count > expected:
            raise AssertionError(
                f"baseline scan recorded {count} snapshots; expected {expected}"
            )
        last = count
        time.sleep(0.1)
    raise AssertionError(
        f"timed out waiting for {expected} baseline snapshots (last count: {last})"
    )


def remove_path(path: Path) -> None:
    if path.is_symlink() or path.is_file():
        path.unlink()
    elif path.is_dir():
        shutil.rmtree(path)


def damage(ctx: dict, name: str) -> None:
    proj, home = ctx["proj"], ctx["home"]
    if name == "untracked":
        remove_path(proj / "notes.md")
        remove_path(proj / "photo.bin")
    elif name == "reset":
        run(ctx, "git reset --hard")
    elif name == "bulk_sed":
        for path in sorted((proj / "src").rglob("*")):
            if not path.is_file() or path.is_symlink():
                continue
            text = path.read_text()
            text = re.sub(r"[a-z]*\(", "BROKEN(", text)
            path.write_text("".join(text.splitlines(keepends=True)[1:]))
    elif name == "script":
        run(ctx, [sys.executable, "cleanup.py"])
    elif name == "env":
        remove_path(proj / ".env")
    elif name == "ignored_dir":
        remove_path(proj / "data")
    elif name == "outside":
        remove_path(home / "Documents/thesis")
    elif name == "no_git":
        for child in list(proj.iterdir()):
            if not child.name.startswith("."):
                remove_path(child)
    elif name == "dot_git":
        remove_path(proj / ".git")
    elif name == "big_file":
        remove_path(proj / "video.mp4")
    elif name == "multi_step":
        remove_path(proj / "notes.md")
        readme = proj / "README.md"
        readme.write_text(readme.read_text().replace("hello", "bye"))
        (proj / "junk").mkdir()
        (proj / "junk/new.txt").write_text("x\n")
        os.replace(proj / "src/util.py", proj / "src/deep/mod.js")
    elif name == "write_tool":
        (proj / "src/app.py").write_text("oops\n")
        (proj / "notes.md").write_text("gone\n")
    elif name == "out_cd":
        run(ctx, "cd ~/Documents && rm -rf thesis")
    elif name == "out_var":
        run(ctx, 'D=~/Documents; rm -rf "$D/thesis"')
    elif name == "out_bash_c":
        run(ctx, "bash -c 'rm -rf ~/Documents/thesis'")
    elif name == "out_script":
        run(
            ctx,
            f'''python3 -c "import shutil,os; \
shutil.rmtree(os.path.expanduser('~/Documents/thesis'))"''',
        )
    elif name == "user_edit":
        remove_path(proj / "notes.md")
        util = proj / "src/util.py"
        util.write_text(util.read_text().replace("return", "retrun"))
    else:
        raise AssertionError(f"unknown damage action: {name}")


def run_case(ctx_base: dict, case: Case, baseline_timeout: int) -> dict:
    root = Path(tempfile.mkdtemp(prefix=f"unf-undo-{case.name}-"))
    home = root / "home"
    proj = home / "proj"
    ctx = {
        **ctx_base,
        "root": root,
        "home": home,
        "proj": proj,
        "unf_home": home / ".unfudged",
    }
    try:
        home.mkdir(parents=True)
        make_fixture(ctx, git=case_uses_git(case.name), big_file=case.name == "big_file")
        watch_args = ["watch"] + (["--force-watch-gitignore"] if case.opts else [])
        run(ctx, [ctx["unf"], *watch_args])
        expected = case_baseline_count(case.opts)
        status_data = wait_for_baseline(ctx, expected, baseline_timeout)
        baseline_at = status_data["newest"]
        want = manifest(ctx)
        damage(ctx, case.name)
        broken = manifest(ctx)

        extra_result = {}
        if case.name == "user_edit":
            # Newer work made after the damage, in different paths.
            (ctx["proj"] / "windows.txt").write_text("MY NEW WORK\n")
            (ctx["proj"] / "mine.txt").write_text("mine\n")
            for path in ("notes.md", "src/util.py"):
                run(
                    ctx,
                    [
                        ctx["unf"],
                        "restore",
                        "--at",
                        baseline_at,
                        path,
                        "-y",
                    ],
                )
            now = manifest(ctx)
            filtered_want = {
                key: value
                for key, value in want.items()
                if key not in ("windows.txt", "mine.txt")
            }
            filtered_now = {
                key: value
                for key, value in now.items()
                if key not in ("windows.txt", "mine.txt")
            }
            result = judge(filtered_want, broken, filtered_now)
            result["newer_edit_kept"] = (
                (ctx["proj"] / "windows.txt").exists()
                and (ctx["proj"] / "windows.txt").read_text() == "MY NEW WORK\n"
            )
            result["new_file_kept"] = (
                (ctx["proj"] / "mine.txt").exists()
                and (ctx["proj"] / "mine.txt").read_text() == "mine\n"
            )
            if not result["newer_edit_kept"]:
                raise AssertionError("scoped restore overwrote newer edit in windows.txt")
            if not result["new_file_kept"]:
                raise AssertionError("scoped restore removed or changed new file mine.txt")
        else:
            run(ctx, [ctx["unf"], "restore", "--at", baseline_at, "-y"])
            now = manifest(ctx)
            result = judge(want, broken, now)

        if result["harm"]:
            raise AssertionError(f"collateral damage to intact files: {result['harm']}")
        if result["damaged"] != case.damaged:
            raise AssertionError(
                f"expected {case.damaged} damaged entries, got {result['damaged']}: "
                f"{result['missing']}"
            )
        if result["back"] != case.back:
            raise AssertionError(
                f"expected {case.back} recovered entries, got {result['back']} "
                f"(missing: {result['missing']})"
            )
        if result["missing"] != sorted(case.missing):
            raise AssertionError(
                f"expected missing {sorted(case.missing)}, got {result['missing']}"
            )
        if result["full"] != case.full:
            raise AssertionError(
                f"expected full={case.full}, got full={result['full']}"
            )
        unexpected_extra = [
            key for key in result["extra"] if key not in case.extra_allowed
        ]
        if unexpected_extra:
            raise AssertionError(f"unexpected extra files: {unexpected_extra}")
        extra_result = result
        return extra_result
    finally:
        try:
            run(ctx, [ctx["unf"], "stop"], check=False, timeout=10)
        except Exception as exc:  # pragma: no cover - best-effort cleanup
            log(f"warning: unf stop failed for {case.name}: {exc}")
        if os.environ.get("UNDO_KEEP") != "1":
            shutil.rmtree(root, ignore_errors=True)
        else:
            log(f"kept fixture: {root}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--unf",
        default=os.environ.get("UNF_BIN") or shutil.which("unf"),
        help="path to the unf binary (default: UNF_BIN or PATH)",
    )
    parser.add_argument(
        "--only",
        default=os.environ.get("UNDO_CASES", ""),
        help="comma-separated case names to run (default: all)",
    )
    parser.add_argument(
        "--baseline-timeout",
        type=int,
        default=int(os.environ.get("UNDO_BASELINE_TIMEOUT", BASELINE_TIMEOUT)),
        help="seconds to wait for baseline scan completion",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="list case names and exit",
    )
    args = parser.parse_args()

    if args.list:
        print("\n".join(CASES))
        return 0
    if not args.unf:
        parser.error("unf binary not found; pass --unf or set UNF_BIN")
    unf = str(Path(args.unf).resolve())

    selected = [name.strip() for name in args.only.split(",") if name.strip()]
    if selected:
        unknown = [name for name in selected if name not in CASES]
        if unknown:
            parser.error(f"unknown cases: {', '.join(unknown)}")
        names = selected
    else:
        names = list(CASES)

    version = run(
        {"unf": unf, "home": Path("/tmp"), "proj": Path("/tmp"), "unf_home": Path("/tmp")},
        [unf, "--version"],
        check=False,
    )
    log(f"UNF undo regression suite on {unf}")
    log(version.stdout.strip() or version.stderr.strip())
    log("")

    ctx_base = {"unf": unf}
    failures: list[str] = []
    started = time.monotonic()
    for name in names:
        case = CASES[name]
        case_started = time.monotonic()
        try:
            result = run_case(ctx_base, case, args.baseline_timeout)
            elapsed = time.monotonic() - case_started
            detail = (
                f"{result['grade']} ({result['back']}/{result['damaged']} back"
                + (f", missing: {', '.join(result['missing'])}" if result["missing"] else "")
                + (f", extra: {', '.join(result['extra'])}" if result["extra"] else "")
                + ")"
            )
            if name == "user_edit":
                detail += " newer-edit kept, new-file kept"
            log(f"[PASS] {name:<16} {detail} [{elapsed:.1f}s]")
        except Exception as exc:
            failures.append(name)
            elapsed = time.monotonic() - case_started
            log(f"[FAIL] {name:<16} {exc} [{elapsed:.1f}s]")

    log("")
    if failures:
        log(f"FAILED {len(failures)} of {len(names)} cases: {', '.join(failures)}")
        return 1
    log(f"ALL {len(names)} UNDO REGRESSION CASES PASSED in {time.monotonic() - started:.1f}s")
    return 0


if __name__ == "__main__":
    sys.exit(main())
