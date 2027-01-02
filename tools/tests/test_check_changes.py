"""Self-tests for tools/check_changes.py.

Run with:
    python -m unittest discover -s tools/tests -p 'test_*.py'
"""

from __future__ import annotations

import contextlib
import io
import sys
import unittest
from pathlib import Path
from unittest import mock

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
                "crates/loom-mcp/tests/integration/http_sse_streaming.rs",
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
        steps = checks.plan_steps(["Cargo.lock"], ROOT, use_nextest=False)
        self.assertEqual(names(steps), ["cargo clippy", "cargo test"])
        self.assertIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("--workspace", command_for(steps, "cargo test"))
        steps_nextest = checks.plan_steps(["Cargo.lock"], ROOT, use_nextest=True)
        self.assertEqual(
            names(steps_nextest), ["cargo clippy", "cargo test", "cargo doctest"]
        )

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

    def test_protocol_change_runs_schema_drift_gate(self):
        steps = checks.plan_steps(["docs/protocol/schema.json"], ROOT)
        self.assertEqual(names(steps), ["protocol schema"])
        self.assertEqual(
            command_for(steps, "protocol schema"),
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
        steps_crate = checks.plan_steps(["crates/loom-protocol/src/lib.rs"], ROOT)
        self.assertIn("protocol schema", names(steps_crate))

    def test_feature_matrix_runs_on_root_cargo_or_matrix_crates(self):
        steps_root = checks.plan_steps(["Cargo.toml"], ROOT)
        matrix_names = [n for n in names(steps_root) if n.startswith("feature matrix")]
        self.assertIn("feature matrix (loom-runtime: none)", matrix_names)
        self.assertIn("feature matrix (loom-runtime: extensions)", matrix_names)
        self.assertIn("feature matrix (loom-runtime: all)", matrix_names)
        self.assertIn("feature matrix (loom-embed: none)", matrix_names)
        self.assertIn("feature matrix (loom-embed: scripting)", matrix_names)
        self.assertIn("feature matrix (loom-embed: all)", matrix_names)

        steps_rt = checks.plan_steps(["crates/loom-runtime/Cargo.toml"], ROOT)
        rt_names = [n for n in names(steps_rt) if n.startswith("feature matrix")]
        self.assertTrue(all("loom-runtime" in n for n in rt_names), rt_names)
        self.assertEqual(len(rt_names), 7)

        steps_em = checks.plan_steps(["crates/loom-embed/src/lib.rs"], ROOT)
        em_names = [n for n in names(steps_em) if n.startswith("feature matrix")]
        self.assertTrue(all("loom-embed" in n for n in em_names), em_names)
        self.assertEqual(len(em_names), 9)

    def test_full_plan_matches_ci_gates(self):
        steps = checks.full_plan(use_nextest=False)
        expected = [
            "cargo fmt",
            "cargo clippy",
            "protocol schema",
            "cargo test",
            *[s.name for s in checks.feature_matrix_steps()],
            "agent notes",
            "file size",
            "boundaries",
            "tool tests",
        ]
        self.assertEqual(names(steps), expected)
        self.assertIn("--workspace", command_for(steps, "cargo clippy"))
        self.assertIn("--all-features", command_for(steps, "protocol schema"))
        self.assertIn("--all-features", command_for(steps, "cargo test"))
        self.assertIn("--no-fail-fast", command_for(steps, "cargo test"))
        self.assertEqual(command_for(steps, "cargo test")[:2], ["cargo", "test"])

    def test_full_plan_uses_nextest_when_enabled(self):
        steps = checks.full_plan(use_nextest=True)
        self.assertEqual(
            command_for(steps, "cargo test"),
            ["cargo", "nextest", "run", "--workspace", "--all-features", "--no-fail-fast"],
        )
        self.assertEqual(
            command_for(steps, "cargo doctest"),
            ["cargo", "test", "-p", "loom-embed", "--doc", "--all-features"],
        )
        self.assertIn("--all-features", command_for(steps, "protocol schema"))

    def test_nextest_emits_loom_embed_doctest_when_applicable(self):
        full_nx = names(checks.full_plan(use_nextest=True))
        self.assertEqual(full_nx.index("cargo doctest"), full_nx.index("cargo test") + 1)
        self.assertNotIn("cargo doctest", names(checks.full_plan(use_nextest=False)))

        embed_nx = checks.plan_steps(["crates/loom-embed/src/lib.rs"], ROOT, use_nextest=True)
        self.assertEqual(
            command_for(embed_nx, "cargo doctest"),
            ["cargo", "test", "-p", "loom-embed", "--doc", "--all-features"],
        )
        embed_cargo = checks.plan_steps(["crates/loom-embed/src/lib.rs"], ROOT, use_nextest=False)
        self.assertNotIn("cargo doctest", names(embed_cargo))

        root_nx = checks.plan_steps(["Cargo.toml"], ROOT, use_nextest=True)
        self.assertIn("cargo doctest", names(root_nx))
        root_cargo = checks.plan_steps(["Cargo.toml"], ROOT, use_nextest=False)
        self.assertNotIn("cargo doctest", names(root_cargo))

        core_nx = checks.plan_steps(["crates/loom-core/src/lib.rs"], ROOT, use_nextest=True)
        self.assertNotIn("cargo doctest", names(core_nx))

    def test_plan_steps_uses_nextest_and_fallback(self):
        nextest_steps = checks.plan_steps(
            ["crates/loom-core/src/lib.rs"], ROOT, use_nextest=True
        )
        self.assertEqual(
            command_for(nextest_steps, "cargo test"),
            ["cargo", "nextest", "run", "-p", "loom-core", "--all-features", "--no-fail-fast"],
        )
        nextest_ff = checks.plan_steps(
            ["crates/loom-core/src/lib.rs"], ROOT, test_fail_fast=True, use_nextest=True
        )
        self.assertEqual(
            command_for(nextest_ff, "cargo test"),
            ["cargo", "nextest", "run", "-p", "loom-core", "--all-features", "--fail-fast"],
        )
        cargo_steps = checks.plan_steps(
            ["crates/loom-core/src/lib.rs"], ROOT, use_nextest=False
        )
        self.assertEqual(
            command_for(cargo_steps, "cargo test"),
            ["cargo", "test", "-p", "loom-core", "--all-features", "--no-fail-fast"],
        )

    def test_nextest_auto_detection_uses_shutil_which(self):
        with mock.patch("check_changes.shutil.which", return_value="/usr/bin/cargo-nextest"):
            steps = checks.plan_steps(["Cargo.lock"], ROOT)
            self.assertEqual(command_for(steps, "cargo test")[:3], ["cargo", "nextest", "run"])
        with mock.patch("check_changes.shutil.which", return_value=None):
            steps = checks.plan_steps(["Cargo.lock"], ROOT)
            self.assertEqual(command_for(steps, "cargo test")[:2], ["cargo", "test"])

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

    def test_run_steps_reports_nextest_failed_and_timeout_test_names(self):
        script = (
            "import sys\n"
            "print('        FAIL [   0.142s] (50/51) loom-core::integration my_test', flush=True)\n"
            "print('        FAIL [   0.142s] (50/51) loom-core::integration my_test', flush=True)\n"
            "print('        FAIL [   0.250s] loom-core::integration other_test', flush=True)\n"
            "print('     TIMEOUT [  60.000s] (─────────) loom-core::integration hung_test', flush=True)\n"
            "sys.exit(100)\n"
        )
        steps = [checks.Step("cargo test", [sys.executable, "-c", script])]
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            rc = checks.run_steps(steps, ROOT, fail_fast=True, hung_test_grace=0.1)
        self.assertEqual(rc, 1)
        err = stderr.getvalue()
        self.assertEqual(err.count("  - loom-core::integration my_test"), 1)
        self.assertIn("  - loom-core::integration other_test", err)
        self.assertIn("  - loom-core::integration hung_test", err)

    def test_run_steps_does_not_abort_nextest_on_slow_warning(self):
        script = (
            "import time\n"
            "print('        SLOW [> 30.000s] (1/2) loom-core::integration slow_demo', flush=True)\n"
            "time.sleep(0.2)\n"
            "print('        PASS [  30.200s] (1/2) loom-core::integration slow_demo', flush=True)\n"
        )
        step = checks.Step("cargo test", [sys.executable, "-c", script])
        with mock.patch("check_changes._is_nextest_step", return_value=True):
            rc = checks.run_steps([step], ROOT, fail_fast=True, hung_test_grace=0.05)
        self.assertEqual(rc, 0)

    def test_run_steps_clears_cargo_hung_warning_when_test_finishes(self):
        script = (
            "import time\n"
            "print('test slow_ok has been running for over 60 seconds', flush=True)\n"
            "time.sleep(0.05)\n"
            "print('test slow_ok ... ok', flush=True)\n"
            "time.sleep(0.2)\n"
        )
        steps = [checks.Step("cargo test", [sys.executable, "-c", script])]
        rc = checks.run_steps(steps, ROOT, fail_fast=True, hung_test_grace=0.15)
        self.assertEqual(rc, 0)

    def test_run_steps_aborts_on_step_timeout(self):
        script = "import time; time.sleep(30)"
        steps = [checks.Step("slow", [sys.executable, "-c", script])]
        rc = checks.run_steps(steps, ROOT, fail_fast=True, step_timeout=0.15, hung_test_grace=None)
        self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main()
