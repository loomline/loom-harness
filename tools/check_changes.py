#!/usr/bin/env python3
"""Run the checks that match local changes, or every CI gate with --all.

Compares the working tree (committed, staged, unstaged, and untracked files)
against a base ref, defaulting to ``origin/main`` and falling back to ``main``
and then ``HEAD``. Only the checks whose inputs changed are run:

- changed crate files: ``rustfmt --check`` on changed ``.rs`` files, clippy and
  tests for the affected crates, and the file-size ratchet
- workspace manifests (``Cargo.toml``, ``Cargo.lock``, ``rustfmt.toml``): the
  workspace-wide clippy and test commands
- ``Cargo.toml``, ``crates/loom-runtime/``, or ``crates/loom-embed/``: the
  feature-flag compilation matrix for ``loom-runtime`` and ``loom-embed``
- ``crates/loom-protocol/`` or ``docs/protocol/schema.json``: the protocol
  schema drift gate (``cargo test -p loom-protocol --all-features --test integration schema::``)
- crate/extension changes or ``tools/check_boundaries.py``: the harness
  boundary checks
- ``.agents/notes`` or note tooling: ``tools/verify_agent_notes.py``
- ``tools/``: the tool self-tests

``--all`` runs the exact commands of the CI gates.

Usage:
    python tools/check_changes.py [--base REF] [--all]
"""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path

DEFAULT_ROOT = Path(__file__).resolve().parents[1]
PYTHON = sys.executable or "python"

WORKSPACE_MANIFESTS = {"Cargo.toml", "Cargo.lock", "rustfmt.toml", ".rustfmt.toml"}
FEATURE_MATRIX_SPECS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("loom-runtime", ("extensions", "packages", "mcp", "app-server", "tasks")),
    (
        "loom-embed",
        ("extensions", "packages", "mcp", "app-server", "tools", "tasks", "scripting"),
    ),
)
PACKAGE_NAME_RE = re.compile(r'^\s*name\s*=\s*"(?P<name>[^"]+)"')
HUNG_TEST_RE = re.compile(r"^test\s+(?P<name>\S+)\s+has been running for over \d+ seconds")
CARGO_TEST_DONE_RE = re.compile(r"^test\s+(?P<name>\S+)\s+\.\.\.\s+(?:ok|FAILED|ignored)\b")
FAILED_TEST_RE = re.compile(r"^test\s+(?P<name>\S+)\s+\.\.\.\s+FAILED\b")
NEXTEST_FAILED_TEST_RE = re.compile(
    r"^(?:FAIL|TIMEOUT|LEAK-FAIL)\s+\[[^\]]+\]\s+(?:\([^)]+\)\s+)?(?P<name>.+?)\s*$"
)
DEFAULT_HUNG_TEST_GRACE_SECS = 10.0


@dataclass(frozen=True)
class Step:
    name: str
    command: list[str]


def git(root: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout


def resolve_base(root: Path, base: str | None) -> str:
    if base:
        candidates = [base]
    else:
        candidates = ["origin/main", "main", "HEAD"]
    for candidate in candidates:
        try:
            git(root, "rev-parse", "--verify", "--quiet", candidate)
        except subprocess.CalledProcessError:
            continue
        return candidate
    raise RuntimeError(f"no base ref found among: {', '.join(candidates)}")


def changed_paths(root: Path, base: str) -> list[str]:
    """Tracked changes since the merge-base plus untracked files."""
    merge_base = git(root, "merge-base", base, "HEAD").strip()
    diff = git(
        root, "diff", "--name-only", "--diff-filter=ACMR", "-z", merge_base
    )
    untracked = git(root, "ls-files", "--others", "--exclude-standard", "-z")
    paths = {part for part in (diff + untracked).split("\0") if part}
    return sorted(paths)


def crate_name(root: Path, crate_dir: Path) -> str:
    """Package name from crates/<dir>/Cargo.toml, falling back to the folder name."""
    manifest = crate_dir / "Cargo.toml"
    if manifest.is_file():
        in_package = False
        for line in manifest.read_text(encoding="utf-8").splitlines():
            stripped = line.strip()
            if stripped.startswith("["):
                in_package = stripped == "[package]"
                continue
            if in_package:
                match = PACKAGE_NAME_RE.match(line)
                if match:
                    return match.group("name")
    return crate_dir.name


def crate_for_path(root: Path, path: str) -> str | None:
    parts = Path(path).parts
    if len(parts) < 3 or parts[0] != "crates":
        return None
    crate_dir = root.joinpath("crates", parts[1])
    if not (crate_dir / "Cargo.toml").is_file():
        return None
    return crate_name(root, crate_dir)


def feature_matrix_steps(
    crates: tuple[str, ...] | None = None,
) -> list[Step]:
    """Build cargo check commands for each feature combination."""
    steps: list[Step] = []
    for crate, features in FEATURE_MATRIX_SPECS:
        if crates is not None and crate not in crates:
            continue
        steps.append(
            Step(
                f"feature matrix ({crate}: none)",
                ["cargo", "check", "-p", crate, "--no-default-features", "--all-targets"],
            )
        )
        for feat in features:
            steps.append(
                Step(
                    f"feature matrix ({crate}: {feat})",
                    [
                        "cargo",
                        "check",
                        "-p",
                        crate,
                        "--no-default-features",
                        "--features",
                        feat,
                        "--all-targets",
                    ],
                )
            )
        steps.append(
            Step(
                f"feature matrix ({crate}: all)",
                ["cargo", "check", "-p", crate, "--all-features", "--all-targets"],
            )
        )
    return steps


def has_nextest() -> bool:
    """Return True when cargo-nextest is installed on PATH."""
    return shutil.which("cargo-nextest") is not None


def _test_runner_command(*, use_nextest: bool, test_fail_fast: bool) -> tuple[list[str], list[str]]:
    """Return (runner prefix, fail-fast flags) for cargo nextest or cargo test."""
    if use_nextest:
        extra = ["--fail-fast"] if test_fail_fast else ["--no-fail-fast"]
        return (["cargo", "nextest", "run"], extra)
    extra = [] if test_fail_fast else ["--no-fail-fast"]
    return (["cargo", "test"], extra)


def plan_steps(
    changed: list[str],
    root: Path = DEFAULT_ROOT,
    *,
    test_fail_fast: bool = False,
    use_nextest: bool | None = None,
) -> list[Step]:
    changed = sorted(set(changed))
    steps: list[Step] = []

    rust_changed = [path for path in changed if path.endswith(".rs")]
    crate_changed = [path for path in changed if path.startswith("crates/")]
    crates = sorted(
        {
            name
            for path in crate_changed
            if (name := crate_for_path(root, path)) is not None
        }
    )
    workspace_wide = any(path in WORKSPACE_MANIFESTS for path in changed) or any(
        path.endswith(".rs") and not path.startswith("crates/") for path in changed
    )
    nextest = has_nextest() if use_nextest is None else use_nextest
    test_prefix, test_extra = _test_runner_command(
        use_nextest=nextest,
        test_fail_fast=test_fail_fast,
    )

    if rust_changed:
        steps.append(
            Step(
                "rustfmt",
                ["rustfmt", "--edition", "2024", "--check", *rust_changed],
            )
        )

    if workspace_wide:
        steps.append(
            Step(
                "cargo clippy",
                [
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--all-features",
                    "--",
                    "-D",
                    "warnings",
                ],
            )
        )
        steps.append(
            Step(
                "cargo test",
                [*test_prefix, "--workspace", "--all-features", *test_extra],
            )
        )
    elif crates:
        packages: list[str] = []
        for crate in crates:
            packages.extend(["-p", crate])
        steps.append(
            Step(
                "cargo clippy",
                [
                    "cargo",
                    "clippy",
                    *packages,
                    "--all-targets",
                    "--all-features",
                    "--",
                    "-D",
                    "warnings",
                ],
            )
        )
        steps.append(
            Step(
                "cargo test",
                [*test_prefix, *packages, "--all-features", *test_extra],
            )
        )

    if nextest and (workspace_wide or "loom-embed" in crates):
        steps.append(
            Step(
                "cargo doctest",
                ["cargo", "test", "-p", "loom-embed", "--doc", "--all-features"],
            )
        )

    if any(
        path.startswith("crates/loom-protocol/") or path == "docs/protocol/schema.json"
        for path in changed
    ):
        steps.append(
            Step(
                "protocol schema",
                [
                    "cargo",
                    "test",
                    "-p",
                    "loom-protocol",
                    "--all-features",
                    "--test",
                    "integration",
                    "schema::",
                ],
            )
        )

    matrix_crates: list[str] = []
    if "Cargo.toml" in changed:
        matrix_crates = [crate for crate, _ in FEATURE_MATRIX_SPECS]
    else:
        for crate, _ in FEATURE_MATRIX_SPECS:
            if any(path.startswith(f"crates/{crate}/") for path in changed):
                matrix_crates.append(crate)
    if matrix_crates:
        steps.extend(feature_matrix_steps(tuple(matrix_crates)))

    if rust_changed or any(
        path in {"tools/check_file_size.py", "tools/file-size-baseline.json"}
        for path in changed
    ):
        steps.append(
            Step("file size", [PYTHON, "tools/check_file_size.py"])
        )

    if crate_changed or any(
        path.startswith("extensions/") or path == "tools/check_boundaries.py"
        for path in changed
    ):
        steps.append(Step("boundaries", [PYTHON, "tools/check_boundaries.py"]))

    notes_inputs = (".agents/notes/", "tools/verify_agent_notes.py", "tools/new_agent_note.py")
    if any(path.startswith(notes_inputs) for path in changed):
        steps.append(
            Step("agent notes", [PYTHON, "tools/verify_agent_notes.py"])
        )

    if any(path.startswith("tools/") for path in changed):
        steps.append(
            Step(
                "tool tests",
                [PYTHON, "-m", "unittest", "discover", "-s", "tools/tests", "-p", "test_*.py"],
            )
        )

    return steps


def full_plan(
    *,
    test_fail_fast: bool = False,
    use_nextest: bool | None = None,
) -> list[Step]:
    """The exact commands run by .github/workflows/checks.yml."""
    nextest = has_nextest() if use_nextest is None else use_nextest
    test_prefix, test_extra = _test_runner_command(
        use_nextest=nextest,
        test_fail_fast=test_fail_fast,
    )
    return [
        Step("cargo fmt", ["cargo", "fmt", "--all", "--", "--check"]),
        Step(
            "cargo clippy",
            [
                "cargo",
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
        ),
        Step(
            "protocol schema",
            [
                "cargo",
                "test",
                "-p",
                "loom-protocol",
                "--all-features",
                "--test",
                "integration",
                "schema::",
            ],
        ),
        Step(
            "cargo test",
            [*test_prefix, "--workspace", "--all-features", *test_extra],
        ),
        *(
            [
                Step(
                    "cargo doctest",
                    ["cargo", "test", "-p", "loom-embed", "--doc", "--all-features"],
                )
            ]
            if nextest
            else []
        ),
        *feature_matrix_steps(),
        Step("agent notes", [PYTHON, "tools/verify_agent_notes.py"]),
        Step("file size", [PYTHON, "tools/check_file_size.py"]),
        Step("boundaries", [PYTHON, "tools/check_boundaries.py"]),
        Step(
            "tool tests",
            [PYTHON, "-m", "unittest", "discover", "-s", "tools/tests", "-p", "test_*.py"],
        ),
    ]


def _terminate_process(proc: subprocess.Popen[str]) -> None:
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def _is_nextest_step(step: Step) -> bool:
    return step.command[:2] == ["cargo", "nextest"]


def _run_step_monitored(
    step: Step,
    root: Path,
    *,
    step_timeout: float | None,
    hung_test_grace: float | None,
) -> tuple[int, str | None, list[str]]:
    """Run one step, streaming output and aborting on step timeout or hung tests.

    ``cargo nextest`` enforces per-test timeouts natively via ``.config/nextest.toml``
    (``slow-timeout``) without killing sibling tests, so the whole-process hung-test
    watchdog only applies to fallback ``cargo test`` invocations.
    """
    proc = subprocess.Popen(
        step.command,
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    failed_tests: list[str] = []
    seen_failed: set[str] = set()
    abort_reason: list[str] = []
    watch_cargo_hung = hung_test_grace is not None and not _is_nextest_step(step)
    hung_lock = threading.Lock()
    hung_tests: dict[str, float] = {}
    done_event = threading.Event()

    def reader() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            sys.stdout.write(line)
            sys.stdout.flush()
            stripped = line.strip()
            failed_match = FAILED_TEST_RE.match(stripped) or NEXTEST_FAILED_TEST_RE.match(stripped)
            if failed_match:
                name = failed_match.group("name")
                if name not in seen_failed:
                    seen_failed.add(name)
                    failed_tests.append(name)
            if watch_cargo_hung:
                done_match = CARGO_TEST_DONE_RE.match(stripped)
                if done_match:
                    with hung_lock:
                        hung_tests.pop(done_match.group("name"), None)
                hung_match = HUNG_TEST_RE.match(stripped)
                if hung_match:
                    assert hung_test_grace is not None
                    with hung_lock:
                        hung_tests.setdefault(
                            hung_match.group("name"),
                            time.monotonic() + hung_test_grace,
                        )
        done_event.set()

    reader_thread = threading.Thread(target=reader, daemon=True)
    reader_thread.start()

    start = time.monotonic()
    while proc.poll() is None:
        now = time.monotonic()
        if step_timeout is not None and now - start >= step_timeout:
            abort_reason.append(f"timed out after {step_timeout:g}s")
            _terminate_process(proc)
            break
        if watch_cargo_hung:
            expired_name: str | None = None
            with hung_lock:
                for name, deadline in hung_tests.items():
                    if now >= deadline:
                        expired_name = name
                        break
            if expired_name is not None:
                abort_reason.append(f"hung test `{expired_name}`")
                _terminate_process(proc)
                break
        time.sleep(0.05)

    reader_thread.join(timeout=2)
    if proc.stdout is not None:
        proc.stdout.close()
    returncode = proc.wait()
    if abort_reason:
        return (124, abort_reason[0], failed_tests)
    return (returncode, None, failed_tests)


def run_steps(
    steps: list[Step],
    root: Path,
    *,
    fail_fast: bool = True,
    step_timeout: float | None = None,
    hung_test_grace: float | None = DEFAULT_HUNG_TEST_GRACE_SECS,
) -> int:
    failures: list[str] = []
    failed_tests: list[str] = []
    for step in steps:
        print(f"── {step.name}: {' '.join(step.command)}", flush=True)
        monitor_step = step.name == "cargo test"
        monitor_hung = hung_test_grace if monitor_step else None
        if step_timeout is not None or monitor_step:
            returncode, reason, step_failed_tests = _run_step_monitored(
                step,
                root,
                step_timeout=step_timeout,
                hung_test_grace=monitor_hung,
            )
            failed_tests.extend(step_failed_tests)
        else:
            result = subprocess.run(step.command, cwd=root)
            returncode, reason = result.returncode, None
        if returncode != 0:
            detail = reason if reason else f"exit {returncode}"
            failures.append(f"{step.name} ({detail})")
            if fail_fast:
                break
    if failed_tests:
        print("failed tests:", file=sys.stderr)
        for test_name in failed_tests:
            print(f"  - {test_name}", file=sys.stderr)
    if failures:
        print("check failed: " + ", ".join(failures), file=sys.stderr)
        return 1
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--base",
        help="base ref to compare against (default: origin/main, main, then HEAD)",
    )
    parser.add_argument(
        "--all",
        action="store_true",
        help="run every CI gate across the whole workspace",
    )
    parser.add_argument(
        "--keep-going",
        action="store_true",
        help="continue running remaining steps after a step fails",
    )
    parser.add_argument(
        "--test-fail-fast",
        action="store_true",
        help="stop cargo test at the first failing test binary instead of --no-fail-fast",
    )
    parser.add_argument(
        "--step-timeout",
        type=float,
        default=None,
        help="abort any step that runs longer than SECONDS",
    )
    parser.add_argument(
        "--hung-test-grace",
        type=float,
        default=DEFAULT_HUNG_TEST_GRACE_SECS,
        help=(
            "abort cargo test SECONDS after a 'running for over 60 seconds' warning "
            "(set 0 to disable; default: 10)"
        ),
    )
    args = parser.parse_args(argv)
    hung_grace = None if args.hung_test_grace <= 0 else args.hung_test_grace

    if args.all:
        return run_steps(
            full_plan(test_fail_fast=args.test_fail_fast),
            DEFAULT_ROOT,
            fail_fast=not args.keep_going,
            step_timeout=args.step_timeout,
            hung_test_grace=hung_grace,
        )

    base = resolve_base(DEFAULT_ROOT, args.base)
    changed = changed_paths(DEFAULT_ROOT, base)
    steps = plan_steps(changed, test_fail_fast=args.test_fail_fast)
    print(f"checking {len(changed)} changed file(s) against {base}", flush=True)
    if not steps:
        print("no matching checks")
        return 0
    return run_steps(
        steps,
        DEFAULT_ROOT,
        fail_fast=not args.keep_going,
        step_timeout=args.step_timeout,
        hung_test_grace=hung_grace,
    )


if __name__ == "__main__":
    raise SystemExit(main())
