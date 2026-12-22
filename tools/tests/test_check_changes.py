"""Self-tests for tools/check_changes.py.

Run with:
    python -m unittest discover -s tools/tests -p 'test_*.py'
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_changes as checks  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]


def names(steps: list[checks.Step]) -> list[str]:
    return [step.name for step in steps]


def command_for(steps: list[checks.Step], name: str) -> list[str]:
    return next(step.command for step in steps if step.name == name)


class PlanTests(unittest.TestCase):
    def test_rust_file_selects_its_crate(self):
        steps = checks.plan_steps(["crates/loom-core/src/lib.rs"], ROOT)
        self.assertEqual(
            names(steps),
            ["rustfmt", "cargo clippy", "cargo test", "file size", "boundaries"],
        )
        self.assertIn("-p", command_for(steps, "cargo clippy"))
        self.assertIn("loom-core", command_for(steps, "cargo clippy"))
        self.assertIn("loom-core", command_for(steps, "cargo test"))
        self.assertNotIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("crates/loom-core/src/lib.rs", command_for(steps, "rustfmt"))

    def test_multiple_crates_share_one_cargo_command(self):
        steps = checks.plan_steps(
            [
                "crates/loom-core/src/lib.rs",
                "crates/loom-mcp/tests/http_sse_streaming.rs",
            ],
            ROOT,
        )
        clippy = command_for(steps, "cargo clippy")
        self.assertEqual(clippy.count("-p"), 2)
        self.assertIn("loom-core", clippy)
        self.assertIn("loom-mcp", clippy)

    def test_crate_manifest_change_runs_that_crate_without_rustfmt(self):
        steps = checks.plan_steps(["crates/loom-mcp/Cargo.toml"], ROOT)
        self.assertEqual(names(steps), ["cargo clippy", "cargo test", "boundaries"])
        self.assertIn("loom-mcp", command_for(steps, "cargo clippy"))

    def test_workspace_manifest_change_runs_workspace_wide(self):
        steps = checks.plan_steps(["Cargo.lock"], ROOT)
        self.assertEqual(names(steps), ["cargo clippy", "cargo test"])
        self.assertIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("--workspace", command_for(steps, "cargo test"))

    def test_rust_file_outside_crates_runs_workspace_wide(self):
        steps = checks.plan_steps(["tools/example.rs"], ROOT)
        self.assertIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("tools/example.rs", command_for(steps, "rustfmt"))

    def test_docs_only_change_runs_nothing(self):
        self.assertEqual(checks.plan_steps(["docs/architecture.md"], ROOT), [])

    def test_agent_note_change_runs_notes_gate(self):
        steps = checks.plan_steps([".agents/notes/2026-01-01-x.md"], ROOT)
        self.assertEqual(names(steps), ["agent notes"])

    def test_tools_change_runs_tool_tests(self):
        steps = checks.plan_steps(["tools/verify_agent_notes.py"], ROOT)
        self.assertIn("tool tests", names(steps))
        self.assertIn("agent notes", names(steps))

    def test_boundary_tool_change_runs_boundaries_gate(self):
        steps = checks.plan_steps(["tools/check_boundaries.py"], ROOT)
        self.assertIn("boundaries", names(steps))
        self.assertIn("tool tests", names(steps))

    def test_extension_change_runs_boundaries_gate(self):
        steps = checks.plan_steps(["extensions/loom-goal-tests/Cargo.toml"], ROOT)
        self.assertIn("boundaries", names(steps))

    def test_full_plan_matches_ci_gates(self):
        steps = checks.full_plan()
        self.assertEqual(
            names(steps),
            [
                "cargo fmt",
                "cargo clippy",
                "cargo test",
                "agent notes",
                "file size",
                "boundaries",
                "tool tests",
            ],
        )
        self.assertIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("--all-features", command_for(steps, "cargo test"))
        self.assertIn("--no-fail-fast", command_for(steps, "cargo test"))

    def test_test_fail_fast_omits_no_fail_fast_flag(self):
        steps = checks.plan_steps(["crates/loom-core/src/lib.rs"], ROOT, test_fail_fast=True)
        self.assertNotIn("--no-fail-fast", command_for(steps, "cargo test"))


class RunnerTests(unittest.TestCase):
    def test_run_steps_fail_fast_stops_on_first_failure(self):
        steps = [
            checks.Step("first", [sys.executable, "-c", "import sys; sys.exit(2)"]),
            checks.Step("second", [sys.executable, "-c", "import sys; sys.exit(0)"]),
        ]
        rc = checks.run_steps(steps, ROOT, fail_fast=True, hung_test_grace=None)
        self.assertEqual(rc, 1)

    def test_run_steps_aborts_on_hung_test_warning(self):
        script = (
            "import sys, time\n"
            "print('test demo_hung has been running for over 60 seconds', flush=True)\n"
            "time.sleep(30)\n"
        )
        steps = [checks.Step("cargo test", [sys.executable, "-c", script])]
        rc = checks.run_steps(steps, ROOT, fail_fast=True, hung_test_grace=0.1)
        self.assertEqual(rc, 1)

    def test_run_steps_aborts_on_step_timeout(self):
        script = "import time; time.sleep(30)"
        steps = [checks.Step("slow", [sys.executable, "-c", script])]
        rc = checks.run_steps(steps, ROOT, fail_fast=True, step_timeout=0.15, hung_test_grace=None)
        self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main()
