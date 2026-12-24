use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ErrorKind, LoomError};
use loom_resources::{
    DiscoveredResources, EXTENSION_VIRTUAL_PATH, PromptContribution, PromptTemplate,
    ResourceDiscoveryContext, ResourceDiscoveryHook, ResourceError, ResourceFilterSet, ResourceSet,
    ResourceSource, Skill, SkillContribution, Theme, ThemeContribution, apply_discovery_hooks,
};
use serde_json::json;

struct TestHook {
    result: Result<DiscoveredResources, String>,
    seen_trusted: Arc<AtomicBool>,
    seen_rules: Arc<AtomicUsize>,
    seen_context: Arc<Mutex<Option<ResourceDiscoveryContext>>>,
}

impl TestHook {
    fn new(result: Result<DiscoveredResources, String>) -> Self {
        Self {
            result,
            seen_trusted: Arc::new(AtomicBool::new(false)),
            seen_rules: Arc::new(AtomicUsize::new(0)),
            seen_context: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl ResourceDiscoveryHook for TestHook {
    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        self.seen_trusted
            .store(context.project_trusted, Ordering::SeqCst);
        self.seen_rules
            .store(filter.rules().len(), Ordering::SeqCst);
        *self.seen_context.lock().unwrap() = Some(context.clone());
        match &self.result {
            Ok(resources) => Ok(resources.clone()),
            Err(message) => Err(LoomError::new(ErrorKind::Config, message.clone())),
        }
    }
}

fn context(trusted: bool) -> ResourceDiscoveryContext {
    ResourceDiscoveryContext {
        workspace: PathBuf::from("/workspace"),
        config_dir: PathBuf::from("/config"),
        project_trusted: trusted,
    }
}

fn skill(name: &str, body: &str, source: ResourceSource) -> Skill {
    Skill {
        name: name.to_string(),
        description: format!("{name} desc"),
        body: body.to_string(),
        source,
        path: PathBuf::from(format!("/virtual/{name}/SKILL.md")),
        disable_model_invocation: false,
        allowed_tools: None,
    }
}

fn skills(names: &[&str]) -> Vec<SkillContribution> {
    names
        .iter()
        .map(|name| SkillContribution {
            name: name.to_string(),
            description: format!("{name} desc"),
            body: format!("{name} body"),
            disable_model_invocation: false,
            allowed_tools: None,
        })
        .collect()
}

#[test]
fn hooks_run_in_order_and_later_contributions_override() {
    let base = ResourceSet {
        skills: vec![
            skill("same", "base", ResourceSource::User),
            skill("base-only", "base only", ResourceSource::User),
        ],
        templates: vec![PromptTemplate {
            name: "same".to_string(),
            description: None,
            body: "base".to_string(),
            source: ResourceSource::Project,
            path: PathBuf::from("/virtual/same.md"),
        }],
        themes: vec![Theme {
            name: "same".to_string(),
            description: None,
            data: json!({"from": "base"}),
            source: ResourceSource::User,
            path: PathBuf::from("/virtual/same.json"),
        }],
        errors: Vec::new(),
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    };
    let hook1 = Arc::new(TestHook::new(Ok(DiscoveredResources {
        skills: vec![
            SkillContribution {
                name: "same".to_string(),
                description: "h1".to_string(),
                body: "one".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
            SkillContribution {
                name: "hook-one".to_string(),
                description: "one".to_string(),
                body: "one".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
        ],
        templates: vec![PromptContribution {
            name: "same".to_string(),
            description: Some("h1".to_string()),
            body: "one".to_string(),
        }],
        themes: vec![ThemeContribution {
            name: "same".to_string(),
            description: Some("h1".to_string()),
            data: json!({"from": "hook1"}),
        }],
    })));
    let hook2 = Arc::new(TestHook::new(Ok(DiscoveredResources {
        skills: vec![
            SkillContribution {
                name: "same".to_string(),
                description: "h2".to_string(),
                body: "two".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
            SkillContribution {
                name: "hook-two".to_string(),
                description: "two".to_string(),
                body: "two".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
        ],
        templates: vec![PromptContribution {
            name: "same".to_string(),
            description: Some("h2".to_string()),
            body: "two".to_string(),
        }],
        themes: vec![ThemeContribution {
            name: "same".to_string(),
            description: Some("h2".to_string()),
            data: json!({"from": "hook2"}),
        }],
    })));
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> = vec![hook1.clone(), hook2.clone()];
    let filter = ResourceFilterSet::parse(["!skills/missing"]).unwrap();
    let result = block_on(apply_discovery_hooks(base, &hooks, &context(true), &filter));

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let skill_names: Vec<&str> = result.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        skill_names,
        vec!["base-only", "hook-one", "hook-two", "same"]
    );
    let same_skill = result.skill("same").unwrap();
    assert_eq!(same_skill.body, "two");
    assert_eq!(same_skill.description, "h2");
    assert_eq!(same_skill.source, ResourceSource::Extension);
    assert_eq!(same_skill.path, PathBuf::from(EXTENSION_VIRTUAL_PATH));
    assert_eq!(
        result.skill("base-only").unwrap().source,
        ResourceSource::User
    );
    assert_eq!(result.skill("hook-one").unwrap().body, "one");

    assert_eq!(result.templates.len(), 1);
    let same_template = result.template("same").unwrap();
    assert_eq!(same_template.body, "two");
    assert_eq!(same_template.description.as_deref(), Some("h2"));
    assert_eq!(same_template.source, ResourceSource::Extension);
    assert_eq!(same_template.path, PathBuf::from(EXTENSION_VIRTUAL_PATH));

    assert_eq!(result.themes.len(), 1);
    let same_theme = result.theme("same").unwrap();
    assert_eq!(same_theme.data, json!({"from": "hook2"}));
    assert_eq!(same_theme.description.as_deref(), Some("h2"));
    assert_eq!(same_theme.source, ResourceSource::Extension);
    assert_eq!(same_theme.path, PathBuf::from(EXTENSION_VIRTUAL_PATH));

    assert!(hook1.seen_trusted.load(Ordering::SeqCst));
    assert_eq!(hook1.seen_rules.load(Ordering::SeqCst), 1);
    assert_eq!(hook2.seen_rules.load(Ordering::SeqCst), 1);
    assert_eq!(
        hook2.seen_context.lock().unwrap().clone(),
        Some(context(true))
    );
}

#[test]
fn hook_errors_and_invalid_contributions_fail_closed_and_continue() {
    let base = ResourceSet {
        skills: vec![skill("base", "base", ResourceSource::User)],
        errors: vec![ResourceError::new("/base", "base error")],
        ..ResourceSet::default()
    };
    let failing = Arc::new(TestHook::new(Err("boom".to_string())));
    let mixed = Arc::new(TestHook::new(Ok(DiscoveredResources {
        skills: vec![
            SkillContribution {
                name: "ok-skill".to_string(),
                description: "ok".to_string(),
                body: "ok".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
            SkillContribution {
                name: "bad skill".to_string(),
                description: "ok".to_string(),
                body: "ok".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
            SkillContribution {
                name: "empty-desc".to_string(),
                description: "   ".to_string(),
                body: "ok".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            },
        ],
        templates: vec![
            PromptContribution {
                name: "ok-prompt".to_string(),
                description: None,
                body: "body".to_string(),
            },
            PromptContribution {
                name: "bad/name".to_string(),
                description: None,
                body: "body".to_string(),
            },
        ],
        themes: vec![
            ThemeContribution {
                name: "ok-theme".to_string(),
                description: None,
                data: json!({"x": 1}),
            },
            ThemeContribution {
                name: "bad theme".to_string(),
                description: None,
                data: json!({"x": 1}),
            },
            ThemeContribution {
                name: "array-theme".to_string(),
                description: None,
                data: json!([1, 2]),
            },
            ThemeContribution {
                name: "empty-theme".to_string(),
                description: None,
                data: json!({}),
            },
        ],
    })));
    let after = Arc::new(TestHook::new(Ok(DiscoveredResources {
        skills: skills(&["after-error"]),
        ..DiscoveredResources::default()
    })));
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> = vec![failing, mixed, after];
    let ctx = context(false);
    let result = block_on(apply_discovery_hooks(
        base,
        &hooks,
        &ctx,
        &ResourceFilterSet::default(),
    ));

    assert_eq!(
        result
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["after-error", "base", "ok-skill"]
    );
    assert_eq!(
        result
            .templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ok-prompt"]
    );
    assert_eq!(
        result
            .themes
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ok-theme"]
    );

    assert_eq!(result.errors.len(), 8, "{:?}", result.errors);
    assert_eq!(result.errors[0].path, PathBuf::from("/base"));
    let hook_error = &result.errors[1];
    assert_eq!(hook_error.path, ctx.workspace);
    assert!(
        hook_error
            .message
            .contains("resource discovery hook failed: boom")
    );
    let invalid: Vec<&ResourceError> = result.errors.iter().skip(2).collect();
    assert_eq!(invalid.len(), 6);
    assert!(
        invalid[0]
            .message
            .contains("invalid skill contribution `bad skill`")
    );
    assert!(
        invalid[1]
            .message
            .contains("invalid skill contribution `empty-desc`")
    );
    assert!(
        invalid[2]
            .message
            .contains("invalid prompt contribution `bad/name`")
    );
    assert!(
        invalid[3]
            .message
            .contains("invalid theme contribution `bad theme`")
    );
    assert!(
        invalid[4]
            .message
            .contains("invalid theme contribution `array-theme`")
    );
    assert!(
        invalid[5]
            .message
            .contains("invalid theme contribution `empty-theme`")
    );
    assert!(invalid[5].message.contains("must not be empty"));

    // The failing hook did not stop later hooks from running.
    assert_eq!(
        result.skill("after-error").map(|s| s.source),
        Some(ResourceSource::Extension)
    );
}

#[test]
fn filter_applies_to_base_and_extension_contributions_by_source_scope() {
    let base = ResourceSet {
        skills: vec![
            skill("user-keep", "u", ResourceSource::User),
            skill("user-drop", "u", ResourceSource::User),
            skill("proj-keep", "p", ResourceSource::Project),
        ],
        templates: vec![
            PromptTemplate {
                name: "proj-drop-prompt".to_string(),
                description: None,
                body: "drop".to_string(),
                source: ResourceSource::Project,
                path: PathBuf::from("/p/drop.md"),
            },
            PromptTemplate {
                name: "proj-keep-prompt".to_string(),
                description: None,
                body: "keep".to_string(),
                source: ResourceSource::Project,
                path: PathBuf::from("/p/keep.md"),
            },
        ],
        themes: vec![Theme {
            name: "user-theme".to_string(),
            description: None,
            data: json!({"x": 1}),
            source: ResourceSource::User,
            path: PathBuf::from("/u/theme.json"),
        }],
        errors: vec![ResourceError::new("/base", "kept")],
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    };
    let hook = Arc::new(TestHook::new(Ok(DiscoveredResources {
        skills: skills(&["ext-keep", "ext-drop"]),
        templates: vec![
            PromptContribution {
                name: "ext-prompt".to_string(),
                description: None,
                body: "ext".to_string(),
            },
            PromptContribution {
                name: "drop-ext-prompt".to_string(),
                description: None,
                body: "drop".to_string(),
            },
        ],
        themes: vec![
            ThemeContribution {
                name: "ext-theme".to_string(),
                description: None,
                data: json!({"x": 1}),
            },
            ThemeContribution {
                name: "ext-drop-theme".to_string(),
                description: None,
                data: json!({"x": 1}),
            },
        ],
    })));
    let filter = ResourceFilterSet::parse([
        "!skills/user-drop",
        "-project:prompts/proj-drop*",
        "+extension:skills/ext-keep*",
        "+extension:prompts/ext-*",
        "+extension:themes/ext-theme",
    ])
    .unwrap();
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> = vec![hook.clone()];
    let result = block_on(apply_discovery_hooks(base, &hooks, &context(true), &filter));

    assert_eq!(
        result
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ext-keep", "proj-keep", "user-keep"]
    );
    assert_eq!(
        result
            .templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ext-prompt", "proj-keep-prompt"]
    );
    assert_eq!(
        result
            .themes
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ext-theme", "user-theme"]
    );
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].message, "kept");
    assert_eq!(hook.seen_rules.load(Ordering::SeqCst), 5);
}
