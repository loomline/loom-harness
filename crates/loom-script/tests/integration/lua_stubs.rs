//! Loads the editor stub `stubs/loom.lua` in a real Lua 5.4 VM and checks that
//! it is valid syntax and exposes declarations without invoking host APIs.

const STUB: &str = include_str!("../../../../stubs/loom.lua");

#[test]
fn loom_stub_loads_and_declares_the_global_api() {
    let lua = mlua::Lua::new();
    lua.load(STUB)
        .set_name("stubs/loom.lua")
        .exec()
        .expect("stub must be valid Lua 5.4 syntax");
    assert_eq!(
        lua.load("return type(loom)").eval::<String>().unwrap(),
        "table"
    );
    for name in [
        "register_tool",
        "register_command",
        "register_provider",
        "register_middleware",
        "register_skill",
        "register_template",
        "register_subagent",
        "register_tool_group",
        "register_prompt_section",
        "register_mcp_server",
        "register_rpc_method",
        "on",
        "append_entry",
        "set_state",
    ] {
        let kind: String = lua
            .load(format!("return type(loom.{name})"))
            .eval()
            .unwrap();
        assert_eq!(kind, "function", "loom.{name}");
    }
    for (table, method) in [
        ("model", "complete"),
        ("jobs", "submit"),
        ("jobs", "status"),
        ("jobs", "list"),
        ("jobs", "cancel"),
        ("bus", "subscribe"),
        ("bus", "publish"),
        ("ephemeral", "set"),
        ("ephemeral", "get"),
        ("ephemeral", "delete"),
        ("ephemeral", "clear"),
        ("cache", "set"),
        ("cache", "get"),
        ("cache", "delete"),
        ("cache", "list"),
        ("ui", "descriptor"),
        ("ui", "remove_descriptor"),
        ("ui", "render_descriptor"),
        ("ui", "remove_render_descriptor"),
        ("ui", "clear_descriptors"),
        ("ui", "declare_resource"),
        ("ui", "withdraw_resource"),
    ] {
        let kind: String = lua
            .load(format!("return type(loom.{table}.{method})"))
            .eval()
            .unwrap();
        assert_eq!(kind, "function", "loom.{table}.{method}");
    }
}

#[test]
fn loom_stub_documents_events_and_context_surface() {
    for event in [
        "session_start",
        "session_shutdown",
        "agent_start",
        "agent_end",
        "agent_settled",
        "turn_start",
        "turn_end",
        "model_call_start",
        "model_call_end",
        "tool_call_start",
        "tool_call_end",
        "system_prompt",
        "system_prompt_assembled",
        "custom",
        "extension_input_result",
        "model_complete",
        "transform_input",
        "claim_input",
        "context",
        "transform_context",
        "convert_to_llm",
        "before_provider_request",
        "before_model_call",
        "after_provider_response",
        "after_model_call",
        "before_tool_call",
        "after_tool_call",
        "on_turn_end",
        "before_settle",
        "compact_before",
        "compact_summary",
        "on_system_prompt",
        "request_context",
        "tool_loadout",
        "on_event",
        "session_before_switch",
        "session_before_fork",
        "session_before_tree",
    ] {
        assert!(
            STUB.contains(&format!("\"{event}\"")),
            "stub missing event {event}"
        );
    }
    for name in [
        "ctx.log",
        "workspace",
        "config_dir",
        "config",
        "scope",
        "session_id",
        "agent_id",
        "parent_session_id",
        "agent_kind",
        "host",
        "background_work",
        "read_entries",
        "request_input",
        "execute_tool",
        "is_idle",
        "wait_for_idle",
        "abort",
        "compact",
        "fork",
        "switch_session",
        "navigate_tree",
        "reload",
        "shutdown",
        "job_status",
        "list_jobs",
        "tool_call_id",
        "tool_name",
        "is_cancelled",
        "emit_update",
        "show_ui",
        "update_ui",
        "close_ui",
        "wait_ui",
        "request_ui",
        "exposure",
        "namespace",
        "default_active",
        "annotations",
        "execution_mode",
        "timeout_ms",
        "read_only",
        "read_entries",
        "append_entry",
        "set_state",
    ] {
        assert!(STUB.contains(name), "stub missing {name}");
    }
}
