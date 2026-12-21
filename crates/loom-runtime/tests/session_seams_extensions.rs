mod extension_support;
mod seam_support;
mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use loom_core::{
    AgentEndReason, CancellationToken, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream,
};
use loom_ext::{ExtensionSnapshot, RegisteredSkill};
use loom_resources::{ResourceFilterSet, ResourceSet};
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_testing::ScriptedProvider;

use extension_support::{RecordingFactory, snapshot_with_extension, write_file};
use seam_support::{RecordingLoadPolicy, RecordingRebuildHook, shared_log};
use session_support::{TestEnv, bypass_config};

fn optioned(env: &TestEnv) -> SessionOptions {
    env.options().with_config_dir(env.config_dir.clone())
}

fn write_package(dir: &std::path::Path, name: &str, skill: &str) {
    write_file(
        &dir.join("manifest.toml"),
        &format!("name = \"{name}\"\nversion = \"1.0.0\"\nskills = [\"skills/{skill}.md\"]\n"),
    );
    write_file(&dir.join("main.lua"), "-- package\n");
    write_file(
        &dir.join(format!("skills/{skill}.md")),
        &format!("---\nname: {skill}\ndescription: {skill} description\n---\n{skill} body.\n"),
    );
}

fn text_provider() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(Vec::new()))
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

async fn run_turn_text(session: &mut RuntimeSession) -> String {
    let mut assistant = String::new();
    let reason = session
        .run_turn("probe", CancellationToken::new(), &mut |event| {
            if let loom_core::AgentEvent::MessageEnd { message } = event
                && message.role == loom_core::Role::Assistant
            {
                assistant = assistant_text(message);
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assistant
}

struct LabeledProvider {
    label: String,
    requests: AtomicUsize,
}

impl LabeledProvider {
    fn new(label: &str) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            requests: AtomicUsize::new(0),
        })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl ModelProvider for LabeledProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let label = self.label.clone();
        futures::stream::once(async move { ModelEvent::Message(Message::assistant_text(label)) })
            .boxed()
    }
}

fn snapshot_with_provider(
    id: &str,
    generation: u64,
    provider: &Arc<LabeledProvider>,
    skill: Option<(&str, &str)>,
) -> Arc<ExtensionSnapshot> {
    snapshot_with_extension(id, generation, |api| {
        api.register_provider(provider.clone()).unwrap();
        if let Some((name, body)) = skill {
            api.register_skill(RegisteredSkill::new(name, "desc", body))
                .unwrap();
        }
    })
}

#[test]
fn hooks_and_policy_extend_package_dirs_capabilities_and_resource_merging() {
    let env = TestEnv::new();
    let hook_dir = env.dir.path().join("hook-pkg");
    let policy_dir = env.dir.path().join("policy-pkg");
    write_package(&hook_dir, "hook-pkg", "hook-skill");
    write_package(&policy_dir, "policy-pkg", "policy-pkg-skill");

    let snapshot = snapshot_with_extension("fake-ext", 1, |api| {
        for skill in ["keep-skill", "drop-skill", "policy-drop-skill"] {
            api.register_skill(RegisteredSkill::new(skill, "desc", "body"))
                .unwrap();
        }
    });
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let policy = Arc::new(RecordingLoadPolicy::new().with_package_dirs(vec![
        policy_dir.clone(),
        hook_dir.clone(),
        policy_dir.clone(),
    ]));
    let filters = ResourceFilterSet::parse(["!drop-skill"]).unwrap();
    let hooks = RuntimeHooks::new()
        .with_capability_tool("host-custom")
        .with_package_dir(hook_dir.clone())
        .with_resource_filters(filters)
        .with_resource_policy(Arc::new(|resources: &mut ResourceSet| {
            resources
                .skills
                .retain(|skill| skill.name != "policy-drop-skill");
        }))
        .with_extension_load_policy(policy.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(text_provider()),
        optioned(&env).with_extension_host_factory(factory.clone()),
        hooks,
    )
    .unwrap();

    let captured = factory.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].package_dirs,
        vec![hook_dir.clone(), policy_dir.clone()]
    );
    assert!(captured[0].host_capabilities.supports("tool:host-custom"));
    for skill in ["hook-skill", "policy-pkg-skill", "keep-skill"] {
        assert!(
            session.resources().skill(skill).is_some(),
            "missing {skill}"
        );
    }
    for skill in ["drop-skill", "policy-drop-skill"] {
        assert!(session.resources().skill(skill).is_none(), "kept {skill}");
    }

    let host = factory.hosts()[0].clone();
    let extra_dir = env.dir.path().join("extra-pkg");
    write_package(&extra_dir, "extra-pkg", "extra-skill");
    policy.set_package_dirs(vec![
        policy_dir.clone(),
        hook_dir.clone(),
        extra_dir.clone(),
    ]);
    host.mark_changed();
    assert!(session.reload_extensions());
    assert_eq!(
        host.reload_package_dirs().last().unwrap(),
        &vec![hook_dir, policy_dir, extra_dir]
    );
    let capabilities = host.reload_capabilities();
    assert!(
        capabilities
            .last()
            .unwrap()
            .as_ref()
            .unwrap()
            .supports("tool:host-custom")
    );
    assert!(session.resources().skill("extra-skill").is_some());
    session.shutdown();
}

#[test]
fn load_policy_preview_validates_before_swap_and_retries_changed_fingerprints() {
    let env = TestEnv::new();
    let snapshot1 = snapshot_with_extension("fake-ext", 1, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v1", "Version one."))
            .unwrap();
    });
    let preview = snapshot_with_extension("preview-ext", 7, |api| {
        api.register_skill(RegisteredSkill::new("preview-skill", "pv", "Preview."))
            .unwrap();
    });
    let factory = Arc::new(RecordingFactory::new(snapshot1).with_preview(preview));
    let policy = Arc::new(RecordingLoadPolicy::new());
    policy.set_fingerprint(Some(10));
    policy.set_preview_error(Some("preview rejected"));
    let hooks = RuntimeHooks::new().with_extension_load_policy(policy.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(text_provider()),
        optioned(&env).with_extension_host_factory(factory.clone()),
        hooks,
    )
    .unwrap();
    assert_eq!(factory.preview_calls(), 0);
    assert!(policy.previews().is_empty());
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version one."
    );
    let host = factory.hosts()[0].clone();

    assert!(!session.try_reload_extensions().unwrap());
    assert_eq!(factory.preview_calls(), 0);
    assert!(policy.previews().is_empty());
    assert!(policy.reload_events().is_empty());

    let snapshot2 = snapshot_with_extension("fake-ext", 2, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v2", "Version two."))
            .unwrap();
    });
    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    policy.set_fingerprint(Some(11));
    let host_log_len = host.log().len();
    let error = session.try_reload_extensions().unwrap_err();
    assert!(error.to_string().contains("preview rejected"), "{error}");
    assert_eq!(factory.preview_calls(), 1);
    assert_eq!(policy.previews(), vec![(7, 1)]);
    let preview_request = &factory.preview_requests()[0];
    assert_eq!(preview_request.session_id, session.session_id());
    assert!(!preview_request.has_entry_sink);
    assert!(!preview_request.has_ui_descriptor_sink);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version one."
    );
    assert_eq!(host.log().len(), host_log_len);

    policy.set_preview_error(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(factory.preview_calls(), 2);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version two."
    );
    assert_eq!(policy.reload_events().last().unwrap(), "on_reloaded:true");

    let preview_calls = factory.preview_calls();
    let events = policy.reload_events().len();
    assert!(!session.try_reload_extensions().unwrap());
    assert_eq!(factory.preview_calls(), preview_calls);
    assert_eq!(policy.reload_events().len(), events);

    let snapshot3 = snapshot_with_extension("fake-ext", 3, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v3", "Version three."))
            .unwrap();
    });
    host.set_next_snapshot(snapshot3);
    host.mark_changed();
    policy.set_fingerprint(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(factory.preview_calls(), preview_calls + 1);
    assert_eq!(policy.previews().len(), 3);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version three."
    );
    session.shutdown();
}

#[tokio::test]
async fn on_reloaded_reselects_extension_provider_and_override_suppresses_it() {
    let env = TestEnv::new();
    let provider1 = LabeledProvider::new("one");
    let provider2 = LabeledProvider::new("two");
    let provider3 = LabeledProvider::new("three");
    let snapshot1 = snapshot_with_provider("fake-ext", 1, &provider1, None);
    let snapshot2 = snapshot_with_provider("fake-ext", 2, &provider2, None);
    let snapshot3 = snapshot_with_provider("fake-ext", 3, &provider3, None);
    let factory = Arc::new(RecordingFactory::new(snapshot1.clone()));
    let policy = Arc::new(RecordingLoadPolicy::new());
    policy.set_fingerprint(Some(5));
    let hooks = RuntimeHooks::new().with_extension_load_policy(policy.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        optioned(&env).with_extension_host_factory(factory.clone()),
        hooks,
    )
    .unwrap();
    let host = factory.hosts()[0].clone();

    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 1);

    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    policy.set_reselect(false);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);

    host.set_next_snapshot(snapshot3);
    host.mark_changed();
    policy.set_reselect(true);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(run_turn_text(&mut session).await, "three");
    assert_eq!(provider3.requests(), 1);
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);
    session.shutdown();

    let override_provider = LabeledProvider::new("override");
    let snapshot4 = snapshot_with_provider("fake-ext", 4, &provider3, None);
    let factory = Arc::new(RecordingFactory::new(snapshot1.clone()));
    let policy = Arc::new(RecordingLoadPolicy::new());
    policy.set_fingerprint(Some(5));
    policy.set_reselect(true);
    let hooks = RuntimeHooks::new().with_extension_load_policy(policy);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(override_provider.clone()),
        optioned(&env).with_extension_host_factory(factory.clone()),
        hooks,
    )
    .unwrap();
    let host = factory.hosts()[0].clone();
    host.set_next_snapshot(snapshot4);
    host.mark_changed();
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(run_turn_text(&mut session).await, "override");
    assert_eq!(override_provider.requests(), 1);
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider3.requests(), 1);
    session.shutdown();
}

#[tokio::test]
async fn reload_rebuild_rejection_rolls_back_resources_and_provider_then_retries() {
    let env = TestEnv::new();
    let provider1 = LabeledProvider::new("one");
    let provider2 = LabeledProvider::new("two");
    let snapshot1 = snapshot_with_provider(
        "fake-ext",
        1,
        &provider1,
        Some(("ext-skill", "Version one.")),
    );
    let snapshot2 = snapshot_with_provider(
        "fake-ext",
        2,
        &provider2,
        Some(("ext-skill", "Version two.")),
    );
    let factory = Arc::new(RecordingFactory::new(snapshot1));
    let policy = Arc::new(RecordingLoadPolicy::new());
    policy.set_fingerprint(Some(1));
    policy.set_reselect(true);
    let hook = Arc::new(RecordingRebuildHook::new("guard", shared_log()));
    let hooks = RuntimeHooks::new()
        .with_extension_load_policy(policy.clone())
        .with_rebuild_hook(hook.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        optioned(&env).with_extension_host_factory(factory.clone()),
        hooks,
    )
    .unwrap();
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version one."
    );
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 1);
    let host = factory.hosts()[0].clone();

    let preview_calls = factory.preview_calls();
    hook.clear_views();
    hook.set_reject(Some("reload rejected"));
    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    policy.set_fingerprint(Some(2));
    let error = session.try_reload_extensions().unwrap_err();
    assert!(error.to_string().contains("reload rejected"), "{error}");
    assert_eq!(factory.preview_calls(), preview_calls + 1);
    assert_eq!(hook.before_views().len(), 1);
    assert!(hook.after_views().is_empty());
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version one."
    );
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);

    hook.set_reject(None);
    hook.clear_views();
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(factory.preview_calls(), preview_calls + 2);
    assert_eq!(hook.before_views().len(), 1);
    assert_eq!(hook.after_views().len(), 1);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version two."
    );
    assert_eq!(run_turn_text(&mut session).await, "two");
    assert_eq!(provider2.requests(), 1);
    assert_eq!(provider1.requests(), 2);

    let snapshot3 = snapshot_with_provider(
        "fake-ext",
        3,
        &provider2,
        Some(("ext-skill", "Version three.")),
    );
    host.set_next_snapshot(snapshot3);
    host.mark_changed();
    policy.set_fingerprint(Some(3));
    policy.set_reloaded_error(Some("post reload rejected"));
    hook.clear_views();
    let error = session.try_reload_extensions().unwrap_err();
    assert!(
        error.to_string().contains("post reload rejected"),
        "{error}"
    );
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version two."
    );
    assert!(hook.before_views().is_empty());
    policy.set_reloaded_error(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version three."
    );
    assert_eq!(run_turn_text(&mut session).await, "two");
    assert_eq!(provider2.requests(), 2);
    session.shutdown();
}
