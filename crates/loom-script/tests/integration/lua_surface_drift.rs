//! Guards the Lua editor stub and docs against drifting from the installed
//! isolated runtime surface and hook registration tables.

use std::collections::BTreeSet;

const STUB: &str = include_str!("../../../../stubs/loom.lua");
const DOCS: &str = include_str!("../../../../docs/lua-api.md");
const LUA_API_TYPES: &str = include_str!("../../src/isolated/lua_api/types.rs");
const LUA_API_REG: &str = include_str!("../../src/isolated/lua_api/registration.rs");
const LUA_RESOURCES: &str = include_str!("../../src/isolated/lua_resources.rs");
const BRIDGE: &str = include_str!("../../src/isolated/bridge.rs");
const BRIDGE_CTX: &str = include_str!("../../src/isolated/bridge_ctx.rs");
const JSON_API: &str = include_str!("../../src/json_api.rs");

const TABLE_ROOTS: [&str; 8] = [
    "model",
    "models",
    "jobs",
    "json",
    "bus",
    "ephemeral",
    "cache",
    "ui",
];

// Isolated ABI-only alias/slot declarations handled outside `function loom.*`
// declarations in `stubs/loom.lua`.
const STUB_ALIAS_PATHS: [&str; 1] = ["jobs.get"];
const STUB_FIELD_ONLY_PATHS: [&str; 1] = ["register_slot"];

// Isolated-only/alias context members documented separately or aliased.
const CTX_ALIASES: [&str; 6] = [
    "extension_dir",
    "invoke",
    "rename_session",
    "set_session_metadata",
    "append_session_metadata",
    "compact_session",
];
const CTX_EXTRA_ALIASES: [&str; 1] = ["fork_session"];

fn first_string_literal(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let mut chars = trimmed.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut value = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            value.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(value);
        } else {
            value.push(ch);
        }
    }
    None
}

fn quoted_strings(source: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut chars = source.chars();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            continue;
        }
        let mut value = String::new();
        let mut escaped = false;
        for inner in chars.by_ref() {
            if escaped {
                value.push(inner);
                escaped = false;
            } else if inner == '\\' {
                escaped = true;
            } else if inner == '"' {
                break;
            } else {
                value.push(inner);
            }
        }
        names.insert(value);
    }
    names
}

fn set_names(source: &str, receiver: &str) -> BTreeSet<String> {
    let needle = format!("{receiver}.set(");
    let mut names = BTreeSet::new();
    let mut rest = source;
    while let Some(index) = rest.find(&needle) {
        let after = &rest[index + needle.len()..];
        if let Some(name) = first_string_literal(after) {
            names.insert(name);
        }
        rest = after;
    }
    names
}

fn parse_match_strings(source: &str, start_marker: &str, end_marker: &str) -> BTreeSet<String> {
    let start = source
        .find(start_marker)
        .unwrap_or_else(|| panic!("missing marker `{start_marker}`"));
    let rest = &source[start..];
    let end = rest
        .find(end_marker)
        .unwrap_or_else(|| panic!("missing end marker `{end_marker}`"));
    quoted_strings(&rest[..end])
}

fn implementation_events() -> BTreeSet<String> {
    let mut events = BTreeSet::new();
    events.extend(parse_match_strings(
        LUA_API_TYPES,
        "impl IsolatedHookKind",
        "impl IsolatedSessionMutationKind",
    ));
    events.extend(parse_match_strings(
        LUA_API_TYPES,
        "impl IsolatedSessionMutationKind",
        "impl IsolatedLifecycleKind",
    ));
    events.extend(parse_match_strings(
        LUA_API_TYPES,
        "impl IsolatedLifecycleKind",
        "pub(crate) enum IsolatedMiddlewarePoint",
    ));
    events.insert("resource_discovery".to_string());
    // Isolated-only hook points that aren't in the legacy LoomEventName alias yet.
    for extra in ["model_select", "thinking_select", "provider_headers"] {
        events.remove(extra);
    }
    events
}

fn ui_loop_methods() -> BTreeSet<String> {
    let start = BRIDGE.find("pub(crate) fn install_ui").expect("install_ui");
    let rest = &BRIDGE[start..];
    let end = rest.find("let st = Rc::clone").expect("end of ui loop");
    let slice = &rest[..end];
    let mut methods = BTreeSet::new();
    for line in slice.lines() {
        let trimmed = line.trim();
        if let Some(after) = trimmed.strip_prefix("(\"")
            && let Some((name, _)) = after.split_once('"')
        {
            methods.insert(name.to_string());
        }
    }
    methods
}

fn implementation_api_paths() -> BTreeSet<String> {
    let mut top_level = BTreeSet::new();
    for source in [LUA_API_REG, LUA_RESOURCES, BRIDGE, JSON_API] {
        top_level.extend(set_names(source, "loom"));
    }
    for root in TABLE_ROOTS {
        assert!(
            top_level.contains(root),
            "isolated runtime does not install table root loom.{root}"
        );
    }
    let mut paths: BTreeSet<String> = top_level
        .into_iter()
        .filter(|name| !TABLE_ROOTS.contains(&name.as_str()))
        .collect();
    for (root, source, receiver) in [
        ("model", BRIDGE, "model"),
        ("models", LUA_API_REG, "models"),
        ("jobs", BRIDGE, "jobs"),
        ("json", JSON_API, "json"),
        ("bus", BRIDGE, "bus"),
        ("ephemeral", BRIDGE, "ephemeral"),
        ("cache", BRIDGE, "cache"),
        ("ui", BRIDGE, "ui"),
    ] {
        for method in set_names(source, receiver) {
            paths.insert(format!("{root}.{method}"));
        }
    }
    for method in ui_loop_methods() {
        paths.insert(format!("ui.{method}"));
    }
    for alias in STUB_ALIAS_PATHS {
        paths.remove(alias);
    }
    paths
}

fn stub_api_paths() -> BTreeSet<String> {
    let mut paths: BTreeSet<String> = STUB
        .lines()
        .filter_map(|line| line.trim().strip_prefix("function loom."))
        .filter_map(|rest| {
            rest.split_once('(')
                .map(|(path, _)| path.trim().to_string())
        })
        .collect();
    for field in STUB_FIELD_ONLY_PATHS {
        if STUB.contains(&format!("---@field {field}?")) {
            paths.insert(field.to_string());
        }
    }
    paths
}

fn stub_event_names() -> BTreeSet<String> {
    let start = STUB
        .find("---@alias LoomEventName")
        .expect("stub LoomEventName alias");
    let rest = &STUB[start..];
    let end = rest.find("---@class").expect("class after LoomEventName");
    rest[..end]
        .lines()
        .filter_map(|line| line.trim().strip_prefix("---|"))
        .map(|name| name.trim().trim_matches('"').to_string())
        .collect()
}

fn assert_all_events_documented(events: &BTreeSet<String>) {
    for event in events {
        assert!(
            STUB.contains(&format!("\"{event}\"")),
            "stub missing event `{event}`"
        );
        assert!(
            DOCS.contains(event.as_str()),
            "docs/lua-api.md missing event `{event}`"
        );
    }
}

#[test]
fn stub_and_docs_cover_implemented_hook_events() {
    let events = implementation_events();
    assert!(!events.is_empty());
    assert_all_events_documented(&events);
    let stub_events = stub_event_names();
    for event in &events {
        if matches!(event.as_str(), "session_forked" | "session_tree_navigated") {
            assert!(
                STUB.contains(&format!("\"{event}\"")),
                "stub missing isolated lifecycle event `{event}`"
            );
            continue;
        }
        assert!(
            stub_events.contains(event),
            "stub LoomEventName missing implemented event `{event}`"
        );
    }
}

#[test]
fn stub_and_docs_cover_implemented_loom_api() {
    let paths = implementation_api_paths();
    assert!(!paths.is_empty());
    assert_eq!(
        stub_api_paths(),
        paths,
        "stub function declarations must match the installed isolated loom table"
    );
    for path in &paths {
        if path.contains('.') {
            assert!(
                DOCS.contains(&format!("loom.{path}")),
                "docs/lua-api.md missing `loom.{path}`"
            );
        } else {
            assert!(
                DOCS.contains(path.as_str()),
                "docs/lua-api.md missing `{path}`"
            );
        }
    }
}

#[test]
fn stub_and_docs_cover_implemented_context_surface() {
    let mut names = BTreeSet::new();
    for source in [BRIDGE, BRIDGE_CTX] {
        names.extend(set_names(source, "ctx"));
    }
    for alias in CTX_ALIASES.into_iter().chain(CTX_EXTRA_ALIASES) {
        names.remove(alias);
    }
    assert!(!names.is_empty());
    for name in &names {
        assert!(
            STUB.contains(&format!("---@field {name}")),
            "stub LoomContext missing field `{name}`"
        );
        assert!(
            DOCS.contains(name.as_str()),
            "docs/lua-api.md missing context member `{name}`"
        );
    }
    assert!(
        STUB.contains("messages: fun"),
        "stub missing ctx.session.messages"
    );
    assert!(
        DOCS.contains("session.messages"),
        "docs/lua-api.md missing ctx.session.messages"
    );
    for field in [
        "session_id",
        "agent_id",
        "parent_session_id",
        "agent_kind",
        "model",
        "trigger",
        "background_work",
        "host",
    ] {
        assert!(
            STUB.contains(&format!("---@field {field}")),
            "stub LoomContext missing flattened scope field `{field}`"
        );
        assert!(
            DOCS.contains(field),
            "docs/lua-api.md missing flattened scope field `{field}`"
        );
    }
    assert!(
        DOCS.contains("not a sandbox") && DOCS.contains("capability tokens"),
        "docs/lua-api.md must state that extensions are trusted code and capability tokens are not a sandbox"
    );
}
