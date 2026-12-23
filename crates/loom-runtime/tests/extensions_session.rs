use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, ExtensionContribution, ExtensionContributionSet,
    ExtensionOrigin, ResourceContribution, ResourceKind,
};
use loom_resources::{
    DiscoveredResources, PromptContribution, PromptTemplate, ResourceDiscoveryContext,
    ResourceFilterSet, ResourceSet, ResourceSource, Skill, SkillContribution,
};
use loom_runtime::extensions::{
    ResourceMergeOptions, merge_resource_sets, merge_resources, merge_resources_blocking,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_skill(name: &str, body: &str, source: ResourceSource) -> Skill {
    Skill {
        name: name.to_string(),
        description: format!("{name} description"),
        body: body.to_string(),
        source,
        path: PathBuf::from(format!("/tmp/{name}.md")),
        disable_model_invocation: false,
        allowed_tools: None,
    }
}

fn skill_resource(name: &str, body: &str) -> ResourceContribution {
    ResourceContribution {
        kind: ResourceKind::Skill,
        name: name.to_string(),
        path: None,
        content: Some(body.to_string()),
        metadata: json!({ "description": format!("{name} desc") }),
    }
}

fn template_resource(name: &str, body: &str) -> ResourceContribution {
    ResourceContribution {
        kind: ResourceKind::Prompt,
        name: name.to_string(),
        path: None,
        content: Some(body.to_string()),
        metadata: json!({ "description": format!("{name} desc") }),
    }
}

struct CountingDiscoveryHook {
    calls: AtomicUsize,
}

#[async_trait]
impl AbiResourceDiscoveryHook for CountingDiscoveryHook {
    async fn discover(
        &self,
        _context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let discovered = DiscoveredResources {
            skills: vec![SkillContribution {
                name: "hook-skill".to_string(),
                description: "from hook".to_string(),
                body: "hook body".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            }],
            templates: vec![PromptContribution {
                name: "hook-tpl".to_string(),
                description: Some("hook template".to_string()),
                body: "tpl $1".to_string(),
            }],
            themes: Vec::new(),
        };
        Ok(serde_json::to_value(discovered).unwrap())
    }
}

#[test]
fn session_merges_resources_synchronously_without_host() {
    let mut base = ResourceSet::default();
    base.skills
        .push(test_skill("base", "base-body", ResourceSource::User));
    base.skills
        .push(test_skill("drop", "drop-body", ResourceSource::User));
    let mut package = ResourceSet::default();
    package
        .skills
        .push(test_skill("pkg", "pkg-body", ResourceSource::Extension));
    let options = ResourceMergeOptions::new(base)
        .with_package_resources(package)
        .with_filters(ResourceFilterSet::parse(["!drop"]).unwrap())
        .with_policy(|resources| {
            resources.skills.retain(|skill| skill.name != "pkg");
        });
    let merged = merge_resources_blocking(None, options);
    let names: Vec<&str> = merged.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["base"]);
}

#[tokio::test]
async fn session_merges_resources_with_hooks_filters_and_policy() {
    let dir = tempdir().unwrap();
    let hook = Arc::new(CountingDiscoveryHook {
        calls: AtomicUsize::new(0),
    });
    let mut contribution = ExtensionContribution::new("ext-a", ExtensionOrigin::extension("ext-a"));
    contribution
        .resources
        .push(skill_resource("ext-skill", "ext body"));
    contribution
        .resources
        .push(skill_resource("drop-skill", "drop body"));
    contribution
        .resources
        .push(template_resource("ext-tpl", "ext tpl $1"));
    contribution.resource_discovery_hooks.push(hook.clone());
    let mut set = ExtensionContributionSet::new();
    set.push(contribution);

    let mut base = ResourceSet::default();
    base.skills
        .push(test_skill("base-skill", "base body", ResourceSource::User));
    let options = ResourceMergeOptions::new(base)
        .with_discovery_context(ResourceDiscoveryContext {
            workspace: dir.path().join("ws"),
            config_dir: dir.path().join("cfg"),
            project_trusted: true,
        })
        .with_filters(ResourceFilterSet::parse(["!drop-skill"]).unwrap())
        .with_policy(|resources| {
            resources.skills.retain(|s| s.name != "hook-skill");
        });

    let merged = merge_resources(Some(&set), options).await;
    assert_eq!(hook.calls.load(Ordering::SeqCst), 1);
    let skill_names: Vec<&str> = merged.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(skill_names, vec!["base-skill", "ext-skill"]);
    assert_eq!(
        merged.skill("ext-skill").unwrap().source,
        ResourceSource::Extension
    );
    let tpl_names: Vec<&str> = merged.templates.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tpl_names, vec!["ext-tpl", "hook-tpl"]);
}

#[test]
fn session_merge_resources_skips_hooks_without_discovery_context() {
    let hook = Arc::new(CountingDiscoveryHook {
        calls: AtomicUsize::new(0),
    });
    let mut contribution = ExtensionContribution::new("ext-a", ExtensionOrigin::extension("ext-a"));
    contribution
        .resources
        .push(skill_resource("ext-skill", "ext body"));
    contribution.resource_discovery_hooks.push(hook.clone());
    let mut set = ExtensionContributionSet::new();
    set.push(contribution);

    let options = ResourceMergeOptions::new(ResourceSet::default());
    let merged = merge_resources_blocking(Some(&set), options);
    assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
    assert!(merged.skill("ext-skill").is_some());
    assert!(merged.skill("hook-skill").is_none());
}

#[test]
fn merge_resource_sets_overrides_by_name_and_sorts() {
    let mut target = ResourceSet::default();
    target
        .skills
        .push(test_skill("zeta", "old-zeta", ResourceSource::User));
    target
        .skills
        .push(test_skill("alpha", "old-alpha", ResourceSource::User));
    target.templates.push(PromptTemplate {
        name: "t1".to_string(),
        description: Some("old".to_string()),
        body: "old".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("/tmp/t1.md"),
    });

    let mut source = ResourceSet::default();
    source
        .skills
        .push(test_skill("alpha", "new-alpha", ResourceSource::Extension));
    source
        .skills
        .push(test_skill("mid", "new-mid", ResourceSource::Extension));
    source.templates.push(PromptTemplate {
        name: "t1".to_string(),
        description: Some("new".to_string()),
        body: "new".to_string(),
        source: ResourceSource::Extension,
        path: PathBuf::from("/tmp/t1-new.md"),
    });

    merge_resource_sets(&mut target, &source);
    let names: Vec<&str> = target.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "mid", "zeta"]);
    assert_eq!(target.skill("alpha").unwrap().body, "new-alpha");
    assert_eq!(target.template("t1").unwrap().body, "new");
}
