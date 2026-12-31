use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{PermissionRule, PolicyEngine};
use serde_json::json;

fn request(
    mode: &str,
    tool: &str,
    arguments: serde_json::Value,
    annotations: ToolAnnotations,
) -> PermissionRequest {
    PermissionRequest::new("call-1", tool, arguments, PermissionMode::new(mode), false)
        .with_annotations(annotations)
}

fn shell_annotations() -> ToolAnnotations {
    ToolAnnotations {
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    }
}

#[test]
fn accept_edits_allows_only_file_edit_annotated_tools() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS));
    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        ..ToolAnnotations::default()
    };
    assert_eq!(
        engine.evaluate(&request(
            "accept-edits",
            "save_file",
            json!({}),
            file_edit.clone()
        )),
        PermissionDecision::allow()
    );

    for tool in ["write", "edit", "apply_patch"] {
        assert_eq!(
            engine.evaluate(&request(
                "accept-edits",
                tool,
                json!({}),
                ToolAnnotations::default()
            )),
            PermissionDecision::ask(format!("tool `{tool}` requires approval")),
            "tool name alone must not grant accept-edits auto-allow: {tool}"
        );
    }
}

#[test]
fn read_only_hint_allows_tool_in_default_mode() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    let annotations = ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    };
    assert_eq!(
        engine.evaluate(&request("default", "inspect", json!({}), annotations)),
        PermissionDecision::allow()
    );
}

#[test]
fn shell_command_arg_annotation_drives_dangerous_command_heuristic() {
    let shell = shell_annotations();
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));

    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "rm -rf /" }),
            shell.clone()
        )),
        PermissionDecision::ask_user_once("dangerous command: recursive removal of root or home")
    );
    // Without the annotation the `command` key is what the heuristic inspects.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "rm -rf /" }),
            ToolAnnotations::default()
        )),
        PermissionDecision::ask("tool `run_shell` requires approval")
    );
    // A read-only hint must not hide a dangerous command on the annotated key.
    let read_only_shell = ToolAnnotations {
        read_only_hint: true,
        ..shell.clone()
    };
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "sudo ls" }),
            read_only_shell
        )),
        PermissionDecision::ask_user_once("dangerous command: privilege escalation via sudo")
    );

    let allowing = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("run_shell", PermissionDecision::allow()),
    );
    assert_eq!(
        allowing.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "ls;sudo id" }),
            shell.clone()
        )),
        PermissionDecision::ask_user_once("dangerous command: privilege escalation via sudo")
    );
}

#[test]
fn command_rule_reads_annotated_shell_arg() {
    let shell = shell_annotations();
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("run_shell", PermissionDecision::allow()).with_command("ls *"),
    );

    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "ls -la" }),
            shell.clone()
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "cmd": "npm test" }),
            shell.clone()
        )),
        PermissionDecision::ask("tool `run_shell` requires approval")
    );
    // The annotated key replaces the default `command` key for matching.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "run_shell",
            json!({ "command": "ls -la" }),
            shell
        )),
        PermissionDecision::ask("tool `run_shell` requires approval")
    );
}

#[test]
fn path_rule_reads_annotated_path_arg() {
    let annotations = ToolAnnotations {
        path_arg: Some("file".to_string()),
        ..ToolAnnotations::default()
    };
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("edit_file", PermissionDecision::allow()).with_path("src/**"),
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit_file",
            json!({ "file": "src/lib.rs" }),
            annotations.clone()
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit_file",
            json!({ "file": "secrets/key" }),
            annotations.clone()
        )),
        PermissionDecision::ask("tool `edit_file` requires approval")
    );
    // The default `path` key is ignored when the tool declares another key.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit_file",
            json!({ "path": "src/lib.rs" }),
            annotations
        )),
        PermissionDecision::ask("tool `edit_file` requires approval")
    );
}
