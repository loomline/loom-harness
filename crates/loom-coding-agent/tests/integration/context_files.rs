use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures::stream;
use loom_coding_agent::config::Config;
use loom_coding_agent::context_files::{
    CONTEXT_MAX_BYTES, apply_context_sections, apply_context_sections_with_trust,
    load_context_sections, load_context_sections_with_trust,
};
use loom_coding_agent::prompt::build_system_prompt_sections_with_trust;
use loom_coding_agent::repl::{CommandAction, INIT_PROMPT, handle_command, run_repl_with_lines};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
};
use loom_resources::ResourceSet;
use loom_session::latest_prompt_snapshot;
use serde_json::json;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: None,
        usage: None,
    })]
}

fn base_sections() -> Vec<loom_core::PromptSection> {
    vec![
        loom_core::PromptSection::new("role", "Role", "default role"),
        loom_core::PromptSection::new("workspace", "Workspace", "/ws"),
        loom_core::PromptSection::new("tools", "Tools", "- read: Read"),
        loom_core::PromptSection::new("guidelines", "Guidelines", "- be nice"),
    ]
}

fn section_ids(sections: &[loom_core::PromptSection]) -> Vec<&str> {
    sections.iter().map(|section| section.id.as_str()).collect()
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn user_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn agents_files_load_user_then_ancestors_outermost_to_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let project = dir.path().join("project");
    let workspace = project.join("sub").join("deep");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    std::fs::write(user_config.join("AGENTS.md"), "user rules").unwrap();
    std::fs::write(project.join("AGENTS.md"), "project rules").unwrap();
    std::fs::write(project.join("sub").join("AGENTS.md"), "sub rules").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "workspace rules").unwrap();

    let sections = load_context_sections(&workspace, &user_config);
    assert_eq!(section_ids(&sections), vec!["context"]);
    let body = &sections[0].body;
    let expected_order = [
        (user_config.join("AGENTS.md"), "user rules"),
        (project.join("AGENTS.md"), "project rules"),
        (project.join("sub").join("AGENTS.md"), "sub rules"),
        (workspace.join("AGENTS.md"), "workspace rules"),
    ];
    let mut previous = 0;
    for (path, contents) in expected_order {
        let rendered = format!("# {}\n{}", path.display(), contents);
        let position = body
            .find(&rendered)
            .unwrap_or_else(|| panic!("missing `{rendered}` in {body}"));
        assert!(position >= previous, "out of order: {body}");
        previous = position;
    }
    assert!(body.contains("user rules\n\n# "));
    assert!(body.contains("workspace rules"));
}

#[test]
fn agents_context_truncates_at_cap_on_char_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    // Multi-byte content forces the truncation point onto a char boundary.
    let big = "é".repeat(CONTEXT_MAX_BYTES);
    std::fs::write(user_config.join("AGENTS.md"), &big).unwrap();

    let sections = load_context_sections(&workspace, &user_config);
    assert_eq!(section_ids(&sections), vec!["context"]);
    let body = &sections[0].body;
    let marker = "\n[context truncated]";
    let truncated = body
        .strip_suffix(marker)
        .expect("truncated context ends with marker");
    assert!(
        body.len() <= CONTEXT_MAX_BYTES,
        "body len {} > {CONTEXT_MAX_BYTES}",
        body.len()
    );
    assert!(body.len() + 4 > CONTEXT_MAX_BYTES, "cut too early");
    assert!(truncated.starts_with("# "));
}

#[test]
fn agents_context_over_32k_keeps_user_and_workspace_nearest_and_trims_outermost_first() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let outer = dir.path().join("outer");
    let workspace = outer.join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    std::fs::write(user_config.join("AGENTS.md"), "USER_RULES_INTACT").unwrap();
    std::fs::write(
        outer.join("AGENTS.md"),
        format!(
            "OUTER_HEAD_{}_OUTER_TAIL",
            "x".repeat(CONTEXT_MAX_BYTES + 4096)
        ),
    )
    .unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "WORKSPACE_RULES_INTACT").unwrap();

    let sections = load_context_sections(&workspace, &user_config);
    assert_eq!(section_ids(&sections), vec!["context"]);
    let body = &sections[0].body;
    assert!(
        body.len() <= CONTEXT_MAX_BYTES,
        "len {} > {CONTEXT_MAX_BYTES}",
        body.len()
    );
    assert!(body.ends_with("\n[context truncated]"));
    assert!(body.contains("USER_RULES_INTACT"));
    assert!(body.contains("WORKSPACE_RULES_INTACT"));
    assert!(!body.contains("OUTER_TAIL"));
    assert!(body.find("USER_RULES_INTACT").unwrap() < body.find("WORKSPACE_RULES_INTACT").unwrap());
}

#[test]
fn missing_context_files_add_no_sections() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    assert!(load_context_sections(&workspace, &user_config).is_empty());

    let mut sections = base_sections();
    apply_context_sections(&mut sections, &workspace, &user_config);
    assert_eq!(
        section_ids(&sections),
        vec!["role", "workspace", "tools", "guidelines"]
    );
}

#[test]
fn apply_context_sections_orders_context_after_workspace_and_before_plan() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "rules").unwrap();

    let mut sections = vec![
        loom_core::PromptSection::new("role", "Role", "default role"),
        loom_core::PromptSection::new("workspace", "Workspace", "/ws"),
        loom_core::PromptSection::new("plan", "Plan", "plan body"),
        loom_core::PromptSection::new("tools", "Tools", "- read: Read"),
        loom_core::PromptSection::new("guidelines", "Guidelines", "- be nice"),
    ];
    apply_context_sections(&mut sections, &workspace, &user_config);
    assert_eq!(
        section_ids(&sections),
        vec![
            "role",
            "workspace",
            "context",
            "plan",
            "tools",
            "guidelines"
        ]
    );
    assert!(sections[2].body.contains("rules"));

    // Re-applying replaces rather than duplicates.
    apply_context_sections(&mut sections, &workspace, &user_config);
    assert_eq!(
        section_ids(&sections),
        vec![
            "role",
            "workspace",
            "context",
            "plan",
            "tools",
            "guidelines"
        ]
    );
}

#[test]
fn system_md_replaces_role_guidelines_and_append_system_appends() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("config");
    let outer = dir.path().join("outer");
    let workspace = outer.join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(user_config.join("SYSTEM.md"), "user system").unwrap();
    std::fs::write(outer.join("SYSTEM.md"), "ancestor system").unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "near system").unwrap();
    std::fs::write(workspace.join("APPEND_SYSTEM.md"), "extra rules").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "context rules").unwrap();

    let sections = load_context_sections_with_trust(&workspace, &user_config, true);
    assert_eq!(
        section_ids(&sections),
        vec!["system", "context", "system_append"]
    );
    assert_eq!(sections[0].title, "System");
    assert_eq!(sections[0].body, "near system");
    assert_eq!(sections[2].id, "system_append");
    assert_eq!(sections[2].title, "System Append");
    assert_eq!(sections[2].body, "extra rules");

    let mut applied = base_sections();
    apply_context_sections_with_trust(&mut applied, &workspace, &user_config, true);
    assert_eq!(
        section_ids(&applied),
        vec!["system", "workspace", "context", "tools", "system_append"]
    );
    assert_eq!(applied[0].body, "near system");
    assert!(!applied.iter().any(|section| section.id == "role"));
    assert!(!applied.iter().any(|section| section.id == "guidelines"));

    // Without a workspace-level SYSTEM.md the nearest ancestor wins over the
    // user config fallback.
    std::fs::remove_file(workspace.join("SYSTEM.md")).unwrap();
    let ancestor = load_context_sections_with_trust(&workspace, &user_config, true);
    assert_eq!(ancestor[0].body, "ancestor system");

    // With no SYSTEM.md in any ancestor, the user config file is the fallback.
    let other_workspace = dir.path().join("unrelated");
    std::fs::create_dir_all(&other_workspace).unwrap();
    // Remove the ancestor SYSTEM.md along the shared temp root path as well.
    std::fs::remove_file(outer.join("SYSTEM.md")).unwrap();
    let fallback = load_context_sections_with_trust(&other_workspace, &user_config, true);
    assert_eq!(fallback[0].body, "user system");
}

#[tokio::test]
async fn system_md_and_append_are_reflected_in_prompt_sections_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "custom system prompt").unwrap();
    std::fs::write(workspace.join("APPEND_SYSTEM.md"), "appended rules").unwrap();

    let definitions = Vec::new();
    let prompt = build_system_prompt_sections_with_trust(
        &workspace,
        &definitions,
        &ResourceSet::default(),
        true,
    );
    let ids: Vec<&str> = prompt.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["system", "workspace", "system_append"]);
    assert_eq!(prompt.sections[0].body, "custom system prompt");
    assert_eq!(prompt.sections[2].body, "appended rules");
    assert!(!prompt.render().contains("You are loom"));
    assert!(prompt.render().contains("# System\ncustom system prompt"));
    assert!(prompt.render().contains("# System Append\nappended rules"));

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut config = test_config();
    config.trust_project = true;
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert!(
        latest_prompt_snapshot(&session.load_session().unwrap())
            .unwrap()
            .is_none(),
        "initial PromptSnapshot is deferred until turn 1 post-hook capture"
    );

    assert_eq!(run(&mut session, "hi").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    let snapshot_ids: Vec<&str> = snapshot
        .sections
        .iter()
        .map(|section| section.id.as_str())
        .collect();
    assert_eq!(snapshot_ids, vec!["system", "workspace", "system_append"]);
    assert!(snapshot.prompt.contains("custom system prompt"));
    assert!(snapshot.prompt.contains("appended rules"));
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap();
    assert!(system.contains("custom system prompt"));
    assert!(system.contains("appended rules"));
}

#[tokio::test]
async fn untrusted_workspace_system_and_append_files_are_ignored_by_prompt_and_session() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "untrusted system").unwrap();
    std::fs::write(workspace.join("APPEND_SYSTEM.md"), "untrusted append").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "agents rules").unwrap();

    let definitions = Vec::new();
    let prompt = build_system_prompt_sections_with_trust(
        &workspace,
        &definitions,
        &ResourceSet::default(),
        false,
    );
    let ids: Vec<&str> = prompt.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["role", "workspace", "context", "guidelines"]);
    assert!(!prompt.render().contains("untrusted system"));
    assert!(!prompt.render().contains("untrusted append"));
    assert!(prompt.render().contains("agents rules"));

    let sections = load_context_sections_with_trust(&workspace, &dir.path().join("config"), false);
    assert_eq!(section_ids(&sections), vec!["context"]);
    assert!(sections[0].body.contains("agents rules"));

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    assert!(
        latest_prompt_snapshot(&session.load_session().unwrap())
            .unwrap()
            .is_none(),
        "initial PromptSnapshot is deferred until turn 1 post-hook capture"
    );
    assert_eq!(run(&mut session, "hi").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(!snapshot.prompt.contains("untrusted system"));
    assert!(!snapshot.prompt.contains("untrusted append"));
    assert!(snapshot.prompt.contains("agents rules"));
    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap();
    assert!(!system.contains("untrusted system"));
    assert!(!system.contains("untrusted append"));
    assert!(system.contains("agents rules"));
}

#[tokio::test]
async fn agents_md_is_reread_between_turns_within_one_session() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "alpha rules").unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    std::fs::write(workspace.join("AGENTS.md"), "beta rules").unwrap();
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0].system.as_deref().unwrap();
    assert!(first.contains("alpha rules"), "{first}");
    assert!(!first.contains("beta rules"), "{first}");
    let second = requests[1].system.as_deref().unwrap();
    assert!(second.contains("beta rules"), "{second}");
    assert!(!second.contains("alpha rules"), "{second}");

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(snapshot.prompt.contains("beta rules"));
}

#[tokio::test]
async fn prompt_template_slash_command_expands_and_runs_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom/prompts")).unwrap();
    std::fs::write(
        workspace.join(".loom/prompts/greet.md"),
        "---\ndescription: Greet someone\n---\nSay hello to $1 from ${2:-the team}.\n",
    )
    .unwrap();

    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("greeted")]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    let action = handle_command(&mut session, "/greet world").await.unwrap();
    let CommandAction::Input(text) = action else {
        panic!("expected Input action, got {action:?}");
    };
    assert_eq!(text, "Say hello to world from the team.");

    assert_eq!(run(&mut session, &text).await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("user message sent to provider");
    assert_eq!(user_text(user), text);
}

#[tokio::test]
async fn builtin_commands_take_precedence_over_prompt_templates() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom/prompts")).unwrap();
    std::fs::write(workspace.join(".loom/prompts/model.md"), "template $1").unwrap();

    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    let action = handle_command(&mut session, "/model").await.unwrap();
    assert!(matches!(action, CommandAction::Output(_)), "{action:?}");

    let unknown = handle_command(&mut session, "/bogus").await.unwrap();
    match unknown {
        CommandAction::Output(text) => {
            assert!(text.contains("unknown command"), "{text}");
            assert!(text.contains("prompt templates"), "{text}");
        }
        other => panic!("expected Output, got {other:?}"),
    }
}

#[tokio::test]
async fn init_command_returns_instruct_prompt_and_repl_sends_it() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_response("done")]));

    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let action = handle_command(&mut session, "/init").await.unwrap();
    assert_eq!(action, CommandAction::Input(INIT_PROMPT.to_string()));
    assert!(INIT_PROMPT.contains("AGENTS.md"), "{INIT_PROMPT}");

    let out = SharedBuf::new();
    let lines = stream::iter(vec!["/init".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();

    let output = out.contents();
    assert!(output.contains("done"), "{output}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("user message sent to provider");
    assert_eq!(user_text(user), INIT_PROMPT);
}

#[tokio::test]
async fn deleting_system_md_restores_default_role_and_guidelines_sections() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "custom system prompt").unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut config = test_config();
    config.trust_project = true;
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    std::fs::remove_file(workspace.join("SYSTEM.md")).unwrap();
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0].system.as_deref().unwrap();
    assert!(first.contains("custom system prompt"), "{first}");
    assert!(!first.contains("# Role\n"), "{first}");
    let second = requests[1].system.as_deref().unwrap();
    assert!(second.contains("# Role\n"), "{second}");
    assert!(second.contains("# Guidelines\n"), "{second}");
    assert!(!second.contains("custom system prompt"), "{second}");

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(
        snapshot
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .collect::<Vec<_>>(),
        vec!["role", "workspace", "guidelines"]
    );
    assert_eq!(snapshot.prompt, second);
}

#[tokio::test]
async fn sessions_with_opposite_trust_keep_coherent_snapshots_and_requests() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "trusted system prompt").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "shared agents rules").unwrap();

    let trusted_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("trusted")]));
    let mut trusted_config = test_config();
    trusted_config.trust_project = true;
    let mut trusted = CodingSession::builder(&workspace)
        .config(trusted_config)
        .provider(trusted_provider.clone())
        .build()
        .unwrap();

    let untrusted_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("untrusted")]));
    let mut untrusted_config = test_config();
    untrusted_config.trust_project = false;
    let mut untrusted = CodingSession::builder(&workspace)
        .config(untrusted_config)
        .provider(untrusted_provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut trusted, "trusted turn").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run(&mut untrusted, "untrusted turn").await,
        AgentEndReason::Completed
    );

    let trusted_requests = trusted_provider.requests();
    assert_eq!(trusted_requests.len(), 1);
    let trusted_system = trusted_requests[0].system.as_deref().unwrap();
    assert!(
        trusted_system.contains("trusted system prompt"),
        "{trusted_system}"
    );
    assert!(
        trusted_system.contains("shared agents rules"),
        "{trusted_system}"
    );
    let trusted_loaded = trusted.load_session().unwrap();
    let trusted_snapshot = latest_prompt_snapshot(&trusted_loaded).unwrap().unwrap();
    assert_eq!(trusted_snapshot.prompt, trusted_system);
    assert!(
        trusted_snapshot
            .sections
            .iter()
            .any(|section| section.id == "system" && section.body == "trusted system prompt")
    );

    let untrusted_requests = untrusted_provider.requests();
    assert_eq!(untrusted_requests.len(), 1);
    let untrusted_system = untrusted_requests[0].system.as_deref().unwrap();
    assert!(
        !untrusted_system.contains("trusted system prompt"),
        "{untrusted_system}"
    );
    assert!(
        untrusted_system.contains("shared agents rules"),
        "{untrusted_system}"
    );
    let untrusted_loaded = untrusted.load_session().unwrap();
    let untrusted_snapshot = latest_prompt_snapshot(&untrusted_loaded).unwrap().unwrap();
    assert_eq!(untrusted_snapshot.prompt, untrusted_system);
    assert!(
        !untrusted_snapshot
            .sections
            .iter()
            .any(|section| section.id == "system")
    );
}

#[tokio::test]
async fn max_turns_config_stops_tool_loop_with_max_turns_reason() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "rules").unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "read", json!({"path": "AGENTS.md"})),
        assistant_text("never requested"),
    ]));
    let mut config = test_config();
    config.max_turns = Some(1);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "go").await, AgentEndReason::MaxTurns);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        Path::new(&workspace).join("AGENTS.md").exists(),
        "read target exists"
    );
}

#[tokio::test]
async fn trusted_session_does_not_leak_trust_to_other_prompt_builds() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "workspace system override").unwrap();

    let provider = Arc::new(ScriptedProvider::new(Vec::<Vec<ModelEvent>>::new()));
    let mut config = test_config();
    config.trust_project = true;
    let _trusted = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    // Public fail-closed builders and untrusted hooks must not inherit project
    // trust from another session in the same process.
    let prompt = loom_coding_agent::prompt::build_system_prompt_sections(
        &workspace,
        &[],
        &ResourceSet::default(),
    );
    assert!(!prompt.render().contains("workspace system override"));

    let hook = loom_coding_agent::context_files::ContextPromptHook::new(
        &workspace,
        dir.path().join("config"),
    );
    let mut sections = base_sections();
    loom_core::Hook::on_system_prompt(&hook, &loom_core::ReadonlyContext::default(), &mut sections)
        .await
        .unwrap();
    assert!(
        !sections
            .iter()
            .any(|section| section.body.contains("workspace system override"))
    );
}

#[tokio::test]
async fn main_session_profile_suppresses_context_files_and_excluded_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "PROJECT_AGENTS_MARKER").unwrap();
    std::fs::write(workspace.join("SYSTEM.md"), "PROJECT_SYSTEM_MARKER").unwrap();
    std::fs::write(
        workspace.join("APPEND_SYSTEM.md"),
        "PROJECT_APPEND_SYSTEM_MARKER",
    )
    .unwrap();

    let mut config = loom_coding_agent::config::Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        trust_project: true,
        ..Default::default()
    };
    config.models.insert(
        "test-model".to_string(),
        loom_coding_agent::config::ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    let provider = std::sync::Arc::new(loom_testing::ScriptedProvider::new(vec![
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("ok 1"),
        )],
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("ok 2"),
        )],
    ]));
    let mut session = loom_coding_agent::session::CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    // Case 1: inject_context_files = Some(false) suppresses AGENTS.md while keeping SYSTEM.md.
    let mut no_ctx_profile = loom_subagent::SubagentDefinition::named("no_ctx");
    no_ctx_profile.inject_context_files = Some(false);
    session.apply_profile(&no_ctx_profile, false).unwrap();
    session
        .run_turn("turn 1", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let req1 = provider.requests()[0].system.clone().unwrap_or_default();
    assert!(
        !req1.contains("PROJECT_AGENTS_MARKER"),
        "inject_context_files=false must suppress AGENTS.md: {req1}"
    );
    assert!(
        req1.contains("PROJECT_SYSTEM_MARKER"),
        "SYSTEM.md should remain when exclude_default_components=false: {req1}"
    );

    // Case 2: exclude_default_components = true removes SYSTEM.md, APPEND_SYSTEM.md, role, guidelines, and AGENTS.md.
    let mut bare_profile = loom_subagent::SubagentDefinition::named("bare_profile");
    bare_profile.exclude_default_components = true;
    bare_profile.prompt = Some("CUSTOM_PROFILE_BODY".to_string());
    session.apply_profile(&bare_profile, false).unwrap();
    session
        .run_turn("turn 2", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let req2 = provider.requests()[1].system.clone().unwrap_or_default();
    assert!(
        req2.contains("CUSTOM_PROFILE_BODY"),
        "custom profile body must remain: {req2}"
    );
    for forbidden in [
        "PROJECT_AGENTS_MARKER",
        "PROJECT_SYSTEM_MARKER",
        "PROJECT_APPEND_SYSTEM_MARKER",
    ] {
        assert!(
            !req2.contains(forbidden),
            "exclude_default_components=true must remove {forbidden}: {req2}"
        );
    }
    assert!(
        !req2.contains("# Role") && !req2.contains("# Guidelines"),
        "exclude_default_components=true must not re-insert role/guidelines: {req2}"
    );
}
