//! Guards the Lua editor stub and docs against drifting from the installed
//! runtime surface and hook registration tables.

use std::collections::BTreeSet;

const STUB: &str = include_str!("../../../stubs/loom.lua");
const DOCS: &str = include_str!("../../../docs/lua-api.md");
const LUA_API: &str = include_str!("../src/lua_api.rs");
const SESSION_API: &str = include_str!("../src/session_api.rs");
const RUNTIME: &str = include_str!("../src/runtime.rs");
const LIFETIMES: &str = include_str!("../src/lifetimes.rs");
const BUS: &str = include_str!("../src/bus.rs");
const JOBS_API: &str = include_str!("../src/jobs_api.rs");
const JSON_API: &str = include_str!("../src/json_api.rs");
const UI: &str = include_str!("../src/ui.rs");
const NESTED_TOOL: &str = include_str!("../src/nested_tool.rs");
const REGISTRATIONS: &str = include_str!("../src/registrations.rs");
const EVENT: &str = include_str!("../../loom-ext/src/event.rs");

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

fn hook_event_names() -> BTreeSet<String> {
    let start = REGISTRATIONS
        .find("pub(crate) fn parse(name: &str)")
        .expect("HookEvent::parse");
    let rest = &REGISTRATIONS[start..];
    let end = rest
        .find("pub(crate) fn is_notification")
        .expect("HookEvent::is_notification");
    quoted_strings(&rest[..end])
}

fn event_kind_names() -> BTreeSet<String> {
    let start = EVENT
        .find("pub const fn as_str(self)")
        .expect("EventKind::as_str");
    let rest = &EVENT[start..];
    let end = rest
        .find("pub fn parse(name: &str)")
        .expect("EventKind::parse");
    quoted_strings(&rest[..end])
}

fn implementation_events() -> BTreeSet<String> {
    let mut events = hook_event_names();
    events.extend(event_kind_names());
    events
}

fn implementation_api_paths() -> BTreeSet<String> {
    let mut top_level = BTreeSet::new();
    for source in [LUA_API, LIFETIMES, BUS, JOBS_API, JSON_API, UI] {
        top_level.extend(set_names(source, "loom"));
    }
    for root in TABLE_ROOTS {
        assert!(
            top_level.contains(root),
            "runtime does not install table root loom.{root}"
        );
    }
    let mut paths: BTreeSet<String> = top_level
        .into_iter()
        .filter(|name| !TABLE_ROOTS.contains(&name.as_str()))
        .collect();
    for (root, source, receiver) in [
        ("model", LUA_API, "model"),
        ("models", LUA_API, "models"),
        ("jobs", JOBS_API, "jobs"),
        ("json", JSON_API, "json"),
        ("bus", BUS, "bus"),
        ("ui", UI, "ui"),
    ] {
        for method in set_names(source, receiver) {
            paths.insert(format!("{root}.{method}"));
        }
    }
    let ephemeral_start = LIFETIMES
        .find("fn install_ephemeral")
        .expect("install_ephemeral");
    let cache_start = LIFETIMES.find("fn install_cache").expect("install_cache");
    let lifetimes_end = LIFETIMES
        .find("pub(crate) fn install_lifetimes")
        .expect("install_lifetimes");
    for (root, slice) in [
        ("ephemeral", &LIFETIMES[ephemeral_start..cache_start]),
        ("cache", &LIFETIMES[cache_start..lifetimes_end]),
    ] {
        for method in set_names(slice, "table") {
            paths.insert(format!("{root}.{method}"));
        }
    }
    paths
}

fn stub_api_paths() -> BTreeSet<String> {
    STUB.lines()
        .filter_map(|line| line.trim().strip_prefix("function loom."))
        .filter_map(|rest| {
            rest.split_once('(')
                .map(|(path, _)| path.trim().to_string())
        })
        .collect()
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
    assert_eq!(
        stub_event_names(),
        events,
        "stub LoomEventName must match implemented hook/lifecycle events"
    );
}

#[test]
fn stub_and_docs_cover_implemented_loom_api() {
    let paths = implementation_api_paths();
    assert!(!paths.is_empty());
    assert_eq!(
        stub_api_paths(),
        paths,
        "stub function declarations must match the installed loom table"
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
    for source in [RUNTIME, SESSION_API, UI, JOBS_API, NESTED_TOOL] {
        names.extend(set_names(source, "ctx"));
    }
    // Path fields are attached through a shared helper that receives a table.
    names.extend(set_names(RUNTIME, "table"));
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
