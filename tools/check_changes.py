#!/usr/bin/env python3
"""Run the checks that match local changes, or every CI gate with --all.

Compares the working tree (committed, staged, unstaged, and untracked files)
against a base ref, defaulting to ``origin/main`` and falling back to ``main``
and then ``HEAD``. Only the checks whose inputs changed are run:

- changed crate files: ``rustfmt --check`` on changed ``.rs`` files, clippy and
  tests for the affected crates, and the file-size ratchet
- workspace manifests (``Cargo.toml``, ``Cargo.lock``, ``rustfmt.toml``): the
  workspace-wide clippy and test commands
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
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

DEFAULT_ROOT = Path(__file__).resolve().parents[1]
PYTHON = sys.executable or "python"

WORKSPACE_MANIFESTS = {"Cargo.toml", "Cargo.lock", "rustfmt.toml", ".rustfmt.toml"}
PACKAGE_NAME_RE = re.compile(r'^\s*name\s*=\s*"(?P<name>[^"]+)"')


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


def plan_steps(changed: list[str], root: Path = DEFAULT_ROOT) -> list[Step]:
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
            Step("cargo test", ["cargo", "test", "--workspace", "--all-features"])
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
        steps.append(Step("cargo test", ["cargo", "test", *packages, "--all-features"]))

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


def full_plan() -> list[Step]:
    """The exact commands run by .github/workflows/checks.yml."""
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
        Step("cargo test", ["cargo", "test", "--workspace", "--all-features"]),
        Step("agent notes", [PYTHON, "tools/verify_agent_notes.py"]),
        Step("file size", [PYTHON, "tools/check_file_size.py"]),
        Step("boundaries", [PYTHON, "tools/check_boundaries.py"]),
        Step(
            "tool tests",
            [PYTHON, "-m", "unittest", "discover", "-s", "tools/tests", "-p", "test_*.py"],
        ),
    ]


def run_steps(steps: list[Step], root: Path) -> int:
    failures: list[str] = []
    for step in steps:
        print(f"── {step.name}: {' '.join(step.command)}", flush=True)
        result = subprocess.run(step.command, cwd=root)
        if result.returncode != 0:
            failures.append(f"{step.name} (exit {result.returncode})")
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
    args = parser.parse_args(argv)

    if args.all:
        return run_steps(full_plan(), DEFAULT_ROOT)

    base = resolve_base(DEFAULT_ROOT, args.base)
    changed = changed_paths(DEFAULT_ROOT, base)
    steps = plan_steps(changed)
    print(f"checking {len(changed)} changed file(s) against {base}", flush=True)
    if not steps:
        print("no matching checks")
        return 0
    return run_steps(steps, DEFAULT_ROOT)


if __name__ == "__main__":
    raise SystemExit(main())
