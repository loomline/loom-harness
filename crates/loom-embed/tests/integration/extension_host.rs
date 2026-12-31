use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{Message, ModelEvent};
use loom_embed::{
    Embedding, EmbeddingBuilder, ErrorKind, ExtensionHostOption, ExtensionHostSpec, LoomError,
    ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig,
};
use loom_runtime::{ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

struct RejectingSource;

#[async_trait]
impl RuntimeExtensionSource for RejectingSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "injected extension source called",
        ))
    }
}

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "catalog-a",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

const STATE_DIR_NAME: &str = ".embed-state";

fn test_builder(workspace: &std::path::Path) -> EmbeddingBuilder {
    Embedding::builder(workspace)
        .with_config(RuntimeConfig {
            model: Some("catalog-a".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_state_dir_name(STATE_DIR_NAME)
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
}

#[test]
fn builder_forwards_custom_extension_host_spec() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let spec = ExtensionHostSpec::new().with_source(Arc::new(RejectingSource));
    let builder = test_builder(&workspace).with_extension_host_spec(spec);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Custom(_)
    ));
    assert!(builder.session_options().extension_host.is_some());
    let error = builder.build_session().err().expect("source error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(error.message, "injected extension source called");
}

#[tokio::test]
async fn builder_without_extensions_disables_host_and_completes_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "ok".to_string(),
        },
        ModelEvent::Message(Message::assistant_text("ok")),
    ]]));
    let builder = test_builder(&workspace)
        .without_extensions()
        .with_provider(provider);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));
    assert!(builder.session_options().extension_host.is_none());
    let mut session = builder.build_session().expect("disabled session");
    assert!(session.services().extension_host_spec().is_none());
    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("hello")
                .with_on_event(&mut |event| events.push(event.clone())),
        )
        .await
        .expect("turn completes without extensions");
    assert_eq!(reason, loom_embed::AgentEndReason::Completed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, loom_embed::AgentEvent::MessageEnd { .. }))
    );
}

#[test]
fn builder_with_explicit_extension_host_option_is_forwarded() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let builder = test_builder(&workspace).with_extension_host(ExtensionHostOption::Disabled);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));
    assert!(builder.session_options().extension_host.is_none());
    assert!(builder.build_session().is_ok());
}

struct CountingValidator {
    calls: Arc<AtomicUsize>,
}

impl loom_embed::PackageValidator for CountingValidator {
    fn validate(
        &self,
        _manifest: &loom_ext::abi::AbiManifest,
        _package_dir: &std::path::Path,
    ) -> loom_packages::PackageResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn package_validator_defaults_to_lua_with_scripting_and_can_be_overridden() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let builder = test_builder(&workspace);
    let default = builder.session_options().package_validator;

    #[cfg(feature = "scripting")]
    assert!(
        default.is_some(),
        "scripting feature enables the default Lua package validator"
    );
    #[cfg(not(feature = "scripting"))]
    assert!(
        default.is_none(),
        "without scripting there is no default package validator"
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let overridden = builder
        .with_package_validator(Arc::new(CountingValidator {
            calls: Arc::clone(&calls),
        }))
        .session_options()
        .package_validator
        .expect("explicit validator overrides the default");
    let manifest = loom_ext::abi::parse_abi_manifest_toml("name = \"pkg\"\nversion = \"1.0.0\"\n")
        .expect("manifest");
    overridden
        .validate(&manifest, &workspace)
        .expect("validator");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "packages")]
#[tokio::test]
async fn builder_without_extensions_loads_verified_pure_skill_package_with_integrity() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    let pkg_dir = config_dir.join("packages/pure-pack/1.0.0");
    std::fs::create_dir_all(pkg_dir.join("skills/guide/references")).unwrap();
    std::fs::write(
        pkg_dir.join("manifest.toml"),
        "name = \"pure-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/guide\"]\n",
    )
    .unwrap();
    let skill_md = pkg_dir.join("skills/guide/SKILL.md");
    std::fs::write(
        &skill_md,
        "---\nname: guide\ndescription: Pure package guide\n---\nGuide instructions.\n",
    )
    .unwrap();
    std::fs::write(
        pkg_dir.join("skills/guide/references/notes.md"),
        "Guide notes.\n",
    )
    .unwrap();

    let digest = loom_packages::package_tree_digest(&pkg_dir).unwrap();
    let mut lockfile = loom_packages::Lockfile::new();
    lockfile.upsert(loom_packages::LockedPackage {
        name: "pure-pack".to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{}", pkg_dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("pure-pack/1.0.0".to_string()),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&config_dir.join("packages.lock")).unwrap();

    let session = test_builder(&workspace)
        .with_config_dir(&config_dir)
        .without_extensions()
        .build_session()
        .expect("embedded session with pure skill package");

    assert!(session.services().extension_host_spec().is_none());
    let skill = session
        .resources()
        .skill("guide")
        .expect("pure skill package must load cleanly with without_extensions()");
    assert_eq!(skill.read_body().await.unwrap(), "Guide instructions.");

    // Post-load tampering with SKILL.md fails closed.
    std::fs::write(
        &skill_md,
        "---\nname: guide\ndescription: Pure package guide\n---\nTampered instructions.\n",
    )
    .unwrap();
    let err = skill.read_body().await.unwrap_err();
    assert!(err.to_string().contains("integrity check failed"), "{err}");
}

#[cfg(all(feature = "packages", feature = "scripting"))]
#[tokio::test]
async fn lua_extension_package_depending_on_pure_resource_package_loads_both_cleanly() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();

    // Pure resource package exporting skill `deploy`.
    let skill_pkg_dir = config_dir.join("packages/skill-pack/1.0.0");
    std::fs::create_dir_all(skill_pkg_dir.join("skills/deploy")).unwrap();
    std::fs::write(
        skill_pkg_dir.join("manifest.toml"),
        "name = \"skill-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n",
    )
    .unwrap();
    std::fs::write(
        skill_pkg_dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy skill\n---\nDeploy instructions.\n",
    )
    .unwrap();
    let skill_digest = loom_packages::package_tree_digest(&skill_pkg_dir).unwrap();

    // Lua extension package declaring `depends_on = ["skill-pack"]` and
    // `requires = ["tool:register", "skill:deploy"]`.
    let lua_pkg_dir = config_dir.join("packages/deploy-helper/1.0.0");
    std::fs::create_dir_all(&lua_pkg_dir).unwrap();
    std::fs::write(
        lua_pkg_dir.join("manifest.toml"),
        "name = \"deploy-helper\"\nversion = \"1.0.0\"\nentry = \"main.lua\"\ndepends_on = [\"skill-pack\"]\nrequires = [\"tool:register\", \"skill:deploy\"]\n",
    )
    .unwrap();
    std::fs::write(
        lua_pkg_dir.join("main.lua"),
        r#"loom.register_tool{
            name = "deploy_helper_tool",
            description = "Helper tool depending on skill-pack",
            execute = function(args, ctx) return "helper-ok" end,
        }
        "#,
    )
    .unwrap();
    let lua_digest = loom_packages::package_tree_digest(&lua_pkg_dir).unwrap();

    let mut lockfile = loom_packages::Lockfile::new();
    lockfile.upsert(loom_packages::LockedPackage {
        name: "skill-pack".to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{}", skill_pkg_dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("skill-pack/1.0.0".to_string()),
        digest: Some(skill_digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.upsert(loom_packages::LockedPackage {
        name: "deploy-helper".to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{}", lua_pkg_dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: vec!["skill:deploy".to_string(), "tool:register".to_string()],
        installed_path: Some("deploy-helper/1.0.0".to_string()),
        digest: Some(lua_digest),
        dependencies: vec!["skill-pack".to_string()],
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&config_dir.join("packages.lock")).unwrap();

    let mut session = test_builder(&workspace)
        .with_config_dir(&config_dir)
        .build_session()
        .expect("embedded session with Lua package depending on pure skill package");

    let errors = session.session_mut().take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");
    assert!(
        session.resources().skill("deploy").is_some(),
        "pure resource package skill must be loaded"
    );
    let tool_names: Vec<&str> = session.session().tools().iter().map(|t| t.name()).collect();
    assert!(
        tool_names.contains(&"deploy_helper_tool"),
        "Lua package depending on pure resource package must register its tool: {tool_names:?}"
    );
}
