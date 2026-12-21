"""Self-tests for tools/check_boundaries.py.

Run with:
    python -m unittest discover -s tools/tests -p 'test_*.py'
"""

from __future__ import annotations

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_boundaries as boundaries  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]


class Fixture:
    def __init__(self, root: Path):
        self.root = root

    def write_crate(
        self,
        name: str,
        *,
        container: str = "crates",
        normal: str = "",
        dev: str = "",
        build: str = "",
        target: str = "",
        extra_sections: str = "",
    ) -> Path:
        crate_dir = self.root / container / name
        crate_dir.mkdir(parents=True, exist_ok=True)
        lines = [
            "[package]",
            f'name = "{name}"',
            'version = "0.1.0"',
            "",
            "[dependencies]",
        ]
        if normal:
            lines.extend(normal.strip().splitlines())
        if dev:
            lines.extend(["", "[dev-dependencies]"])
            lines.extend(dev.strip().splitlines())
        if build:
            lines.extend(["", "[build-dependencies]"])
            lines.extend(build.strip().splitlines())
        if target:
            lines.extend(["", "[target.'cfg(unix)'.dependencies]"])
            lines.extend(target.strip().splitlines())
        if extra_sections:
            lines.extend(["", extra_sections.strip()])
        lines.append("")
        manifest = crate_dir / "Cargo.toml"
        manifest.write_text("\n".join(lines), encoding="utf-8")
        src = crate_dir / "src"
        src.mkdir(exist_ok=True)
        (src / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        return crate_dir

    def write_source(self, relative: str, source: str) -> None:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="utf-8")

    def errors(self) -> list[str]:
        return boundaries.check(self.root)


class RepoTests(unittest.TestCase):
    def test_repository_passes_boundaries(self):
        self.assertEqual(boundaries.check(ROOT), [])


class DependencyEdgeTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.fx = Fixture(self.root)

    def tearDown(self):
        self._tmp.cleanup()

    def test_harness_crate_depending_on_coding_agent_fails(self):
        self.fx.write_crate(
            "loom-embed",
            normal='loom-coding-agent = { path = "../loom-coding-agent" }',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-embed/Cargo.toml:6:", errors[0])
        self.assertIn("loom-coding-agent", errors[0])

    def test_harness_crate_dev_depending_on_coding_agent_fails(self):
        self.fx.write_crate(
            "loom-runtime",
            dev='loom-coding-agent = { path = "../loom-coding-agent" }',
        )
        errors = self.fx.errors()
        self.assertTrue(any("loom-coding-agent" in e for e in errors), errors)

    def test_build_dependency_edges_are_checked(self):
        self.fx.write_crate(
            "loom-ext",
            build='loom-script = { path = "../loom-script" }',
        )
        errors = self.fx.errors()
        self.assertTrue(any("'loom-script'" in e for e in errors), errors)

    def test_coding_agent_crate_is_excluded(self):
        self.fx.write_crate(
            "loom-coding-agent",
            normal='loom-core = { path = "../loom-core" }',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_extension_test_crate_may_dev_depend_on_coding_agent(self):
        self.fx.write_crate(
            "loom-goal-tests",
            container="extensions",
            dev='loom-coding-agent = { path = "../../crates/loom-coding-agent" }',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_extension_test_crate_normal_dependency_fails(self):
        self.fx.write_crate(
            "loom-goal-tests",
            container="extensions",
            normal='loom-coding-agent = { path = "../../crates/loom-coding-agent" }',
        )
        self.assertTrue(
            any("loom-coding-agent" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_non_test_extension_dev_dependency_fails(self):
        self.fx.write_crate(
            "loom-example-ext",
            container="extensions",
            dev='loom-coding-agent = { path = "../../crates/loom-coding-agent" }',
        )
        self.assertTrue(
            any("loom-coding-agent" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_ext_forbidden_edges_include_target_tables(self):
        self.fx.write_crate(
            "loom-ext",
            normal='loom-app-server = { path = "../loom-app-server" }',
            target='loom-script = { path = "../loom-script" }',
        )
        errors = self.fx.errors()
        self.assertTrue(any("'loom-app-server'" in e for e in errors), errors)
        self.assertTrue(any("'loom-script'" in e for e in errors), errors)

    def test_loom_runtime_forbidden_edge(self):
        self.fx.write_crate(
            "loom-runtime",
            dev='loom-script = { path = "../loom-script" }',
        )
        self.assertTrue(
            any("'loom-script'" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_renamed_dependency_uses_package_name(self):
        self.fx.write_crate(
            "loom-ext",
            normal=(
                'embedded = { package = "loom-app-server", '
                'path = "../loom-app-server" }'
            ),
        )
        self.assertTrue(
            any("'loom-app-server'" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_core_allows_core_safe_dependencies(self):
        self.fx.write_crate(
            "loom-core",
            normal='serde = "1"\ntracing = "0.1"',
            dev='loom-testing = { path = "../loom-testing" }',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_core_rejects_io_dependencies(self):
        self.fx.write_crate("loom-core", normal='tokio = "1"')
        errors = self.fx.errors()
        self.assertTrue(any("free of I/O" in e for e in errors), errors)

    def test_loom_core_rejects_io_dev_dependency(self):
        self.fx.write_crate("loom-core", dev='tokio = "1"')
        self.assertTrue(
            any("free of I/O" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_core_rejects_non_allowlisted_dependency(self):
        self.fx.write_crate("loom-core", normal='rand = "0.8"')
        self.assertTrue(
            any("allowlist" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_protocol_allowlist(self):
        self.fx.write_crate(
            "loom-protocol",
            normal='loom-core = { path = "../loom-core" }\nserde = "1"\ntokio = { version = "1", optional = true }',
            dev='tokio = "1"',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_protocol_rejects_other_dependencies(self):
        self.fx.write_crate("loom-protocol", normal='reqwest = "0.12"')
        self.assertTrue(
            any("protocol allowlist" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_tui_allows_protocol_client_and_ui_support_dependencies(self):
        self.fx.write_crate(
            "loom-tui",
            normal=(
                'loom-app-client = { path = "../loom-app-client" }\n'
                'loom-protocol = { path = "../loom-protocol" }\n'
                'ratatui = "0.30"\n'
                'serde_json = "1"\n'
                'tokio = { version = "1", features = ["rt"] }'
            ),
            dev='insta = "1"\nvt100 = "0.15"',
            target='libc = "0.2"',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_tui_rejects_loom_core_dependency(self):
        self.fx.write_crate(
            "loom-tui",
            normal='loom-core = { path = "../loom-core" }',
        )
        errors = self.fx.errors()
        self.assertTrue(
            any("loom-tui dependency 'loom-core'" in e for e in errors),
            errors,
        )

    def test_loom_tui_rejects_unlisted_harness_dependency(self):
        self.fx.write_crate(
            "loom-tui",
            normal='loom-script = { path = "../loom-script" }',
        )
        self.assertTrue(
            any("TUI allowlist" in e for e in self.fx.errors()),
            self.fx.errors(),
        )

    def test_loom_tui_build_dependency_rejected(self):
        self.fx.write_crate(
            "loom-tui",
            build='serde = "1"',
        )
        self.assertTrue(
            any("TUI allowlist" in e for e in self.fx.errors()),
            self.fx.errors(),
        )


class SourceScanTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.fx = Fixture(self.root)
        self.fx.write_crate("loom-ext")

    def tearDown(self):
        self._tmp.cleanup()

    def test_state_dir_literal_in_source_fails_with_line(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub fn default_dir() -> &\'static str {\n    ".loom"\n}\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-ext/src/lib.rs:2:", errors[0])
        self.assertIn("state-dir", errors[0])

    def test_state_dir_subpath_literal_fails(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const DIR: &str = ".loom/sessions";\n',
        )
        self.assertTrue(
            any("state-dir" in e for e in self.fx.errors()), self.fx.errors()
        )

    def test_state_dir_raw_string_literal_fails(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const DIR: &str = r#".loom"#;\n',
        )
        self.assertTrue(
            any("state-dir" in e for e in self.fx.errors()), self.fx.errors()
        )

    def test_state_dir_in_comments_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            '// Applications choose ".loom" in the coding agent.\n'
            '/// Example: "/tmp/ws/.loom/sessions"\n'
            "pub fn ok() {}\n",
        )
        self.assertEqual(self.fx.errors(), [])

    def test_state_dir_in_inline_test_module_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            "pub fn ok() {}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            '    #[test]\n'
            '    fn uses_fixture() { assert_eq!(".loom", ".loom"); }\n'
            "}\n",
        )
        self.assertEqual(self.fx.errors(), [])

    def test_state_dir_in_test_only_src_file_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/src/tests.rs",
            'const DIR: &str = ".loom";\n',
        )
        self.fx.write_source(
            "crates/loom-ext/src/feature_tests.rs",
            'const DIR: &str = ".loom";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_state_dir_in_crate_tests_dir_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/tests/fixture.rs",
            'const DIR: &str = ".loom";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_coding_agent_crate_is_excluded(self):
        self.fx.write_source(
            "crates/loom-coding-agent/src/lib.rs",
            'pub const DEFAULT_STATE_DIR_NAME: &str = ".loom";\n'
            'pub const HELP: &str = "loom ext list";\n'
            'pub const TITLE: &str = "loom: demo";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_coding_agent_command_string_fails(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const HELP: &str = "Use `loom ext` to manage packages.";\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-ext/src/lib.rs:1:", errors[0])
        self.assertIn("coding-agent CLI", errors[0])

    def test_coding_agent_notification_title_fails(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub fn title() -> String { format!("loom: {}", 1) }\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("notification title", errors[0])

    def test_non_string_identifier_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            "pub struct Table;\n"
            "pub fn install(loom: &Table) -> &Table { loom }\n",
        )
        self.assertEqual(self.fx.errors(), [])

    def test_allowlisted_violation_with_reason_passes(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const DIR: &str = ".loom";\n',
        )
        entry = boundaries.AllowlistEntry(
            path="crates/loom-ext/src/lib.rs",
            rule="state-dir-default",
            substring=".loom",
            reason="temporary removal tracked",
        )
        with mock.patch.object(boundaries, "SOURCE_ALLOWLIST", (entry,)):
            self.assertEqual(self.fx.errors(), [])

    def test_allowlist_entry_requires_reason(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const DIR: &str = ".loom";\n',
        )
        entry = boundaries.AllowlistEntry(
            path="crates/loom-ext/src/lib.rs",
            rule="state-dir-default",
            substring=".loom",
            reason=" ",
        )
        with mock.patch.object(boundaries, "SOURCE_ALLOWLIST", (entry,)):
            self.assertTrue(self.fx.errors())


class CliTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.fx = Fixture(self.root)

    def tearDown(self):
        self._tmp.cleanup()

    def test_cli_reports_file_line_and_exits_nonzero(self):
        self.fx.write_crate("loom-ext", normal='loom-script = { path = "../loom-script" }')
        stderr = io.StringIO()
        stdout = io.StringIO()
        with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(stdout):
            code = boundaries.main(["--root", str(self.root)])
        self.assertEqual(code, 1)
        self.assertIn("crates/loom-ext/Cargo.toml:6:", stderr.getvalue())

    def test_cli_exits_zero_when_clean(self):
        self.fx.write_crate("loom-ext")
        stderr = io.StringIO()
        stdout = io.StringIO()
        with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(stdout):
            code = boundaries.main(["--root", str(self.root)])
        self.assertEqual(code, 0)
        self.assertIn("intact", stdout.getvalue())


class StringLiteralTests(unittest.TestCase):
    def test_extracts_normal_and_raw_literals_with_lines(self):
        source = '\nlet a = "one"; let b = r#"two"#;\nlet c = b"three";\n'
        literals = boundaries.string_literals(source)
        self.assertEqual(
            literals,
            [(2, "one"), (2, "two"), (3, "three")],
        )


if __name__ == "__main__":
    unittest.main()
