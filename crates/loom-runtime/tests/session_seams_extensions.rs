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
use loom_resources::{ResourceFilterSet, ResourceSet};
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_testing::ScriptedProvider;

use extension_support::{RecordingAdapter, RecordingSource, TestExt, spec_with, write_file};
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

fn ext_with_provider(
    id: &str,
    provider: &Arc<LabeledProvider>,
    skill: Option<(&str, &str)>,
) -> Arc<TestExt> {
    let mut ext = TestExt::new(id).with_provider("openai", provider.clone());
    if let Some((name, body)) = skill {
        ext = ext.with_skill(name, "desc", body);
    }
    Arc::new(ext)
}

#[test]
fn hooks_and_policy_extend_package_dirs_capabilities_and_resource_merging() {
    let env = TestEnv::new();
    let hook_dir = env.dir.path().join("hook-pkg");
    let policy_dir = env.dir.path().join("policy-pkg");
    write_package(&hook_dir, "hook-pkg", "hook-skill");
    write_package(&policy_dir, "policy-pkg", "policy-pkg-skill");

    let ext = Arc::new(
        TestExt::new("fake-ext")
            .with_skill("keep-skill", "desc", "body")
            .with_skill("drop-skill", "desc", "body")
            .with_skill("policy-drop-skill", "desc", "body"),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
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
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        hooks,
    )
    .unwrap();

    let contexts = source.contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(
        contexts[0].package_dirs,
        vec![hook_dir.clone(), policy_dir.clone()]
    );
    assert!(contexts[0].host_capabilities.supports("tool:host-custom"));
    for skill in ["hook-skill", "policy-pkg-skill", "keep-skill"] {
        assert!(
            session.resources().skill(skill).is_some(),
            "missing {skill}"
        );
    }
    for skill in ["drop-skill", "policy-drop-skill"] {
        assert!(session.resources().skill(skill).is_none(), "kept {skill}");
    }

    let extra_dir = env.dir.path().join("extra-pkg");
    write_package(&extra_dir, "extra-pkg", "extra-skill");
    policy.set_package_dirs(vec![
        policy_dir.clone(),
        hook_dir.clone(),
        extra_dir.clone(),
    ]);
    assert!(session.reload_extensions());
    let reload_ctx = source.contexts().last().cloned().unwrap();
    assert_eq!(
        reload_ctx.package_dirs,
        vec![hook_dir, policy_dir, extra_dir]
    );
    assert!(reload_ctx.host_capabilities.supports("tool:host-custom"));
    assert!(session.resources().skill("extra-skill").is_some());
    session.shutdown();
}

#[test]
fn load_policy_preview_validates_before_swap_and_retries_changed_fingerprints() {
    let env = TestEnv::new();
    let ext1 = Arc::new(TestExt::new("fake-ext").with_skill("ext-skill", "v1", "Version one."));
    let preview =
        Arc::new(TestExt::new("preview-ext").with_skill("preview-skill", "pv", "Preview."));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext1]));
    adapter.set_preview_extensions(Some(vec![preview]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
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
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        hooks,
    )
    .unwrap();
    // Initial `CompositeExtensionHost::load` loads once without redundant preview.
    let initial_loads = adapter.load_calls();
    assert_eq!(adapter.preview_calls(), 0);
    assert!(policy.previews().is_empty());
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version one."
    );

    let ext2 = Arc::new(TestExt::new("fake-ext").with_skill("ext-skill", "v2", "Version two."));
    adapter.set_extensions(vec![ext2]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(11));
    let error = session.try_reload_extensions().unwrap_err();
    assert!(error.to_string().contains("preview rejected"), "{error}");
    assert_eq!(adapter.preview_calls(), 0);
    assert_eq!(adapter.load_calls(), initial_loads + 1);
    assert_eq!(policy.previews(), vec![(1, 0)]);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version one."
    );

    policy.set_preview_error(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(adapter.preview_calls(), 0);
    assert_eq!(adapter.load_calls(), initial_loads + 2);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version two."
    );
    assert_eq!(policy.reload_events().last().unwrap(), "on_reloaded:true");

    let load_calls = adapter.load_calls();
    let events = policy.reload_events().len();
    assert!(!session.try_reload_extensions().unwrap());
    assert_eq!(adapter.preview_calls(), 0);
    assert_eq!(adapter.load_calls(), load_calls);
    assert_eq!(policy.reload_events().len(), events);

    let ext3 = Arc::new(TestExt::new("fake-ext").with_skill("ext-skill", "v3", "Version three."));
    adapter.set_extensions(vec![ext3]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(adapter.preview_calls(), 0);
    assert_eq!(adapter.load_calls(), load_calls + 1);
    assert_eq!(policy.previews().len(), 3);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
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
    let adapter = Arc::new(RecordingAdapter::new(vec![ext_with_provider(
        "fake-ext", &provider1, None,
    )]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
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
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        hooks,
    )
    .unwrap();

    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 1);

    adapter.set_extensions(vec![ext_with_provider("fake-ext", &provider2, None)]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(6));
    policy.set_reselect(false);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);

    adapter.set_extensions(vec![ext_with_provider("fake-ext", &provider3, None)]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(7));
    policy.set_reselect(true);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(run_turn_text(&mut session).await, "three");
    assert_eq!(provider3.requests(), 1);
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);
    session.shutdown();

    let override_provider = LabeledProvider::new("override");
    let adapter = Arc::new(RecordingAdapter::new(vec![ext_with_provider(
        "fake-ext", &provider1, None,
    )]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let policy = Arc::new(RecordingLoadPolicy::new());
    policy.set_fingerprint(Some(5));
    policy.set_reselect(true);
    let hooks = RuntimeHooks::new().with_extension_load_policy(policy.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(override_provider.clone()),
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        hooks,
    )
    .unwrap();
    adapter.set_extensions(vec![ext_with_provider("fake-ext", &provider3, None)]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(6));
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
    let adapter = Arc::new(RecordingAdapter::new(vec![ext_with_provider(
        "fake-ext",
        &provider1,
        Some(("ext-skill", "Version one.")),
    )]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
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
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        hooks,
    )
    .unwrap();
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version one."
    );
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 1);

    let load_calls = adapter.load_calls();
    hook.clear_views();
    hook.set_reject(Some("reload rejected"));
    adapter.set_extensions(vec![ext_with_provider(
        "fake-ext",
        &provider2,
        Some(("ext-skill", "Version two.")),
    )]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(2));
    let error = session.try_reload_extensions().unwrap_err();
    assert!(error.to_string().contains("reload rejected"), "{error}");
    assert_eq!(adapter.preview_calls(), 0);
    assert!(adapter.load_calls() > load_calls);
    assert_eq!(hook.before_views().len(), 1);
    assert!(hook.after_views().is_empty());
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version one."
    );
    assert_eq!(run_turn_text(&mut session).await, "one");
    assert_eq!(provider1.requests(), 2);
    assert_eq!(provider2.requests(), 0);

    let after_reject = adapter.load_calls();
    hook.set_reject(None);
    hook.clear_views();
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(adapter.preview_calls(), 0);
    assert!(adapter.load_calls() > after_reject);
    assert_eq!(hook.before_views().len(), 1);
    assert_eq!(hook.after_views().len(), 1);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version two."
    );
    assert_eq!(run_turn_text(&mut session).await, "two");
    assert_eq!(provider2.requests(), 1);
    assert_eq!(provider1.requests(), 2);

    adapter.set_extensions(vec![ext_with_provider(
        "fake-ext",
        &provider2,
        Some(("ext-skill", "Version three.")),
    )]);
    source.set_specs(adapter.specs());
    policy.set_fingerprint(Some(3));
    policy.set_reloaded_error(Some("post reload rejected"));
    hook.clear_views();
    let error = session.try_reload_extensions().unwrap_err();
    assert!(
        error.to_string().contains("post reload rejected"),
        "{error}"
    );
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version two."
    );
    assert!(hook.before_views().is_empty());
    policy.set_reloaded_error(None);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version three."
    );
    assert_eq!(run_turn_text(&mut session).await, "two");
    assert_eq!(provider2.requests(), 2);
    session.shutdown();
}
