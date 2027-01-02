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
        self.assertEqual(boundaries.SOURCE_ALLOWLIST, ())

    def test_allowlist_entries_have_reasons_and_are_live(self):
        for entry in boundaries.SOURCE_ALLOWLIST:
            with self.subTest(entry=entry):
                self.assertTrue(entry.reason.strip(), f"missing reason for {entry}")
                without = tuple(
                    item for item in boundaries.SOURCE_ALLOWLIST if item != entry
                )
                with mock.patch.object(boundaries, "SOURCE_ALLOWLIST", without):
                    errors = boundaries.check(ROOT)
                self.assertTrue(
                    any(
                        entry.path in e and entry.substring in e
                        for e in errors
                    ),
                    f"stale allowlist entry: {entry}",
                )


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

    def test_loom_subagent_rejects_loom_resources_dependency(self):
        for kind, kwarg in (
            ("normal", "normal"),
            ("dev", "dev"),
            ("build", "build"),
        ):
            with self.subTest(kind=kind):
                tmp = tempfile.TemporaryDirectory()
                try:
                    fx = Fixture(Path(tmp.name))
                    fx.write_crate(
                        "loom-subagent",
                        **{kwarg: 'loom-resources = { path = "../loom-resources" }'},
                    )
                    errors = fx.errors()
                    self.assertTrue(
                        any(
                            "'loom-subagent' must not depend on 'loom-resources'" in e
                            and f"({kind} dependency)" in e
                            for e in errors
                        ),
                        errors,
                    )
                finally:
                    tmp.cleanup()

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
                'loom-workspace-hack = { path = "../loom-workspace-hack" }\n'
                'ratatui = "0.30"\n'
                'serde_json = "1"\n'
                'tokio = { version = "1", features = ["rt"] }'
            ),
            dev='insta = "1"\nvt100 = "0.15"',
            target='libc = "0.2"',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_pure_leaf_crates_reject_workspace_hack(self):
        for crate in ("loom-core", "loom-ext", "loom-ui-contract", "loom-protocol"):
            with self.subTest(crate=crate):
                tmp = tempfile.TemporaryDirectory()
                try:
                    fx = Fixture(Path(tmp.name))
                    fx.write_crate(
                        crate,
                        normal='loom-workspace-hack = { path = "../loom-workspace-hack" }',
                    )
                    errors = fx.errors()
                    self.assertTrue(
                        any("loom-workspace-hack" in e for e in errors),
                        errors,
                    )
                finally:
                    tmp.cleanup()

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

    def test_subtable_dependency_detected(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections='[dependencies.loom-script]\npath = "../loom-script"',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("'loom-script'", errors[0])
        self.assertIn("(normal dependency)", errors[0])

    def test_quoted_subtable_dependency_detected(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections=(
                '[dependencies."loom-script"]\npath = "../loom-script"\n\n'
                "[dev-dependencies.'loom-app-server']\n"
                'path = "../loom-app-server"\n\n'
                '[build-dependencies."loom-packages"]\n'
                'path = "../loom-packages"'
            ),
        )
        errors = self.fx.errors()
        self.assertTrue(any("'loom-script'" in e and "normal" in e for e in errors), errors)
        self.assertTrue(any("'loom-app-server'" in e and "dev" in e for e in errors), errors)
        self.assertTrue(any("'loom-packages'" in e and "build" in e for e in errors), errors)

    def test_target_subtable_dependency_detected(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections=(
                "[target.'cfg(unix)'.dependencies.loom-coding-agent]\n"
                'path = "../loom-coding-agent"\n\n'
                "[target.'cfg(windows)'.dev-dependencies.\"loom-script\"]\n"
                'path = "../loom-script"\n\n'
                "[target.x86_64-unknown-linux-gnu.build-dependencies.loom-packages]\n"
                'path = "../loom-packages"'
            ),
        )
        errors = self.fx.errors()
        self.assertTrue(any("loom-coding-agent" in e and "normal" in e for e in errors), errors)
        self.assertTrue(any("'loom-script'" in e and "dev" in e for e in errors), errors)
        self.assertTrue(any("'loom-packages'" in e and "build" in e for e in errors), errors)

    def test_renamed_subtable_dependency_uses_package_name(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections=(
                "[dependencies.alias]\n"
                'package = "loom-coding-agent"\n'
                'path = "../loom-coding-agent"\n\n'
                "[dev-dependencies.other]\n"
                "package = 'loom-app-server'\n"
                'version = "0.1.0"'
            ),
        )
        manifest = boundaries.parse_manifest(self.root / "crates/loom-ext/Cargo.toml")
        self.assertEqual(
            [(d.name, d.kind) for d in manifest.dependencies],
            [("loom-coding-agent", "normal"), ("loom-app-server", "dev")],
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(any("loom-coding-agent" in e for e in errors), errors)
        self.assertTrue(any("'loom-app-server'" in e for e in errors), errors)

    def test_nested_subtable_and_non_dependency_sections_ignored(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections=(
                "[dependencies.serde]\n"
                'version = "1"\n\n'
                "[dependencies.serde.features]\n"
                'loom-script = "ignored"\n\n'
                "[target.'cfg(unix)'.dependencies.serde.meta]\n"
                'loom-coding-agent = "ignored"\n\n'
                "[workspace.dependencies.loom-script]\n"
                'path = "../loom-script"\n\n'
                "[package.metadata.dependencies.loom-coding-agent]\n"
                'path = "../loom-coding-agent"'
            ),
        )
        manifest = boundaries.parse_manifest(self.root / "crates/loom-ext/Cargo.toml")
        self.assertEqual([(d.name, d.kind) for d in manifest.dependencies], [("serde", "normal")])
        self.assertEqual(self.fx.errors(), [])

    def test_subtable_header_with_trailing_comment(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections='[dependencies.loom-script] # forbidden\npath = "../loom-script"',
        )
        errors = self.fx.errors()
        self.assertTrue(any("'loom-script'" in e for e in errors), errors)

    def test_loom_ui_contract_allowlist(self):
        self.fx.write_crate(
            "loom-ui-contract",
            normal='serde = "1"\nserde_json = "1"\nthiserror = "2"',
            dev='serde_json = "1"',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_ui_contract_rejects_loom_core_and_tokio(self):
        self.fx.write_crate(
            "loom-ui-contract",
            normal='loom-core = { path = "../loom-core" }\ntokio = "1"',
            dev='tokio = "1"',
            build='serde = "1"',
        )
        errors = self.fx.errors()
        self.assertTrue(any("'loom-core'" in e and "UI contract allowlist" in e for e in errors), errors)
        self.assertTrue(any("'tokio'" in e and "(normal)" in e for e in errors), errors)
        self.assertTrue(any("'tokio'" in e and "(dev)" in e for e in errors), errors)
        self.assertTrue(any("'serde'" in e and "(build)" in e for e in errors), errors)

    def test_loom_protocol_allows_loom_ui_contract(self):
        self.fx.write_crate(
            "loom-protocol",
            normal='loom-ui-contract = { path = "../loom-ui-contract" }\nserde = "1"',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_ext_allowlist_and_pure_abi_edges(self):
        self.fx.write_crate(
            "loom-ext",
            normal=(
                'loom-core = { path = "../loom-core" }\n'
                'loom-ui-contract = { path = "../loom-ui-contract" }\n'
                'async-trait = "0.1"\n'
                'jsonschema = { version = "0.66", default-features = false }\n'
                'serde = { version = "1", features = ["derive"] }\n'
                'serde_json = "1"\n'
                'toml = "0.8"\n'
                'tracing = "0.1"'
            ),
            dev='tokio = { version = "1", features = ["macros", "rt"] }',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_ext_rejects_tokio_and_io_crates_in_normal_deps(self):
        self.fx.write_crate("loom-ext", normal='tokio = "1"')
        errors = self.fx.errors()
        self.assertTrue(
            any("loom-ext dependency 'tokio' (normal)" in e for e in errors),
            errors,
        )
        for dep in ("futures", "loom-session", "loom-layout", "loom-resources"):
            with self.subTest(dep=dep):
                tmp = tempfile.TemporaryDirectory()
                try:
                    fx = Fixture(Path(tmp.name))
                    fx.write_crate("loom-ext", normal=f'{dep} = "1"')
                    errors = fx.errors()
                    self.assertTrue(
                        any(f"'{dep}'" in e and "normal" in e for e in errors),
                        errors,
                    )
                finally:
                    tmp.cleanup()

    def test_loom_ext_rejects_build_dependency(self):
        self.fx.write_crate("loom-ext", build='serde = "1"')
        errors = self.fx.errors()
        self.assertTrue(
            any("loom-ext dependency 'serde' (build)" in e for e in errors),
            errors,
        )

    def test_loom_ext_rejects_non_tokio_dev_dependency(self):
        self.fx.write_crate("loom-ext", dev='tempfile = "3"')
        errors = self.fx.errors()
        self.assertTrue(
            any("loom-ext dependency 'tempfile' (dev)" in e for e in errors),
            errors,
        )

    def test_expanded_forbidden_edges(self):
        cases = [
            ("loom-ext", "loom-packages"),
            ("loom-ext", "loom-mcp"),
            ("loom-ext", "loom-providers"),
            ("loom-ext", "loom-subagent"),
            ("loom-ext", "loom-layout"),
            ("loom-ext", "loom-resources"),
            ("loom-ext", "loom-session"),
            ("loom-ext", "futures"),
            ("loom-ext-host", "loom-script"),
            ("loom-ext-host", "loom-app-server"),
            ("loom-ext-host", "loom-packages"),
            ("loom-ext-host", "loom-coding-agent"),
            ("loom-packages", "loom-script"),
            ("loom-packages", "loom-runtime"),
            ("loom-packages", "loom-app-server"),
            ("loom-app-server", "loom-ext"),
            ("loom-app-server", "loom-ext-host"),
            ("loom-app-server", "loom-script"),
            ("loom-app-server", "loom-packages"),
            ("loom-app-server", "loom-runtime"),
            ("loom-ext-rpc", "loom-script"),
            ("loom-ext-rpc", "loom-runtime"),
            ("loom-ext-rpc", "loom-app-server"),
            ("loom-subagent", "loom-resources"),
        ]
        for crate, dep in cases:
            with self.subTest(crate=crate, dep=dep):
                tmp = tempfile.TemporaryDirectory()
                try:
                    fx = Fixture(Path(tmp.name))
                    fx.write_crate(crate, normal=f'{dep} = {{ path = "../{dep}" }}')
                    errors = fx.errors()
                    self.assertTrue(
                        any(dep in e for e in errors),
                        f"expected {crate} -> {dep} to fail, got {errors}",
                    )
                finally:
                    tmp.cleanup()

    def test_allowed_edges_for_new_boundary_crates_pass(self):
        self.fx.write_crate("loom-packages", normal='loom-ext = { path = "../loom-ext" }')
        self.fx.write_crate(
            "loom-app-server",
            normal='loom-protocol = { path = "../loom-protocol" }',
        )
        self.fx.write_crate("loom-ext-rpc", normal='loom-ext = { path = "../loom-ext" }')
        self.fx.write_crate("loom-ext-host", normal='loom-ext = { path = "../loom-ext" }')
        self.assertEqual(self.fx.errors(), [])

    def test_sandbox_dependencies_rejected_across_all_crates_and_kinds(self):
        for dep in (
            "landlock",
            "seccompiler",
            "libseccomp",
            "libseccomp-sys",
            "sandbox",
            "seatbelt",
            "bubblewrap",
        ):
            for kind, kwarg in (
                ("normal", "normal"),
                ("dev", "dev"),
                ("build", "build"),
            ):
                with self.subTest(dep=dep, kind=kind):
                    tmp = tempfile.TemporaryDirectory()
                    try:
                        fx = Fixture(Path(tmp.name))
                        fx.write_crate("loom-runtime", **{kwarg: f'{dep} = "1"'})
                        errors = fx.errors()
                        self.assertTrue(
                            any(
                                f"platform sandbox dependency '{dep}'" in e
                                and f"({kind} dependency)" in e
                                for e in errors
                            ),
                            errors,
                        )
                    finally:
                        tmp.cleanup()

    def test_sandbox_dependency_rejected_even_in_coding_agent(self):
        self.fx.write_crate("loom-coding-agent", normal='landlock = "0.4"')
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("platform sandbox dependency 'landlock'", errors[0])

    def test_sandbox_dependency_positive_unrelated_dep_passes(self):
        self.fx.write_crate("loom-runtime", normal='serde = "1"')
        self.assertEqual(self.fx.errors(), [])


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
            "crates/loom-ext/tests/integration/fixture.rs",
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

    def test_job_log_namespace_fails_in_harness_crate(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const NS: &str = "loom:jobs";\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("job log namespace", errors[0])

    def test_plan_mode_fails_only_in_restricted_crates(self):
        for crate in ("loom-ext", "loom-runtime", "loom-ext-host"):
            with self.subTest(crate=crate):
                self.fx.write_crate(crate)
                self.fx.write_source(
                    f"crates/{crate}/src/lib.rs",
                    'pub const A: &str = "plan_mode";\npub const B: &str = "mode:plan";\n',
                )
        self.fx.write_crate("loom-subagent")
        self.fx.write_source(
            "crates/loom-subagent/src/lib.rs",
            'pub const A: &str = "plan_mode";\npub const B: &str = "mode:plan";\n',
        )
        errors = self.fx.errors()
        for crate in ("loom-ext", "loom-runtime", "loom-ext-host"):
            self.assertTrue(
                any(f"crates/{crate}/src/lib.rs:1:" in e and "plan-mode" in e for e in errors),
                errors,
            )
            self.assertTrue(
                any(f"crates/{crate}/src/lib.rs:2:" in e and "plan-mode" in e for e in errors),
                errors,
            )
        self.assertFalse(any("loom-subagent" in e for e in errors), errors)

    def test_main_lua_fails_outside_loom_script_and_coding_agent(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const ENTRY: &str = "main.lua";\n',
        )
        self.fx.write_crate("loom-packages")
        self.fx.write_source(
            "crates/loom-packages/src/lib.rs",
            'pub const ENTRY: &str = "main.lua";\n',
        )
        self.fx.write_crate("loom-script")
        self.fx.write_source(
            "crates/loom-script/src/lib.rs",
            'pub const ENTRY: &str = "main.lua";\n',
        )
        self.fx.write_crate("loom-coding-agent")
        self.fx.write_source(
            "crates/loom-coding-agent/src/lib.rs",
            'pub const ENTRY: &str = "main.lua";\n',
        )
        errors = self.fx.errors()
        self.assertTrue(any("crates/loom-ext/src/lib.rs:1:" in e and "Lua default entry" in e for e in errors), errors)
        self.assertTrue(any("crates/loom-packages/src/lib.rs:1:" in e and "Lua default entry" in e for e in errors), errors)
        self.assertFalse(any("loom-script" in e for e in errors), errors)
        self.assertFalse(any("loom-coding-agent" in e for e in errors), errors)

    def test_builtin_prefix_fails_in_ext_and_ext_host(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const PREFIX: &str = "builtin:";\n',
        )
        self.fx.write_crate("loom-ext-host")
        self.fx.write_source(
            "crates/loom-ext-host/src/lib.rs",
            'pub const PREFIX: &str = "builtin:";\n',
        )
        self.fx.write_crate("loom-script")
        self.fx.write_source(
            "crates/loom-script/src/lib.rs",
            'pub const PREFIX: &str = "builtin:";\n',
        )
        errors = self.fx.errors()
        self.assertTrue(any("crates/loom-ext/src/lib.rs:1:" in e and "builtin:" in e for e in errors), errors)
        self.assertTrue(any("crates/loom-ext-host/src/lib.rs:1:" in e and "builtin:" in e for e in errors), errors)
        self.assertFalse(any("loom-script" in e for e in errors), errors)

    def test_src_tests_subdir_is_ignored(self):
        self.fx.write_source(
            "crates/loom-ext/src/feature/tests/helper.rs",
            'pub const NS: &str = "loom:jobs";\npub const M: &str = "plan_mode";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_allowlisted_new_rule_passes(self):
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const NS: &str = "loom:jobs";\n',
        )
        entry = boundaries.AllowlistEntry(
            path="crates/loom-ext/src/lib.rs",
            rule="job-log-namespace",
            substring="loom:jobs",
            reason="legacy code slated for removal",
        )
        with mock.patch.object(boundaries, "SOURCE_ALLOWLIST", (entry,)):
            self.assertEqual(self.fx.errors(), [])

    def test_coding_tool_names_fail_in_harness_crates(self):
        self.fx.write_crate("loom-subagent")
        self.fx.write_source(
            "crates/loom-subagent/src/lib.rs",
            'pub const A: &str = "ask_user";\n'
            'pub const B: &str = "enter_plan_mode";\n'
            'pub const C: &str = "exit_plan_mode";\n'
            'pub const D: &str = "call ask_user here";\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 4, errors)
        for line in (1, 2, 3, 4):
            self.assertTrue(
                any(
                    f"crates/loom-subagent/src/lib.rs:{line}:" in e
                    and "coding tool name" in e
                    for e in errors
                ),
                errors,
            )

    def test_coding_tool_names_allowed_in_coding_agent_and_unrelated_names(self):
        self.fx.write_source(
            "crates/loom-coding-agent/src/lib.rs",
            'pub const A: &str = "ask_user";\n',
        )
        self.fx.write_source(
            "crates/loom-ext/src/lib.rs",
            'pub const OK: &str = "ask_user_timeout";\n'
            'pub const OK2: &str = "custom_tool";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_tasks_forbids_shell_and_coding_strings(self):
        self.fx.write_crate("loom-tasks")
        self.fx.write_source(
            "crates/loom-tasks/src/lib.rs",
            'pub const A: &str = "bash";\n'
            'pub const B: &str = "sh -c";\n'
            'pub const C: &str = "cmd.exe";\n'
            'pub const D: &str = "powershell";\n'
            'pub const E: &str = "git";\n'
            'pub const F: &str = "plan_mode";\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 6, errors)
        for line in (1, 2, 3, 4, 5, 6):
            self.assertTrue(
                any(
                    f"crates/loom-tasks/src/lib.rs:{line}:" in e
                    and "loom-tasks" in e
                    for e in errors
                ),
                errors,
            )

    def test_loom_tasks_allows_unrelated_strings_and_other_crates_unaffected(self):
        self.fx.write_crate("loom-tasks")
        self.fx.write_source(
            "crates/loom-tasks/src/lib.rs",
            'pub const A: &str = "digital";\n'
            'pub const B: &str = "task_runner";\n',
        )
        self.fx.write_crate("loom-tools")
        self.fx.write_source(
            "crates/loom-tools/src/lib.rs",
            'pub const SHELL: &str = "bash";\n'
            'pub const VCS: &str = "git";\n',
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_providers_forbids_duplicate_token_constants(self):
        self.fx.write_crate("loom-providers")
        self.fx.write_source(
            "crates/loom-providers/src/other.rs",
            "pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;\n"
            "pub const IMAGE_TOKEN_ESTIMATE: usize = 1200;\n"
            "pub const AUDIO_TOKEN_ESTIMATE: usize = 2000;\n"
            "pub const FILE_TOKEN_ESTIMATE: usize = 1000;\n"
            "pub const PDF_PAGE_TOKEN_ESTIMATE: usize = 500;\n",
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 5, errors)
        for line, name in (
            (1, "CHARS_PER_TOKEN_ESTIMATE"),
            (2, "IMAGE_TOKEN_ESTIMATE"),
            (3, "AUDIO_TOKEN_ESTIMATE"),
            (4, "FILE_TOKEN_ESTIMATE"),
            (5, "PDF_PAGE_TOKEN_ESTIMATE"),
        ):
            self.assertTrue(
                any(
                    f"crates/loom-providers/src/other.rs:{line}:" in e
                    and name in e
                    for e in errors
                ),
                errors,
            )

    def test_loom_providers_ignores_comments_tests_and_other_constants(self):
        self.fx.write_crate("loom-providers")
        self.fx.write_source(
            "crates/loom-providers/src/other.rs",
            "// pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;\n"
            "pub const VIDEO_TOKEN_ESTIMATE: usize = 4000;\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    const IMAGE_TOKEN_ESTIMATE: usize = 1;\n"
            "}\n",
        )
        self.assertEqual(self.fx.errors(), [])

    def test_loom_providers_reexported_tokens_rs_passes_and_duplicates_fail(self):
        self.fx.write_crate("loom-providers")
        self.fx.write_source(
            "crates/loom-providers/src/tokens.rs",
            "pub use loom_compaction::{\n"
            "    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE,\n"
            "    IMAGE_TOKEN_ESTIMATE, VIDEO_TOKEN_ESTIMATE, media_token_estimate,\n"
            "};\n",
        )
        self.assertEqual(self.fx.errors(), [])
        self.fx.write_source(
            "crates/loom-providers/src/tokens.rs",
            "pub const IMAGE_TOKEN_ESTIMATE: usize = 1200;\n",
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("IMAGE_TOKEN_ESTIMATE", errors[0])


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


class TestLayoutTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.fx = Fixture(self.root)

    def tearDown(self):
        self._tmp.cleanup()

    def test_allows_integration_and_process_env_and_support_dirs(self):
        self.fx.write_crate("loom-ext")
        self.fx.write_source("crates/loom-ext/tests/integration/main.rs", "mod a;\n")
        self.fx.write_source("crates/loom-ext/tests/integration/a.rs", "#[test] fn ok() {}\n")
        self.fx.write_source("crates/loom-ext/tests/process_env/main.rs", "mod b;\n")
        self.fx.write_source("crates/loom-ext/tests/process_env/b.rs", "#[test] fn ok() {}\n")
        self.fx.write_source("crates/loom-ext/tests/support/mod.rs", "pub fn h() {}\n")
        self.fx.write_source("crates/loom-ext/tests/fixtures/sample.txt", "hi\n")
        self.assertEqual(self.fx.errors(), [])

    def test_rejects_standalone_top_level_integration_test_file(self):
        self.fx.write_crate("loom-ext")
        self.fx.write_source("crates/loom-ext/tests/standalone.rs", "#[test] fn ok() {}\n")
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-ext/tests/standalone.rs:", errors[0])
        self.assertIn("standalone top-level integration test binary", errors[0])

    def test_rejects_non_allowed_subdir_test_main(self):
        self.fx.write_crate("loom-ext")
        self.fx.write_source("crates/loom-ext/tests/extra_bin/main.rs", "#[test] fn ok() {}\n")
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-ext/tests/extra_bin/main.rs:", errors[0])
        self.assertIn("extra_bin", errors[0])

    def test_rejects_explicit_cargo_test_target_outside_allowlist(self):
        self.fx.write_crate(
            "loom-ext",
            extra_sections='[[test]]\nname = "custom"\npath = "tests/custom/entry.rs"\n',
        )
        errors = self.fx.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("crates/loom-ext/Cargo.toml:", errors[0])
        self.assertIn("custom", errors[0])


if __name__ == "__main__":
    unittest.main()
