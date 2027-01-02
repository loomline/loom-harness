#!/usr/bin/env python3
"""Enforce harness boundary red lines against the workspace.

Two kinds of checks run:

Dependency edges: every ``crates/*/Cargo.toml`` and ``extensions/*/Cargo.toml``
is parsed across normal, dev, and build dependencies (including target-specific
tables and ``[dependencies.<crate>]`` sub-tables, with ``package =`` renames).
Harness crates may not depend on ``loom-coding-agent`` (extension test crates
may dev-depend); crates with declared forbidden edges (``loom-ext``,
``loom-ext-host``, ``loom-packages``, ``loom-app-server``, ``loom-ext-rpc``,
``loom-runtime``, ``loom-embed``, ``loom-subagent``) may not take them; ``loom-core`` keeps a
core-safe dependency allowlist with no I/O crates; ``loom-ui-contract`` stays
pure serde/error types with zero ``loom-core`` or I/O crates; ``loom-protocol``
stays limited to ``loom-core``, ``loom-ui-contract``, and a small wire-support
allowlist.

Source scan: non-test production source (``src/``) of crates other than
``loom-coding-agent`` may not contain coding-agent state-dir default literals
(``.loom`` path segments), coding-agent-specific user-facing strings
(``loom ext`` command text, ``loom: `` notification titles), hardcoded job log
namespaces (``loom:jobs``), hardcoded coding tool names (``ask_user``,
``enter_plan_mode``, ``exit_plan_mode``), ``plan_mode``/``mode:plan`` leaks in
``loom-ext``/``loom-runtime``/``loom-ext-host``, shell/coding strings in
``loom-tasks``, ``main.lua`` outside ``loom-script``, ``builtin:`` origin
prefixes in ``loom-ext``/``loom-ext-host``, or duplicate token/media constant
definitions in ``loom-providers`` outside the tracked allowlist. No crate may
declare platform sandbox dependencies. Comments, inline ``#[cfg(test)]``
modules, and test-only files/``tests/`` subdirectories are skipped. Known
in-progress violations are recorded in ``SOURCE_ALLOWLIST`` with a reason; the
list is expected to shrink as remediation lands.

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
ALLOWED_INTEGRATION_TEST_TARGETS = frozenset({"integration", "process_env"})
TEST_TARGET_NAME_RE = re.compile(r'^\s*name\s*=\s*"([^"]+)"')

# Dependency kinds keyed by Cargo table name.
DEPENDENCY_KINDS = {
    "dependencies": "normal",
    "dev-dependencies": "dev",
    "build-dependencies": "build",
}

# Platform sandbox dependencies are forbidden across all workspace crates.
FORBIDDEN_SANDBOX_DEPS = frozenset(
    {
        "landlock",
        "seccompiler",
        "libseccomp",
        "libseccomp-sys",
        "sandbox",
        "seatbelt",
        "bubblewrap",
    }
)

# Harness crates that must never take the listed dependency edges regardless of
# dependency kind. Coding-agent edges are handled globally for every non-host
# crate; the entries here keep the concrete red lines readable.
FORBIDDEN_EDGES = {
    "loom-ext": {
        "loom-script",
        "loom-app-server",
        "loom-packages",
        "loom-mcp",
        "loom-providers",
        "loom-subagent",
        "loom-layout",
        "loom-resources",
        "loom-session",
        "futures",
        CODING_AGENT,
    },
    "loom-ext-host": {
        "loom-script",
        "loom-app-server",
        "loom-packages",
        CODING_AGENT,
    },
    "loom-packages": {
        "loom-script",
        "loom-runtime",
        "loom-app-server",
        CODING_AGENT,
    },
    "loom-app-server": {
        "loom-ext",
        "loom-ext-host",
        "loom-script",
        "loom-packages",
        "loom-runtime",
        CODING_AGENT,
    },
    "loom-ext-rpc": {
        "loom-script",
        "loom-runtime",
        "loom-app-server",
        CODING_AGENT,
    },
    "loom-runtime": {"loom-script", CODING_AGENT},
    "loom-embed": {CODING_AGENT},
    "loom-subagent": {"loom-resources", CODING_AGENT},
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

# loom-ext is pure zero-I/O extension ABI: no Tokio, layout, session, or
# resource-loading dependencies in normal deps.
EXT_ALLOWED_DEPS = frozenset(
    {
        "async-trait",
        "jsonschema",
        "loom-core",
        "loom-ui-contract",
        "serde",
        "serde_json",
        "toml",
        "tracing",
    }
)
EXT_ALLOWED_DEV_DEPS = frozenset({"tokio"})

# loom-ui-contract owns pure UI document/descriptor contracts: no loom-core, no I/O.
UI_CONTRACT_ALLOWED_DEPS = frozenset({"serde", "serde_json", "thiserror"})
UI_CONTRACT_ALLOWED_DEV_DEPS = frozenset({"serde_json"})

# loom-protocol is wire-only: loom-core, loom-ui-contract, plus
# serialization/error support, with optional tokio only for the feature-gated LF
# codec.
PROTOCOL_ALLOWED_DEPS = frozenset(
    {"loom-core", "loom-ui-contract", "serde", "serde_json", "thiserror", "tokio"}
)
PROTOCOL_ALLOWED_DEV_DEPS = frozenset({"tokio"})

# loom-tui is a generic terminal frontend over the app-server protocol: it may
# depend only on loom-protocol, loom-app-client, and generic terminal/UI support
# crates. loom-core is intentionally not in the allowlist (protocol re-exports
# the contract types it needs). loom-workspace-hack is the workspace-internal
# third-party feature-unification crate (it contains no workspace crates).
TUI_ALLOWED_DEPS = frozenset(
    {
        "loom-app-client",
        "loom-protocol",
        "loom-workspace-hack",
        "base64",
        "crossterm",
        "diffy",
        "futures",
        "image",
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

DEP_LINE_RE = re.compile(
    r"""^\s*(?:"(?P<dquoted>[^"]+)"|'(?P<squoted>[^']+)'|(?P<key>[A-Za-z0-9_-]+))"""
    r"(?:\.[A-Za-z0-9_-]+)?\s*="
)
PACKAGE_FIELD_RE = re.compile(
    r"""\bpackage\s*=\s*(?:"(?P<dq>[^"]+)"|'(?P<sq>[^']+)')"""
)
PACKAGE_LINE_RE = re.compile(
    r"""^\s*package\s*=\s*(?:"(?P<dq>[^"]+)"|'(?P<sq>[^']+)')\s*(?:#.*)?$"""
)
PACKAGE_NAME_RE = re.compile(r'^\s*name\s*=\s*"(?P<name>[^"]+)"')

# String literal patterns for the source scan.
STATE_DIR_RE = re.compile(r"(?:^|[/\\])\.loom(?:$|[/\\])")
LOOM_EXT_RE = re.compile(r"\bloom ext\b")
NOTIFICATION_TITLE_RE = re.compile(r"(?:^|[\s;])loom: ")
JOB_LOG_NAMESPACE_RE = re.compile(r"loom:jobs")
CODING_TOOL_NAME_RE = re.compile(r"\b(?:ask_user|enter_plan_mode|exit_plan_mode)\b")
PLAN_MODE_RE = re.compile(r"plan_mode|mode:plan")
TASKS_SHELL_CODING_RE = re.compile(
    r"\b(?:bash|sh -c|cmd\.exe|powershell|git|plan_mode)\b"
)
LUA_ENTRY_RE = re.compile(r"main\.lua")
BUILTIN_PREFIX_RE = re.compile(r"builtin:")
DUPLICATE_TOKEN_CONST_RE = re.compile(
    r"\bconst\s+(?P<name>CHARS_PER_TOKEN_ESTIMATE|IMAGE_TOKEN_ESTIMATE|"
    r"AUDIO_TOKEN_ESTIMATE|FILE_TOKEN_ESTIMATE|PDF_PAGE_TOKEN_ESTIMATE)\b"
)

PLAN_MODE_FORBIDDEN_CRATES = frozenset(
    {
        "loom-ext",
        "loom-runtime",
        "loom-ext-host",
        "loom-protocol",
        "loom-app-server",
        "loom-app-client",
        "loom-tui",
        "loom-embed",
        "loom-acp",
    }
)
BUILTIN_PREFIX_FORBIDDEN_CRATES = frozenset({"loom-ext", "loom-ext-host"})

RULE_DETAILS = {
    "state-dir-default": "coding-agent state-dir literal",
    "coding-agent-command": "coding-agent CLI text",
    "coding-agent-notification": "coding-agent notification title",
    "job-log-namespace": "hardcoded job log namespace",
    "coding-tool-name": "hardcoded coding tool name",
    "plan-mode": "coding-agent plan-mode leak",
    "tasks-shell-coding": "shell or coding-agent string in loom-tasks",
    "lua-entry-default": "Lua default entry filename",
    "builtin-prefix": "hardcoded builtin: origin prefix",
    "duplicate-token-constant": "duplicate token/media constant definition",
}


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


# Known in-progress violations tracked for future remediation phases.
SOURCE_ALLOWLIST: tuple[AllowlistEntry, ...] = ()


def _extract_section_header(stripped: str) -> str | None:
    """Return the inner table path of a single-bracket TOML header, or None."""
    if not stripped.startswith("[") or stripped.startswith("[["):
        return None
    quote: str | None = None
    index = 1
    length = len(stripped)
    while index < length:
        char = stripped[index]
        if quote is not None:
            if quote == '"' and char == "\\" and index + 1 < length:
                index += 2
                continue
            if char == quote:
                quote = None
            index += 1
            continue
        if char in ('"', "'"):
            quote = char
            index += 1
            continue
        if char == "]":
            rest = stripped[index + 1 :].lstrip()
            if rest and not rest.startswith("#"):
                return None
            return stripped[1:index].strip()
        index += 1
    return None


def _split_toml_path(table: str) -> list[str] | None:
    """Split a dotted TOML table path into unquoted segments."""
    segments: list[str] = []
    length = len(table)
    index = 0
    while index < length:
        while index < length and table[index].isspace():
            index += 1
        if index >= length:
            return None
        char = table[index]
        if char in ('"', "'"):
            quote = char
            index += 1
            chars: list[str] = []
            closed = False
            while index < length:
                current = table[index]
                if quote == '"' and current == "\\" and index + 1 < length:
                    chars.append(table[index + 1])
                    index += 2
                    continue
                if current == quote:
                    closed = True
                    index += 1
                    break
                chars.append(current)
                index += 1
            if not closed or not chars:
                return None
            segments.append("".join(chars))
            while index < length and table[index].isspace():
                index += 1
        else:
            start = index
            while index < length and table[index] not in (".", " ", "\t"):
                if table[index] in ('"', "'"):
                    return None
                index += 1
            seg = table[start:index]
            if not seg:
                return None
            segments.append(seg)
            while index < length and table[index].isspace():
                index += 1
        if index == length:
            return segments
        if table[index] != ".":
            return None
        index += 1
        if index == length:
            return None
    return segments or None


def _parse_dependency_section(table: str) -> tuple[str, str | None] | None:
    """Return ``(kind, subtable_key)`` for Cargo dependency tables/sub-tables."""
    parts = _split_toml_path(table)
    if not parts:
        return None
    if parts[0] in DEPENDENCY_KINDS:
        if len(parts) == 1:
            return (DEPENDENCY_KINDS[parts[0]], None)
        if len(parts) == 2:
            return (DEPENDENCY_KINDS[parts[0]], parts[1])
        return None
    if parts[0] == "target" and len(parts) >= 3 and parts[2] in DEPENDENCY_KINDS:
        if len(parts) == 3:
            return (DEPENDENCY_KINDS[parts[2]], None)
        if len(parts) == 4:
            return (DEPENDENCY_KINDS[parts[2]], parts[3])
        return None
    return None


def _package_value(match: re.Match[str]) -> str:
    return match.group("dq") or match.group("sq")


def parse_manifest(path: Path) -> Manifest:
    """Parse package name and dependency edges from a crate manifest."""
    name = path.parent.name
    dependencies: list[Dependency] = []
    kind: str | None = None
    in_package = False
    subtable: tuple[str, str, int] | None = None
    subtable_package: str | None = None

    def flush_subtable() -> None:
        nonlocal subtable, subtable_package
        if subtable is not None:
            key, dep_kind, dep_line = subtable
            dependencies.append(
                Dependency(subtable_package or key, dep_kind, dep_line)
            )
            subtable = None
            subtable_package = None

    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("["):
            flush_subtable()
            inner = _extract_section_header(stripped)
            if inner is None:
                kind = None
                in_package = False
                continue
            in_package = inner == "package"
            parsed = _parse_dependency_section(inner)
            if parsed is None:
                kind = None
                continue
            dep_kind, subtable_key = parsed
            if subtable_key is not None:
                kind = None
                subtable = (subtable_key, dep_kind, lineno)
            else:
                kind = dep_kind
            continue
        if in_package:
            match = PACKAGE_NAME_RE.match(raw)
            if match is not None:
                name = match.group("name")
            continue
        if subtable is not None:
            match = PACKAGE_LINE_RE.match(raw)
            if match is not None:
                subtable_package = _package_value(match)
            continue
        if kind is None:
            continue
        match = DEP_LINE_RE.match(raw)
        if match is None:
            continue
        key = match.group("dquoted") or match.group("squoted") or match.group("key")
        renamed = PACKAGE_FIELD_RE.search(raw)
        dependency_name = _package_value(renamed) if renamed else key
        dependencies.append(Dependency(dependency_name, kind, lineno))
    flush_subtable()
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

    for dep in manifest.dependencies:
        if dep.name in FORBIDDEN_SANDBOX_DEPS:
            location = f"{rel}:{dep.line}"
            errors.append(
                f"{location}: crate '{name}' must not depend on platform "
                f"sandbox dependency '{dep.name}' ({dep.kind} dependency)"
            )

    if name == CODING_AGENT:
        return errors

    forbidden = FORBIDDEN_EDGES.get(name, frozenset())
    for dep in manifest.dependencies:
        if dep.name in FORBIDDEN_SANDBOX_DEPS:
            continue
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
            continue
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
        if name == "loom-ext":
            allowed = (
                EXT_ALLOWED_DEPS
                if dep.kind == "normal"
                else EXT_ALLOWED_DEV_DEPS
                if dep.kind == "dev"
                else frozenset()
            )
            if dep.name not in allowed:
                errors.append(
                    f"{location}: loom-ext dependency '{dep.name}' "
                    f"({dep.kind}) is not in the extension ABI allowlist"
                )
        if name == "loom-ui-contract":
            allowed = (
                UI_CONTRACT_ALLOWED_DEPS
                if dep.kind == "normal"
                else UI_CONTRACT_ALLOWED_DEV_DEPS
                if dep.kind == "dev"
                else frozenset()
            )
            if dep.name not in allowed:
                errors.append(
                    f"{location}: loom-ui-contract dependency '{dep.name}' "
                    f"({dep.kind}) is not in the UI contract allowlist"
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


def _is_test_only_source(path: Path, src: Path | None = None) -> bool:
    if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
        return True
    if src is not None:
        return "tests" in path.relative_to(src).parts[:-1]
    return False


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
                if _is_test_only_source(path, src):
                    continue
                source = path.read_text(encoding="utf-8")
                stripped = check_file_size.blank_test_modules(
                    check_file_size.strip_comments(source)
                )
                rel = path.relative_to(root).as_posix()
                if crate_name == "loom-providers":
                    for lineno, raw in enumerate(stripped.splitlines(), 1):
                        for match in DUPLICATE_TOKEN_CONST_RE.finditer(raw):
                            const_name = match.group("name")
                            if any(
                                _allowlisted(
                                    entry, rel, "duplicate-token-constant", const_name
                                )
                                for entry in SOURCE_ALLOWLIST
                            ):
                                continue
                            detail = (
                                f"harness crate '{crate_name}' contains "
                                f"{RULE_DETAILS['duplicate-token-constant']} "
                                f"'{const_name}'"
                            )
                            errors.append(f"{rel}:{lineno}: {detail}")
                for line, content in string_literals(stripped):
                    checks: list[tuple[str, re.Pattern[str], str]] = [
                        ("state-dir-default", STATE_DIR_RE, content),
                        ("coding-agent-command", LOOM_EXT_RE, content),
                        ("coding-agent-notification", NOTIFICATION_TITLE_RE, content),
                        ("job-log-namespace", JOB_LOG_NAMESPACE_RE, content),
                        ("coding-tool-name", CODING_TOOL_NAME_RE, content),
                    ]
                    if crate_name in PLAN_MODE_FORBIDDEN_CRATES:
                        checks.append(("plan-mode", PLAN_MODE_RE, content))
                    if crate_name == "loom-tasks":
                        checks.append(
                            ("tasks-shell-coding", TASKS_SHELL_CODING_RE, content)
                        )
                    if crate_name != "loom-script":
                        checks.append(("lua-entry-default", LUA_ENTRY_RE, content))
                    if crate_name in BUILTIN_PREFIX_FORBIDDEN_CRATES:
                        checks.append(("builtin-prefix", BUILTIN_PREFIX_RE, content))
                    for rule, pattern, literal in checks:
                        if pattern.search(literal) is None:
                            continue
                        if any(
                            _allowlisted(entry, rel, rule, literal)
                            for entry in SOURCE_ALLOWLIST
                        ):
                            continue
                        detail = (
                            f"harness crate '{crate_name}' contains "
                            f"{RULE_DETAILS[rule]} in {literal!r}"
                        )
                        errors.append(f"{rel}:{line}: {detail}")
    return errors


def _test_layout_errors(root: Path) -> list[str]:
    """Enforce consolidated integration test layout across all workspace crates.

    Every crate keeps at most two integration test binaries:
    - ``tests/integration/main.rs`` for normal concurrent integration tests
    - ``tests/process_env/main.rs`` (optional) for tests mutating process-global
      env vars or working directory

    Standalone top-level ``tests/*.rs`` files, extra ``tests/*/main.rs``
    targets, and explicit ``[[test]]`` declarations for other names are
    rejected so the workspace never regresses back to hundreds of test binaries.
    """
    errors: list[str] = []
    for manifest_path in iter_manifests(root):
        crate_dir = manifest_path.parent
        rel_manifest = manifest_path.relative_to(root).as_posix()

        # Check explicit [[test]] blocks in Cargo.toml.
        in_test_table = False
        table_line = 0
        for lineno, raw_line in enumerate(
            manifest_path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            stripped = raw_line.strip()
            if stripped.startswith("[[") and stripped.endswith("]]"):
                in_test_table = stripped == "[[test]]"
                table_line = lineno
                continue
            if stripped.startswith("["):
                in_test_table = False
                continue
            if in_test_table:
                match = TEST_TARGET_NAME_RE.match(raw_line)
                if match and match.group(1) not in ALLOWED_INTEGRATION_TEST_TARGETS:
                    errors.append(
                        f"{rel_manifest}:{table_line}: explicit [[test]] target "
                        f"'{match.group(1)}' is forbidden; add a module under "
                        f"tests/integration/ (or tests/process_env/) instead"
                    )

        tests_dir = crate_dir / "tests"
        if not tests_dir.is_dir():
            continue
        for entry in sorted(tests_dir.iterdir()):
            rel_entry = entry.relative_to(root).as_posix()
            if entry.is_file() and entry.suffix == ".rs":
                errors.append(
                    f"{rel_entry}: standalone top-level integration test binary "
                    f"is forbidden; add a module under tests/integration/ "
                    f"(or tests/process_env/ for env/cwd mutations)"
                )
            elif entry.is_dir() and (entry / "main.rs").is_file():
                if entry.name not in ALLOWED_INTEGRATION_TEST_TARGETS:
                    errors.append(
                        f"{rel_entry}/main.rs: integration test binary "
                        f"'{entry.name}' is forbidden; only 'integration' and "
                        f"'process_env' are allowed under tests/"
                    )
    return errors


def check(root: Path) -> list[str]:
    manifests = [parse_manifest(path) for path in iter_manifests(root)]
    errors: list[str] = []
    for manifest_path in iter_manifests(root):
        errors.extend(_dependency_errors(root, manifest_path))
    errors.extend(_source_errors(root, manifests))
    errors.extend(_test_layout_errors(root))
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
