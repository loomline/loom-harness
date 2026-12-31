use loom_core::{ErrorKind, LoomError};
use loom_protocol::*;
use serde_json::json;

#[test]
fn command_and_extension_params_roundtrip() {
    let cases = [
        (
            serde_json::to_value(CommandListParams {
                session_id: "s1".into(),
            })
            .unwrap(),
            json!({"session_id": "s1"}),
        ),
        (
            serde_json::to_value(CommandRunParams {
                session_id: "s1".into(),
                name: "review".into(),
                arguments: "--staged".into(),
                client_request_id: None,
            })
            .unwrap(),
            json!({"session_id": "s1", "name": "review", "arguments": "--staged"}),
        ),
        (
            serde_json::to_value(ExtensionListParams {
                session_id: "s1".into(),
            })
            .unwrap(),
            json!({"session_id": "s1"}),
        ),
        (
            serde_json::to_value(ExtensionReloadParams {
                session_id: "s1".into(),
            })
            .unwrap(),
            json!({"session_id": "s1"}),
        ),
    ];
    for (value, expected) in cases {
        assert_eq!(value, expected);
        let text = serde_json::to_string(&value).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, value);
    }

    // `arguments` is optional on the wire and defaults to empty.
    let run: CommandRunParams =
        serde_json::from_value(json!({"session_id": "s1", "name": "review"})).unwrap();
    assert_eq!(run.arguments, "");
    let list: CommandListParams = serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(list.session_id, "s1");
    let extensions: ExtensionListParams =
        serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(extensions.session_id, "s1");
    let reload: ExtensionReloadParams =
        serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(reload.session_id, "s1");
    assert!(serde_json::from_value::<CommandRunParams>(json!({})).is_err());
}

#[test]
fn command_and_extension_results_roundtrip_with_wire_names() {
    let commands = vec![
        CommandInfo {
            name: "review".into(),
            description: "Review the diff".into(),
            kind: CommandKind::Extension,
            source: Some("review-ext".into()),
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
        CommandInfo {
            name: "skill:rust-helper".into(),
            description: "Skill trigger".into(),
            kind: CommandKind::Skill,
            source: Some("skills/rust".into()),
            argument_hint: Some("<target>".into()),
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: vec!["rust-helper".into()],
            has_completions: false,
            keybinding_hint: None,
        },
        CommandInfo {
            name: "init".into(),
            description: "Prompt template".into(),
            kind: CommandKind::Template,
            source: None,
            argument_hint: Some("$1".into()),
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
        CommandInfo {
            name: "help".into(),
            description: "Built-in".into(),
            kind: CommandKind::Builtin,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
    ];
    let list = CommandListResult {
        commands: commands.clone(),
        diagnostics: Vec::new(),
    };
    let value = serde_json::to_value(&list).unwrap();
    let kinds: Vec<&str> = value["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["extension", "skill", "template", "builtin"]);
    let actions: Vec<&str> = value["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["output_action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        vec!["display", "submit_to_model", "submit_to_model", "display"]
    );
    assert!(value["commands"][0].get("argument_hint").is_none());
    assert!(value["commands"][0].get("aliases").is_none());
    assert!(value["commands"][2].get("source").is_none());
    assert!(value["commands"][0].get("hidden").is_none());
    assert!(value["commands"][0].get("overrides_local").is_none());
    assert_eq!(value["commands"][1]["argument_hint"], "<target>");
    assert_eq!(value["commands"][1]["aliases"], json!(["rust-helper"]));
    let decoded: CommandListResult = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, list);

    // Older command/run responses carrying only `output` still deserialize
    // cleanly with `command: None` and `output_action: Display`.
    let legacy_run: CommandRunResult = serde_json::from_value(json!({"output": "done"})).unwrap();
    assert_eq!(
        legacy_run,
        CommandRunResult {
            output: "done".into(),
            command: None,
            output_action: CommandOutputAction::Display,
        }
    );

    let run = CommandRunResult {
        output: "expanded skill".into(),
        command: Some(commands[1].clone()),
        output_action: CommandOutputAction::SubmitToModel,
    };
    let value = serde_json::to_value(&run).unwrap();
    assert_eq!(value["output"], "expanded skill");
    assert_eq!(value["output_action"], "submit_to_model");
    assert_eq!(value["command"]["name"], "skill:rust-helper");
    assert_eq!(value["command"]["aliases"], json!(["rust-helper"]));
    assert_eq!(
        serde_json::from_value::<CommandRunResult>(value).unwrap(),
        run
    );

    // CommandsChanged is a transient live-only event.
    let changed = SessionEvent::CommandsChanged;
    assert!(changed.is_transient());
    let changed_value = serde_json::to_value(&changed).unwrap();
    assert_eq!(changed_value, json!({"type": "commands_changed"}));
    assert_eq!(
        serde_json::from_value::<SessionEvent>(changed_value).unwrap(),
        SessionEvent::CommandsChanged
    );

    let listing = ExtensionListResult {
        generation: 7,
        extensions: vec![
            ExtensionInfo {
                name: "review-ext".into(),
                version: "0.2.0".into(),
                source: Some("extension.toml".into()),
                api_version: Some("1".into()),
                capabilities: vec!["tool:review".into(), "mode:review".into()],
                errors: vec![],
            },
            ExtensionInfo {
                name: "broken".into(),
                version: String::new(),
                source: None,
                api_version: None,
                capabilities: vec![],
                errors: vec!["missing manifest".into()],
            },
        ],
    };
    let value = serde_json::to_value(&listing).unwrap();
    assert_eq!(value["generation"], 7);
    assert_eq!(value["extensions"][0]["name"], "review-ext");
    assert_eq!(value["extensions"][0]["version"], "0.2.0");
    assert_eq!(value["extensions"][0]["source"], "extension.toml");
    assert_eq!(value["extensions"][0]["api_version"], "1");
    assert_eq!(
        value["extensions"][0]["capabilities"],
        json!(["tool:review", "mode:review"])
    );
    assert_eq!(value["extensions"][0]["errors"], json!([]));
    assert!(value["extensions"][1].get("source").is_none());
    assert!(value["extensions"][1].get("api_version").is_none());
    let decoded: ExtensionListResult = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, listing);

    let reload = ExtensionReloadResult {
        reloaded: true,
        diagnostics: Vec::new(),
    };
    let value = serde_json::to_value(&reload).unwrap();
    assert_eq!(value, json!({"reloaded": true}));
    assert_eq!(
        serde_json::from_value::<ExtensionReloadResult>(value).unwrap(),
        reload
    );

    // Sparse extension entries tolerate omitted optional/defaulted fields.
    let sparse: ExtensionInfo = serde_json::from_value(json!({"name": "minimal"})).unwrap();
    assert_eq!(sparse.version, "");
    assert!(sparse.source.is_none());
    assert!(sparse.api_version.is_none());
    assert!(sparse.capabilities.is_empty());
    assert!(sparse.errors.is_empty());
}

#[test]
fn initialize_version_fields_and_defaults() {
    let params: InitializeParams = serde_json::from_value(json!({
        "client_info": {"name": "client", "version": "1.0"}
    }))
    .unwrap();
    assert_eq!(params.protocol_version, PROTOCOL_VERSION);
    assert_eq!(params.capabilities, None);

    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(value["protocol_version"], 1);

    let result = InitializeResult {
        server_info: ServerInfo {
            name: "loom".into(),
            version: "0.1.0".into(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        capabilities: ServerCapabilities::default(),
        workspace: None,
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["protocol_version"], 1);
    assert_eq!(value["api_version"], 1);
    assert!(value.get("workspace").is_none());
    assert_eq!(
        serde_json::from_value::<InitializeResult>(value).unwrap(),
        result
    );

    // Older servers omitting `api_version` and `workspace` deserialize as zero
    // and none.
    let legacy: InitializeResult = serde_json::from_value(json!({
        "server_info": {"name": "loom", "version": "0.1.0"},
        "protocol_version": 1,
        "capabilities": {"attachments": true}
    }))
    .unwrap();
    assert_eq!(legacy.api_version, 0);
    assert_eq!(legacy.protocol_version, 1);
    assert!(legacy.workspace.is_none());
}

#[test]
fn initialize_workspace_metadata_roundtrip_and_omissions() {
    let workspace = WorkspaceInfo {
        root: "/tmp/project".into(),
        name: Some("project".into()),
    };
    let value = serde_json::to_value(&workspace).unwrap();
    assert_eq!(value, json!({"root": "/tmp/project", "name": "project"}));
    assert_eq!(
        serde_json::from_value::<WorkspaceInfo>(value).unwrap(),
        workspace
    );

    // The display name is optional and omitted when absent.
    let unnamed = WorkspaceInfo {
        root: "/tmp/project".into(),
        name: None,
    };
    let value = serde_json::to_value(&unnamed).unwrap();
    assert_eq!(value, json!({"root": "/tmp/project"}));
    assert_eq!(
        serde_json::from_value::<WorkspaceInfo>(value).unwrap(),
        unnamed
    );

    // `root` is required.
    assert!(serde_json::from_value::<WorkspaceInfo>(json!({"name": "project"})).is_err());

    let result = InitializeResult {
        server_info: ServerInfo {
            name: "loom".into(),
            version: "0.1.0".into(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        capabilities: ServerCapabilities::default(),
        workspace: Some(workspace.clone()),
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value["workspace"],
        json!({"root": "/tmp/project", "name": "project"})
    );
    assert_eq!(
        serde_json::from_value::<InitializeResult>(value).unwrap(),
        result
    );
}

#[test]
fn method_names_are_listed_for_feature_detection() {
    assert_eq!(methods::COMMAND_LIST, "command/list");
    assert_eq!(methods::COMMAND_RUN, "command/run");
    assert_eq!(methods::RESOURCE_RELOAD, "resource/reload");
    assert_eq!(methods::EXTENSION_LIST, "extension/list");
    assert_eq!(methods::EXTENSION_RELOAD, "extension/reload");
    assert_eq!(methods::SESSION_SET_THINKING, "session/set_thinking");
    assert_eq!(methods::SESSION_TREE, "session/tree");
    assert_eq!(methods::SESSION_HISTORY, "session/history");
    assert_eq!(methods::SESSION_SWITCH_LEAF, "session/switch_leaf");
    assert_eq!(methods::FILES_SEARCH, "files/search");
    assert_eq!(methods::FILES_SEARCH_CANCEL, "files/search/cancel");
    for method in [
        methods::COMMAND_LIST,
        methods::COMMAND_RUN,
        methods::RESOURCE_RELOAD,
        methods::EXTENSION_LIST,
        methods::EXTENSION_RELOAD,
        methods::EXTENSION_UI_RESOLVE,
        methods::EXTENSION_UI_RESOURCE_MESSAGE,
        methods::SESSION_UNSUBSCRIBE,
        methods::SESSION_SET_THINKING,
        methods::SESSION_TREE,
        methods::SESSION_HISTORY,
        methods::SESSION_SWITCH_LEAF,
        methods::FILES_SEARCH,
        methods::FILES_SEARCH_CANCEL,
        methods::TRIGGER_LIST,
        methods::ARTIFACT_LIST,
        methods::BOARD_LIST,
        methods::BOARD_READ,
        methods::BOARD_POST,
        methods::BOARD_MARK_READ,
        methods::TASK_LIST,
        methods::TASK_READ_OUTPUT,
        methods::TASK_STOP,
        methods::TASK_SEND_INPUT,
    ] {
        assert!(
            methods::ALL.contains(&method),
            "methods::ALL missing {method}"
        );
    }
    assert!(methods::ALL.contains(&methods::COMMAND_COMPLETE));
    assert!(methods::ALL.contains(&methods::SESSION_DEQUEUE_INPUT));
    assert!(methods::ALL.contains(&methods::SESSION_SET_LABEL));
    assert_eq!(methods::ALL.len(), 50);
}

#[test]
fn error_shapes_carry_structured_loom_error_data() {
    let not_found = LoomError::new(ErrorKind::NotFound, "unknown command: nope");
    let error = RpcError::with_error_info(error_codes::SESSION_NOT_FOUND, not_found.clone());
    let response = Response::error(9, error);
    let line = to_line(&response);
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(value["id"], 9);
    assert_eq!(value["error"]["code"], -32002);
    assert_eq!(value["error"]["message"], "unknown command: nope");
    assert_eq!(value["error"]["data"]["kind"], "not_found");
    assert_eq!(value["error"]["data"]["message"], "unknown command: nope");
    assert_eq!(value["error"]["data"]["retryable"], false);
    let parsed = parse_incoming(line.trim_end());
    assert_eq!(
        parsed,
        Incoming::Response(Response::error(
            9,
            RpcError::with_error_info(error_codes::SESSION_NOT_FOUND, not_found)
        ))
    );

    let invalid = LoomError::new(ErrorKind::InvalidRequest, "name must not be empty");
    let error = RpcError::with_error_info(error_codes::INVALID_PARAMS, invalid);
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["code"], -32602);
    assert_eq!(value["data"]["kind"], "invalid_request");
    let roundtrip: RpcError = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, error);

    let plain = RpcError::invalid_params("invalid params: missing field `session_id`");
    let value = serde_json::to_value(&plain).unwrap();
    assert_eq!(value["code"], -32602);
    assert!(value.get("data").is_none());
}
