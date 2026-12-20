mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::{AgentEndReason, ModelEvent, PromptSection};
use loom_runtime::{
    ContextFileEntry, ContextFilePolicy, PromptParts, RuntimeHooks, SimplePlanState,
};
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

fn write(path: &std::path::Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn prompt_assembler_rebuilds_with_context_trust_and_plan_state() {
    let env = TestEnv::new();
    write(&env.workspace.join("CTX.md"), "workspace secret");
    write(&env.config_dir.join("CTX.md"), "user context body");
    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("ctx", "Context", "CTX.md").require_trust(true)
    ]);

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let plan = SimplePlanState::shared();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_assembler = calls.clone();
    let hooks = RuntimeHooks::new()
        .with_context_files(policy.clone())
        .with_plan_state(plan.clone())
        .with_prompt_assembler(move |context| {
            calls_for_assembler.fetch_add(1, Ordering::SeqCst);
            let mut parts =
                PromptParts::new().with_role(PromptSection::new("role", "Role", "host role"));
            parts.push_context(PromptSection::new(
                "assembled",
                "Assembled",
                format!("plan:{}", if context.plan_active { "on" } else { "off" }),
            ));
            parts.push_instruction(PromptSection::new(
                "tools",
                "Tools",
                format!("tool-count:{}", context.tools.len()),
            ));
            parts
        });
    let config = bypass_config("gpt-4o-mini");
    let mut session = env.start(config.clone(), "gpt-4o-mini", Some(provider), hooks);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let rendered = session.system_prompt().render();
    assert!(rendered.contains("host role"));
    assert!(rendered.contains("plan:off"));
    assert!(rendered.contains("user context body"));
    assert!(!rendered.contains("workspace secret"));
    assert!(session.latest_prompt_snapshot().unwrap().is_some());

    // Running a turn keeps the user-file context in the request.
    let provider_requests = session.provider();
    assert_eq!(provider_requests.name(), "scripted");
    let reason = session
        .run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    session.set_plan_mode(true).unwrap();
    assert!(session.is_plan_mode());
    assert!(session.status().unwrap().plan_mode);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(session.system_prompt().render().contains("plan:on"));
    assert!(
        session
            .system_prompt()
            .render()
            .contains("user context body")
    );
    session.set_plan_mode(false).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Trusted projects prefer the workspace file over the user fallback.
    let mut trusted = config;
    trusted.trust_project = true;
    let hooks = RuntimeHooks::new().with_context_files(policy);
    let trusted_provider = Arc::new(ScriptedProvider::new(vec![]));
    let trusted_session = env.start(trusted, "gpt-4o-mini", Some(trusted_provider), hooks);
    let prompt = trusted_session.system_prompt().render();
    assert!(prompt.contains("workspace secret"));
    assert!(!prompt.contains("user context body"));
}

#[tokio::test]
async fn prompt_request_contains_captured_system_prompt_and_tools() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "captured prompt",
        )))
        .with_tool(Arc::new(session_support::TestTool::new("echo")));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );
    session
        .run_turn("hi", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let request = &provider.requests()[0];
    let system = request.system.as_deref().unwrap();
    assert!(system.contains("captured prompt"), "{system}");
    assert_eq!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["echo"]
    );
    let snapshot = session.latest_prompt_snapshot().unwrap().unwrap();
    assert_eq!(snapshot.prompt, system);
    assert_eq!(snapshot.tools, vec!["echo".to_string()]);
}
