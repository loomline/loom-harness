use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_ext::HostCapabilities;
use loom_layout::WorkspaceLayout;
use loom_packages::{InstallOptions, PackageResult, PackageScope, PackageValidator};
use loom_resources::{ResourceSet, ResourceSource};
use loom_runtime::extensions::{
    PackageLayerOptions, build_package_manager, discover_installed_packages,
    discover_package_layer, package_manager_config,
};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_package(dir: &Path, manifest: &str, main_lua: &str) {
    write_file(&dir.join("manifest.toml"), manifest);
    write_file(&dir.join("main.lua"), main_lua);
}

fn layout_in(dir: &tempfile::TempDir) -> WorkspaceLayout {
    WorkspaceLayout::new(dir.path().join("ws"), ".host-state")
        .with_config_dir(dir.path().join("config"))
}

fn skill_file(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n")
}

#[test]
fn package_layer_discovers_user_and_trusted_project_roots_with_custom_state_dir() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let user_dir = layout.user_packages_dir().unwrap().join("user-pkg/1.0.0");
    write_package(
        &user_dir,
        "name = \"user-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/user.md\"]\n",
        "-- user package\n",
    );
    write_file(
        &user_dir.join("skills/user.md"),
        &skill_file("user-skill", "User skill", "User body."),
    );

    let project_dir = layout.packages_dir().join("project-pkg/1.0.0");
    write_package(
        &project_dir,
        "name = \"project-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/project.md\"]\n",
        "-- project package\n",
    );
    write_file(
        &project_dir.join("skills/project.md"),
        &skill_file("project-skill", "Project skill", "Project body."),
    );

    // A package under the default `.loom` state dir must not be discovered
    // because the layout declares `.host-state`.
    let decoy = layout.workspace_root().join(".loom/packages/decoy/1.0.0");
    write_package(
        &decoy,
        "name = \"decoy\"\nversion = \"1.0.0\"\nskills = [\"skills/decoy.md\"]\n",
        "-- decoy\n",
    );
    write_file(
        &decoy.join("skills/decoy.md"),
        &skill_file("decoy-skill", "Decoy", "Decoy body."),
    );

    let untrusted = discover_installed_packages(&layout, false);
    assert_eq!(untrusted.len(), 1);
    assert_eq!(untrusted[0].dir, user_dir);
    assert_eq!(untrusted[0].manifest.name, "user-pkg");
    assert_eq!(untrusted[0].source, ResourceSource::User);

    let trusted = discover_installed_packages(&layout, true);
    assert_eq!(trusted.len(), 2);
    assert_eq!(trusted[0].dir, user_dir);
    assert_eq!(trusted[1].dir, project_dir);
    assert_eq!(trusted[1].source, ResourceSource::Project);

    let layer = discover_package_layer(&layout, PackageLayerOptions::new(false));
    assert_eq!(layer.dirs, vec![user_dir.clone()]);
    assert_eq!(
        layer.resources.skill("user-skill").unwrap().body,
        "User body."
    );
    assert_eq!(
        layer.resources.skill("user-skill").unwrap().source,
        ResourceSource::User
    );
    assert!(layer.resources.skill("project-skill").is_none());
    assert!(layer.resources.skill("decoy-skill").is_none());
    assert!(layer.diagnostics.is_empty(), "{:?}", layer.diagnostics);

    let trusted_layer = discover_package_layer(
        &layout,
        PackageLayerOptions::default().with_project_trusted(true),
    );
    assert_eq!(trusted_layer.dirs, vec![user_dir, project_dir]);
    assert!(trusted_layer.resources.skill("project-skill").is_some());
    assert_eq!(
        trusted_layer
            .resources
            .skill("project-skill")
            .unwrap()
            .source,
        ResourceSource::Project
    );
    assert!(trusted_layer.resources.skill("decoy-skill").is_none());
    assert!(
        trusted_layer.diagnostics.is_empty(),
        "{:?}",
        trusted_layer.diagnostics
    );
}

#[tokio::test]
async fn package_layer_uses_lockfile_and_semver_active_version() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let source = dir.path().join("source/versioned");
    write_package(
        &source,
        "name = \"versioned\"\nversion = \"0.2.0\"\nskills = [\"skills/v.md\"]\n",
        "-- versioned package\n",
    );
    write_file(
        &source.join("skills/v.md"),
        &skill_file("versioned-skill", "Versioned", "Installed body."),
    );

    let no_user = WorkspaceLayout::new(dir.path().join("other"), ".state");
    assert!(package_manager_config(&no_user, false, HostCapabilities::standard()).is_err());

    let untrusted_manager =
        build_package_manager(&layout, false, HostCapabilities::standard(), None, None).unwrap();
    assert!(untrusted_manager.project_package_dir().is_err());

    let manager =
        build_package_manager(&layout, true, HostCapabilities::standard(), None, None).unwrap();
    assert_eq!(
        manager.project_package_dir().unwrap(),
        layout.packages_dir()
    );
    assert!(manager.validator().is_none());
    manager
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert!(layout.packages_lockfile().is_file());
    let installed_dir = layout.packages_dir().join("versioned/0.2.0");
    assert!(installed_dir.join("manifest.toml").is_file());

    // A newer version directory beside the locked install must not win while
    // the lockfile still pins 0.2.0.
    let higher_dir = layout.packages_dir().join("versioned/0.10.0");
    write_package(
        &higher_dir,
        "name = \"versioned\"\nversion = \"0.10.0\"\nskills = [\"skills/v.md\"]\n",
        "-- higher version\n",
    );
    write_file(
        &higher_dir.join("skills/v.md"),
        &skill_file("versioned-skill", "Versioned", "Higher body."),
    );

    let locked = discover_package_layer(&layout, PackageLayerOptions::new(true));
    assert_eq!(locked.dirs, vec![installed_dir.clone()]);
    assert_eq!(
        locked.resources.skill("versioned-skill").unwrap().body,
        "Installed body."
    );
    assert!(locked.diagnostics.is_empty(), "{:?}", locked.diagnostics);

    fs::remove_file(layout.packages_lockfile()).unwrap();
    let highest = discover_package_layer(&layout, PackageLayerOptions::new(true));
    assert_eq!(highest.dirs, vec![higher_dir]);
    assert_eq!(
        highest.resources.skill("versioned-skill").unwrap().body,
        "Higher body."
    );
    assert!(highest.diagnostics.is_empty(), "{:?}", highest.diagnostics);
}

#[test]
fn package_layer_rejects_invalid_packages_and_satisfies_capability_fixed_point() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let root = layout.packages_dir();

    let bad_manifest = root.join("bad-manifest/1.0.0");
    write_package(&bad_manifest, "not = [valid toml\n", "-- bad manifest\n");

    let bad_req = root.join("bad-req/1.0.0");
    write_package(
        &bad_req,
        "name = \"bad-req\"\nversion = \"1.0.0\"\nrequires = [\"tool:missing\"]\n",
        "-- bad req\n",
    );

    let bad_entry = root.join("bad-entry/1.0.0");
    write_file(
        &bad_entry.join("manifest.toml"),
        "name = \"bad-entry\"\nversion = \"1.0.0\"\nentry = \"missing.lua\"\n",
    );

    let missing_skill = root.join("d-needs-missing/1.0.0");
    write_package(
        &missing_skill,
        "name = \"d-needs-missing\"\nversion = \"1.0.0\"\nrequires = [\"skill:nope\"]\nskills = [\"skills/s.md\"]\n",
        "-- missing skill requirement\n",
    );
    write_file(
        &missing_skill.join("skills/s.md"),
        &skill_file("needs-missing-skill", "Missing", "Should not load."),
    );

    // `a-consumer` sorts before its provider; the fixed point must accept it
    // only after `z-provider` contributes `z-provider-skill`.
    let consumer = root.join("a-consumer/1.0.0");
    write_package(
        &consumer,
        "name = \"a-consumer\"\nversion = \"1.0.0\"\nrequires = [\"skill:z-provider-skill\"]\nskills = [\"skills/consumer.md\"]\n",
        "-- consumer\n",
    );
    write_file(
        &consumer.join("skills/consumer.md"),
        &skill_file("consumer-skill", "Consumer", "Consumer body."),
    );

    let base_consumer = root.join("e-base-consumer/1.0.0");
    write_package(
        &base_consumer,
        "name = \"e-base-consumer\"\nversion = \"1.0.0\"\nrequires = [\"skill:base-skill\"]\nskills = [\"skills/base-consumer.md\"]\n",
        "-- base consumer\n",
    );
    write_file(
        &base_consumer.join("skills/base-consumer.md"),
        &skill_file(
            "base-consumer-skill",
            "Base consumer",
            "Base consumer body.",
        ),
    );

    let provider = root.join("z-provider/1.0.0");
    write_package(
        &provider,
        "name = \"z-provider\"\nversion = \"1.0.0\"\nrequires = [\"tool:register\"]\nskills = [\"skills/provider.md\"]\n",
        "-- provider\n",
    );
    write_file(
        &provider.join("skills/provider.md"),
        &skill_file("z-provider-skill", "Provider", "Provider body."),
    );

    let mut base = ResourceSet::default();
    base.skills.push(loom_resources::Skill {
        name: "base-skill".to_string(),
        description: "Base".to_string(),
        body: "Base body.".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("/base/SKILL.md"),
    });

    let layer = discover_package_layer(
        &layout,
        PackageLayerOptions::new(true).with_base_resources(base),
    );

    assert_eq!(
        layer.dirs,
        vec![consumer, base_consumer, provider],
        "unexpected accepted dirs: {:?}",
        layer.dirs
    );
    assert!(layer.resources.skill("consumer-skill").is_some());
    assert!(layer.resources.skill("base-consumer-skill").is_some());
    assert_eq!(
        layer.resources.skill("z-provider-skill").unwrap().body,
        "Provider body."
    );
    assert!(layer.resources.skill("needs-missing-skill").is_none());

    let messages: Vec<String> = layer
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.to_string())
        .collect();
    let joined = messages.join("\n");
    assert!(joined.contains("invalid package manifest"), "{joined}");
    assert!(
        joined.contains("missing requirement: tool:missing"),
        "{joined}"
    );
    assert!(joined.contains("bad-req"), "{joined}");
    assert!(joined.contains("bad-entry"), "{joined}");
    assert!(joined.contains("rejected"), "{joined}");
    assert!(
        joined.contains("missing requirement: skill:nope"),
        "{joined}"
    );
    assert!(
        !layer
            .diagnostics
            .iter()
            .any(
                |diagnostic| diagnostic.package.as_deref() == Some("a-consumer")
                    || diagnostic.package.as_deref() == Some("z-provider")
                    || diagnostic.package.as_deref() == Some("e-base-consumer")
            ),
        "{joined}"
    );
    // Invalid package skills never enter the capability pool.
    assert!(
        !layer
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("needs-missing-skill")),
        "{joined}"
    );
}

struct RecordingValidator {
    calls: Arc<Mutex<Vec<String>>>,
    reject: bool,
}

impl PackageValidator for RecordingValidator {
    fn validate(
        &self,
        manifest: &loom_ext::ExtensionManifest,
        _package_dir: &Path,
    ) -> PackageResult<()> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(manifest.name.clone());
        if self.reject {
            Err(LoomError::config("custom validator rejected package").into())
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn package_layer_includes_explicit_dirs_and_injects_validator() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let extra = dir.path().join("extra-pkg");
    write_package(
        &extra,
        "name = \"extra-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/extra.md\"]\n",
        "-- extra package\n",
    );
    write_file(
        &extra.join("skills/extra.md"),
        &skill_file("extra-skill", "Extra skill", "Extra body."),
    );

    let calls = Arc::new(Mutex::new(Vec::new()));
    let accepting = Arc::new(RecordingValidator {
        calls: calls.clone(),
        reject: false,
    });
    let layer = discover_package_layer(
        &layout,
        PackageLayerOptions::new(false)
            .with_extra_package_dirs(vec![extra.clone(), dir.path().join("missing")])
            .with_validator(accepting),
    );
    assert_eq!(layer.dirs, vec![extra.clone()]);
    assert_eq!(
        layer.resources.skill("extra-skill").unwrap().body,
        "Extra body."
    );
    assert_eq!(
        layer.resources.skill("extra-skill").unwrap().source,
        ResourceSource::Extension
    );
    assert_eq!(calls.lock().unwrap().as_slice(), ["extra-pkg"]);
    assert_eq!(layer.diagnostics.len(), 1, "{:?}", layer.diagnostics);
    assert!(
        layer.diagnostics[0]
            .message
            .contains("invalid package manifest"),
        "{:?}",
        layer.diagnostics
    );

    let rejecting = Arc::new(RecordingValidator {
        calls: Arc::new(Mutex::new(Vec::new())),
        reject: true,
    });
    let rejected = discover_package_layer(
        &layout,
        PackageLayerOptions::new(false)
            .with_extra_package_dirs(vec![extra.clone()])
            .with_validator(rejecting.clone()),
    );
    assert!(rejected.dirs.is_empty());
    assert!(rejected.resources.skill("extra-skill").is_none());
    assert!(
        rejected.diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("custom validator rejected package")),
        "{:?}",
        rejected.diagnostics
    );

    let manager = build_package_manager(
        &layout,
        true,
        HostCapabilities::standard(),
        Some(rejecting),
        None,
    )
    .unwrap();
    assert!(manager.validator().is_some());
    let error = manager
        .install(
            PackageScope::Project,
            &format!("local:{}", extra.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("custom validator rejected package"),
        "{error}"
    );
}

#[test]
fn package_layer_loads_resources_themes_filters_and_subagents() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let package_dir = layout.packages_dir().join("feature-pkg/1.0.0");
    write_package(
        &package_dir,
        r#"name = "feature-pkg"
version = "1.0.0"
description = "Feature package"
skills = ["skills/visible.md", "skills/hidden.md"]
prompts = ["prompts/shown.md", "prompts/dropped.md"]
themes = ["themes/neon.json"]
subagents = ["agents/reviewer.json", "agents/lint.toml", "agents/bad.json"]
resource_filters = ["!skills/hidden*", "!prompts/dropped*"]
"#,
        "-- feature package\n",
    );
    write_file(
        &package_dir.join("skills/visible.md"),
        &skill_file("visible-skill", "Visible", "Visible body."),
    );
    write_file(
        &package_dir.join("skills/hidden.md"),
        &skill_file("hidden-skill", "Hidden", "Hidden body."),
    );
    write_file(
        &package_dir.join("prompts/shown.md"),
        "---\ndescription: Shown prompt\n---\nShown $1.\n",
    );
    write_file(
        &package_dir.join("prompts/dropped.md"),
        "---\ndescription: Dropped prompt\n---\nDropped $1.\n",
    );
    write_file(
        &package_dir.join("themes/neon.json"),
        "{\"name\":\"neon\",\"description\":\"Neon theme\",\"colors\":{\"accent\":\"#ff00ff\"}}\n",
    );
    write_file(
        &package_dir.join("agents/reviewer.json"),
        "{\"name\":\"reviewer\",\"description\":\"Reviews code from package\",\"prompt\":\"REVIEW PROMPT\",\"tools\":[\"read\"]}\n",
    );
    write_file(
        &package_dir.join("agents/lint.toml"),
        "name = \"lint\"\ndescription = \"Lint from package\"\nprompt = \"LINT PROMPT\"\n",
    );
    write_file(&package_dir.join("agents/bad.json"), "{}\n");

    let layer = discover_package_layer(&layout, PackageLayerOptions::new(true));
    assert_eq!(layer.dirs, vec![package_dir]);
    let visible = layer
        .resources
        .skill("visible-skill")
        .expect("visible packaged skill");
    assert_eq!(visible.body, "Visible body.");
    assert_eq!(visible.source, ResourceSource::Project);
    assert!(layer.resources.skill("hidden-skill").is_none());
    let template = layer.resources.template("shown").expect("packaged prompt");
    assert_eq!(template.description.as_deref(), Some("Shown prompt"));
    assert_eq!(template.render_args("diff"), "Shown diff.");
    assert!(layer.resources.template("dropped").is_none());
    let theme = layer.resources.theme("neon").expect("packaged theme");
    assert_eq!(theme.description.as_deref(), Some("Neon theme"));
    assert_eq!(theme.source, ResourceSource::Project);
    assert_eq!(theme.data["colors"]["accent"], "#ff00ff");

    let names: Vec<&str> = layer
        .subagents
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    assert_eq!(names, vec!["reviewer", "lint"]);
    assert_eq!(layer.subagents[0].prompt.as_deref(), Some("REVIEW PROMPT"));
    assert_eq!(
        layer.subagents[0].tools.as_deref(),
        Some(&["read".to_string()][..])
    );
    assert_eq!(layer.subagents[1].prompt.as_deref(), Some("LINT PROMPT"));
    assert!(
        layer
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("invalid subagent definition")),
        "{:?}",
        layer.diagnostics
    );
}
