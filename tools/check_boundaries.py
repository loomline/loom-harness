#!/usr/bin/env python3
"""Enforce harness boundary red lines against the workspace.

Two kinds of checks run:

Dependency edges: every ``crates/*/Cargo.toml`` and ``extensions/*/Cargo.toml``
is parsed across normal, dev, and build dependencies (including target-specific
tables). Harness crates may not depend on ``loom-coding-agent`` (extension test
crates may dev-depend); crates with declared forbidden edges (``loom-ext``,
``loom-runtime``, ``loom-embed``) may not take them; ``loom-core`` keeps a
core-safe dependency allowlist with no I/O crates; ``loom-protocol`` stays
limited to ``loom-core`` plus a small wire-support allowlist.

Source scan: non-test production source (``src/``) of crates other than
``loom-coding-agent`` may not contain coding-agent state-dir default literals
(``.loom`` path segments) or coding-agent-specific user-facing strings
(``loom ext`` command text, ``loom: `` notification titles). Comments and
inline ``#[cfg(test)]`` modules are ignored; test-only files are skipped.
Known in-progress violations are recorded in ``SOURCE_ALLOWLIST`` with a
reason; the list is expected to shrink as remediation lands.

Usage:
    python tools/check_boundaries.py [--root DIR]
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_file_size  # noqa: E402

DEFAULT_ROOT = Path(__file__).resolve().parents[1]
CODING_AGENT = "loom-coding-agent"

# Dependency kinds keyed by Cargo table name.
DEPENDENCY_KINDS = {
    "dependencies": "normal",
    "dev-dependencies": "dev",
    "build-dependencies": "build",
}

# Harness crates that must never take the listed dependency edges regardless of
# dependency kind. Coding-agent edges are handled globally for every non-host
# crate; the entries here keep the concrete red lines readable.
FORBIDDEN_EDGES = {
    "loom-ext": {"loom-script", "loom-app-server", CODING_AGENT},
    "loom-runtime": {"loom-script", CODING_AGENT},
    "loom-embed": {CODING_AGENT},
}

# loom-core owns the loop and contracts and must stay free of I/O crates.
CORE_ALLOWED_DEPS = frozenset(
    {
        "async-stream",
        "async-trait",
        "futures",
        "futures-timer",
        "jsonschema",
        "schemars",
        "serde",
        "serde_json",
        "thiserror",
        "tracing",
    }
)
CORE_ALLOWED_DEV_DEPS = frozenset({"futures", "loom-testing", "serde_json"})
CORE_FORBIDDEN_DEPS = frozenset(
    {
        "axum",
        "hyper",
        "libc",
        "mio",
        "reqwest",
        "ring",
        "socket2",
        "tempfile",
        "tokio",
        "wiremock",
    }
)

# loom-protocol is wire-only: loom-core plus serialization/error support, with
# optional tokio only for the feature-gated LF codec.
PROTOCOL_ALLOWED_DEPS = frozenset(
    {"loom-core", "serde", "serde_json", "thiserror", "tokio"}
)
PROTOCOL_ALLOWED_DEV_DEPS = frozenset({"tokio"})

# loom-tui is a generic terminal frontend over the app-server protocol: it may
# depend only on loom-protocol, loom-app-client, and generic terminal/UI support
# crates. loom-core is intentionally not in the allowlist (protocol re-exports
# the contract types it needs).
TUI_ALLOWED_DEPS = frozenset(
    {
        "loom-app-client",
        "loom-protocol",
        "crossterm",
        "diffy",
        "futures",
        "libc",
        "pulldown-cmark",
        "ratatui",
        "serde",
        "serde_json",
        "syntect",
        "thiserror",
        "tokio",
        "tracing",
        "unicode-segmentation",
        "unicode-width",
    }
)
TUI_ALLOWED_DEV_DEPS = frozenset(
    {"insta", "portable-pty", "tempfile", "tokio", "vt100"}
)

SECTION_RE = re.compile(r"^\[\[?(?P<inner>[^\]]+)\]\]?$")
DEP_LINE_RE = re.compile(
    r'^\s*(?:"(?P<quoted>[^"]+)"|(?P<key>[A-Za-z0-9_-]+))'
    r"(?:\.[A-Za-z0-9_-]+)?\s*="
)
PACKAGE_FIELD_RE = re.compile(r'\bpackage\s*=\s*"(?P<package>[^"]+)"')
PACKAGE_NAME_RE = re.compile(r'^\s*name\s*=\s*"(?P<name>[^"]+)"')

# String literal pattern for the source scan.
STATE_DIR_RE = re.compile(r"(?:^|[/\\])\.loom(?:$|[/\\])")
LOOM_EXT_RE = re.compile(r"\bloom ext\b")
NOTIFICATION_TITLE_RE = re.compile(r"(?:^|[\s;])loom: ")


@dataclass(frozen=True)
class Dependency:
    name: str
    kind: str
    line: int


@dataclass(frozen=True)
class Manifest:
    name: str
    path: str
    dependencies: tuple[Dependency, ...]


@dataclass(frozen=True)
class AllowlistEntry:
    path: str
    rule: str
    substring: str
    reason: str


# Intentionally empty: no harness crate has a known source-scan exception.
SOURCE_ALLOWLIST: tuple[AllowlistEntry, ...] = ()


def _dependency_kind(table: str) -> str | None:
    if table in DEPENDENCY_KINDS:
        return DEPENDENCY_KINDS[table]
    if table.startswith("target."):
        tail = table.rsplit(".", 1)[-1]
        return DEPENDENCY_KINDS.get(tail)
    return None


def parse_manifest(path: Path) -> Manifest:
    """Parse package name and dependency edges from a crate manifest."""
    name = path.parent.name
    dependencies: list[Dependency] = []
    section: str | None = None
    kind: str | None = None
    in_package = False
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        stripped = raw.strip()
        if stripped.startswith("#"):
            continue
        if stripped.startswith("["):
            match = SECTION_RE.match(stripped)
            if match is None:
                section = None
                kind = None
                in_package = False
                continue
            inner = match.group("inner").strip()
            section = inner
            in_package = inner == "package"
            kind = None if stripped.startswith("[[") else _dependency_kind(inner)
            continue
        if in_package:
            match = PACKAGE_NAME_RE.match(raw)
            if match is not None:
                name = match.group("name")
            continue
        if kind is None:
            continue
        if stripped.startswith("#") or not stripped:
            continue
        match = DEP_LINE_RE.match(raw)
        if match is None:
            continue
        key = match.group("quoted") or match.group("key")
        renamed = PACKAGE_FIELD_RE.search(raw)
        dependency_name = renamed.group("package") if renamed else key
        dependencies.append(Dependency(dependency_name, kind, lineno))
    return Manifest(name, path.as_posix(), tuple(dependencies))


def iter_manifests(root: Path) -> list[Path]:
    paths: list[Path] = []
    for container in ("crates", "extensions"):
        base = root / container
        if not base.is_dir():
            continue
        for crate_dir in sorted(path for path in base.iterdir() if path.is_dir()):
            manifest = crate_dir / "Cargo.toml"
            if manifest.is_file():
                paths.append(manifest)
    return paths


def _is_extension_test_crate(manifest: Path, relative: str) -> bool:
    return relative.startswith("extensions/") and manifest.parent.name.endswith("-tests")


def _dependency_errors(root: Path, manifest_path: Path) -> list[str]:
    manifest = parse_manifest(manifest_path)
    rel = manifest_path.relative_to(root).as_posix()
    name = manifest.name
    errors: list[str] = []

    if name == CODING_AGENT:
        return errors

    forbidden = FORBIDDEN_EDGES.get(name, frozenset())
    for dep in manifest.dependencies:
        location = f"{rel}:{dep.line}"
        if dep.name == CODING_AGENT:
            if _is_extension_test_crate(manifest_path, rel) and dep.kind == "dev":
                continue
            errors.append(
                f"{location}: harness crate '{name}' must not depend on "
                f"{CODING_AGENT} ({dep.kind} dependency)"
            )
            continue
        if dep.name in forbidden:
            errors.append(
                f"{location}: '{name}' must not depend on '{dep.name}' "
                f"({dep.kind} dependency)"
            )
        if name == "loom-core":
            if dep.name in CORE_FORBIDDEN_DEPS:
                errors.append(
                    f"{location}: loom-core must stay free of I/O "
                    f"dependencies (found '{dep.name}')"
                )
                continue
            allowed = (
                CORE_ALLOWED_DEPS
                if dep.kind == "normal"
                else CORE_ALLOWED_DEV_DEPS
                if dep.kind == "dev"
                else frozenset()
            )
            if dep.name not in allowed:
                errors.append(
                    f"{location}: loom-core dependency '{dep.name}' "
                    f"({dep.kind}) is not in the core-safe allowlist"
                )
        if name == "loom-protocol":
            allowed = (
                PROTOCOL_ALLOWED_DEPS
                if dep.kind == "normal"
                else PROTOCOL_ALLOWED_DEV_DEPS
                if dep.kind == "dev"
                else frozenset()
            )
            if dep.name not in allowed:
                errors.append(
                    f"{location}: loom-protocol dependency '{dep.name}' "
                    f"({dep.kind}) is not in the protocol allowlist"
                )
        if name == "loom-tui":
            allowed = (
                TUI_ALLOWED_DEPS
                if dep.kind == "normal"
                else TUI_ALLOWED_DEV_DEPS
                if dep.kind == "dev"
                else frozenset()
            )
            if dep.name not in allowed:
                errors.append(
                    f"{location}: loom-tui dependency '{dep.name}' "
                    f"({dep.kind}) is not in the TUI allowlist"
                )
    return errors


def string_literals(source: str) -> list[tuple[int, str]]:
    """Extract string literal contents with their starting line number.

    The caller must strip comments first so comment text is not scanned. Raw
    strings with any number of ``#`` delimiters are supported.
    """
    literals: list[tuple[int, str]] = []
    length = len(source)
    index = 0
    line = 1
    while index < length:
        char = source[index]
        if char == "\n":
            line += 1
            index += 1
            continue
        preceding = source[index - 1] if index > 0 else ""
        if char == "r" and not (preceding.isalnum() or preceding == "_"):
            position = index + 1
            hashes = 0
            while position < length and source[position] == "#":
                hashes += 1
                position += 1
            if position < length and source[position] == '"':
                terminator = '"' + "#" * hashes
                end = source.find(terminator, position + 1)
                if end == -1:
                    end = length
                content = source[position + 1 : end]
                literals.append((line, content))
                line += content.count("\n")
                index = min(end + len(terminator), length)
                continue
        if (
            char == "b"
            and index + 1 < length
            and source[index + 1] == "r"
            and not (preceding.isalnum() or preceding == "_")
        ):
            position = index + 2
            hashes = 0
            while position < length and source[position] == "#":
                hashes += 1
                position += 1
            if position < length and source[position] == '"':
                terminator = '"' + "#" * hashes
                end = source.find(terminator, position + 1)
                if end == -1:
                    end = length
                content = source[position + 1 : end]
                literals.append((line, content))
                line += content.count("\n")
                index = min(end + len(terminator), length)
                continue
        if char == '"':
            position = index + 1
            content: list[str] = []
            while position < length:
                current = source[position]
                if current == "\\" and position + 1 < length:
                    content.append(source[position : position + 2])
                    position += 2
                    continue
                if current == '"':
                    position += 1
                    break
                content.append(current)
                position += 1
            text = "".join(content)
            literals.append((line, text))
            line += text.count("\n")
            index = position
            continue
        if char == "'":
            char_match = re.match(r"'(?:\\.|[^\\'\n])'", source[index:])
            if char_match is not None:
                index += char_match.end()
                continue
        index += 1
    return literals


def _is_test_only_source(path: Path) -> bool:
    return path.name == "tests.rs" or path.name.endswith("_tests.rs")


def _allowlisted(entry: AllowlistEntry, rel: str, rule: str, content: str) -> bool:
    return (
        entry.path == rel
        and entry.rule == rule
        and entry.substring in content
        and bool(entry.reason.strip())
    )


def _source_errors(root: Path, manifests: list[Manifest]) -> list[str]:
    crate_names = {
        Path(manifest.path).parent: manifest.name for manifest in manifests
    }
    errors: list[str] = []
    for container in ("crates", "extensions"):
        base = root / container
        if not base.is_dir():
            continue
        for crate_dir in sorted(path for path in base.iterdir() if path.is_dir()):
            crate_name = crate_names.get(crate_dir, crate_dir.name)
            if crate_name == CODING_AGENT:
                continue
            src = crate_dir / "src"
            if not src.is_dir():
                continue
            for path in sorted(src.rglob("*.rs")):
                if _is_test_only_source(path):
                    continue
                source = path.read_text(encoding="utf-8")
                stripped = check_file_size.blank_test_modules(
                    check_file_size.strip_comments(source)
                )
                rel = path.relative_to(root).as_posix()
                for line, content in string_literals(stripped):
                    checks = (
                        ("state-dir-default", STATE_DIR_RE, content),
                        ("coding-agent-command", LOOM_EXT_RE, content),
                        (
                            "coding-agent-notification",
                            NOTIFICATION_TITLE_RE,
                            content,
                        ),
                    )
                    for rule, pattern, literal in checks:
                        if pattern.search(literal) is None:
                            continue
                        if any(
                            _allowlisted(entry, rel, rule, literal)
                            for entry in SOURCE_ALLOWLIST
                        ):
                            continue
                        if rule == "state-dir-default":
                            detail = (
                                f"harness crate '{crate_name}' contains a "
                                f"coding-agent state-dir literal in {literal!r}"
                            )
                        elif rule == "coding-agent-command":
                            detail = (
                                f"harness crate '{crate_name}' contains "
                                f"coding-agent CLI text in {literal!r}"
                            )
                        else:
                            detail = (
                                f"harness crate '{crate_name}' contains a "
                                f"coding-agent notification title in {literal!r}"
                            )
                        errors.append(f"{rel}:{line}: {detail}")
    return errors


def check(root: Path) -> list[str]:
    manifests = [parse_manifest(path) for path in iter_manifests(root)]
    errors: list[str] = []
    for manifest_path in iter_manifests(root):
        errors.extend(_dependency_errors(root, manifest_path))
    errors.extend(_source_errors(root, manifests))
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--root",
        type=Path,
        default=DEFAULT_ROOT,
        help="repository root (default: repository root)",
    )
    args = parser.parse_args(argv)
    root = args.root.resolve()
    errors = check(root)
    if errors:
        print("check-boundaries: violations found:", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print("check-boundaries: harness crate boundaries are intact.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
