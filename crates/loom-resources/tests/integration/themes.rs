use std::fs;
use std::path::Path;

use loom_layout::WorkspaceLayout;
use loom_resources::{
    ResourceSet, ResourceSource, Theme, load_package_resources, load_package_resources_with_themes,
    load_resources,
};
use serde_json::json;

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn loads_json_and_toml_themes_sorted_with_name_and_description_fallbacks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = root.join("config");
    write(
        &config,
        "themes/midnight.json",
        r##"{"name":"midnight","description":"Dark colors","colors":{"bg":"#000"}}"##,
    );
    write(
        &config,
        "themes/beta.toml",
        "bg = \"white\"\n[ui]\naccent = \"blue\"\n",
    );
    write(
        &config,
        "themes/gamma.json",
        r#"{"description":"Gamma only","x":1}"#,
    );
    // Non-theme files and directories are ignored.
    write(&config, "themes/notes.txt", "ignored");
    fs::create_dir_all(config.join("themes/nested.json")).unwrap();

    let set = load_resources(
        &WorkspaceLayout::new(root.join("ws"), ".loom").with_config_dir(&config),
        false,
    );
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    let names: Vec<&str> = set.themes.iter().map(|theme| theme.name.as_str()).collect();
    assert_eq!(names, vec!["beta", "gamma", "midnight"]);

    let midnight = set.theme("midnight").unwrap();
    assert_eq!(midnight.description.as_deref(), Some("Dark colors"));
    assert_eq!(
        midnight.data,
        json!({"name": "midnight", "description": "Dark colors", "colors": {"bg": "#000"}})
    );
    assert_eq!(midnight.source, ResourceSource::User);
    assert_eq!(midnight.path, config.join("themes/midnight.json"));

    let beta = set.theme("beta").unwrap();
    assert_eq!(beta.description, None);
    assert_eq!(beta.data, json!({"bg": "white", "ui": {"accent": "blue"}}));
    assert_eq!(beta.path, config.join("themes/beta.toml"));

    let gamma = set.theme("gamma").unwrap();
    assert_eq!(gamma.description.as_deref(), Some("Gamma only"));
    assert_eq!(gamma.data.get("name"), None);

    let mut only_theme = ResourceSet {
        themes: set.themes.clone(),
        ..ResourceSet::default()
    };
    assert!(!only_theme.is_empty());
    only_theme.themes.clear();
    assert!(only_theme.is_empty());
    assert!(ResourceSet::default().theme("midnight").is_none());
}

#[test]
fn invalid_themes_are_recorded_without_aborting_valid_ones() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = root.join("config");
    write(&config, "themes/good.json", r#"{"ok":true}"#);
    write(&config, "themes/bad-json.json", "{not json");
    write(&config, "themes/array.json", "[1,2]");
    write(&config, "themes/empty.json", "{}");
    write(&config, "themes/bad-name-field.json", r#"{"name":1}"#);
    write(
        &config,
        "themes/bad-desc-field.toml",
        "description = 1\nx = 2\n",
    );
    write(&config, "themes/bad name.json", r#"{"x":1}"#);
    write(
        &config,
        "themes/bad-chars.json",
        r#"{"name":"no spaces!","x":1}"#,
    );
    write(&config, "themes/empty-name.json", r#"{"name":"","x":1}"#);

    let set = load_resources(
        &WorkspaceLayout::new(root.join("ws"), ".loom").with_config_dir(&config),
        false,
    );
    assert_eq!(set.themes.len(), 1);
    assert_eq!(set.themes[0].name, "good");
    let messages: Vec<&str> = set.errors.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages.len(), 8, "{:?}", set.errors);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("failed to parse theme JSON")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("theme must be a JSON/TOML object")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("theme object must not be empty")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("theme `name` must be a string")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("theme `description` must be a string")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("invalid theme name `bad name`")),
        "{messages:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_theme_files_and_directories_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = root.join("config");
    fs::create_dir_all(config.join("themes")).unwrap();
    write(root, "outside.json", r#"{"name":"outside","x":1}"#);
    symlink(root.join("outside.json"), config.join("themes/link.json")).unwrap();

    let set = load_resources(
        &WorkspaceLayout::new(root.join("ws"), ".loom").with_config_dir(&config),
        false,
    );
    assert!(set.themes.is_empty());
    assert_eq!(set.errors.len(), 1);
    assert!(
        set.errors[0]
            .message
            .contains("symbolic links are not allowed")
    );
    assert_eq!(set.errors[0].path, config.join("themes/link.json"));

    let linked_root = root.join("linked-config");
    fs::create_dir_all(&linked_root).unwrap();
    let real_themes = root.join("real-themes");
    fs::create_dir_all(&real_themes).unwrap();
    write(&real_themes, "ok.json", r#"{"x":1}"#);
    symlink(&real_themes, linked_root.join("themes")).unwrap();
    let set = load_resources(
        &WorkspaceLayout::new(root.join("ws"), ".loom").with_config_dir(&linked_root),
        false,
    );
    assert!(set.themes.is_empty());
    assert_eq!(set.errors.len(), 1);
    assert!(
        set.errors[0]
            .message
            .contains("symbolic links are not allowed")
    );
}

#[test]
fn project_themes_require_trust_and_override_user_themes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let workspace = root.join("ws");
    let config = root.join("config");
    write(
        &config,
        "themes/shared.json",
        r#"{"name":"shared","from":"user"}"#,
    );
    write(
        &config,
        "themes/user-only.toml",
        "name = \"user-only\"\nfrom = \"user\"\n",
    );
    write(
        &workspace,
        ".loom/themes/shared.toml",
        "name = \"shared\"\nfrom = \"project\"\n",
    );
    write(
        &workspace,
        ".loom/themes/project-only.json",
        r#"{"from":"project"}"#,
    );

    let untrusted = load_resources(
        &WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config),
        false,
    );
    assert!(untrusted.errors.is_empty(), "{:?}", untrusted.errors);
    let names: Vec<&str> = untrusted.themes.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["shared", "user-only"]);
    assert_eq!(
        untrusted.theme("shared").unwrap().source,
        ResourceSource::User
    );
    assert_eq!(untrusted.theme("shared").unwrap().data["from"], "user");
    assert!(untrusted.theme("project-only").is_none());

    let trusted = load_resources(
        &WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config),
        true,
    );
    assert!(trusted.errors.is_empty(), "{:?}", trusted.errors);
    let names: Vec<&str> = trusted.themes.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["project-only", "shared", "user-only"]);
    let shared = trusted.theme("shared").unwrap();
    assert_eq!(shared.source, ResourceSource::Project);
    assert_eq!(shared.data["from"], "project");
    assert_eq!(shared.path, workspace.join(".loom/themes/shared.toml"));
    let project_only = trusted.theme("project-only").unwrap();
    assert_eq!(project_only.source, ResourceSource::Project);
}

#[test]
fn package_theme_helper_loads_json_and_toml_with_validation() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("pkg");
    write(&package, "themes/a.json", r#"{"name":"alpha","x":1}"#);
    write(&package, "themes/b.toml", "name = \"beta\"\nx = 2\n");
    write(&package, "themes/not-theme.txt", "x");

    let existing = load_package_resources(&package, &[], &[], ResourceSource::Extension);
    assert!(existing.themes.is_empty());
    assert!(existing.errors.is_empty());

    let set = load_package_resources_with_themes(
        &package,
        &[],
        &[],
        &[
            "themes/a.json".to_string(),
            "themes/b.toml".to_string(),
            "themes/not-theme.txt".to_string(),
            "../escape.json".to_string(),
            "themes/missing.json".to_string(),
        ],
        ResourceSource::Extension,
    );
    let names: Vec<&str> = set.themes.iter().map(|theme| theme.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(set.themes[0].source, ResourceSource::Extension);
    assert_eq!(set.themes[0].data, json!({"name": "alpha", "x": 1}));
    assert_eq!(set.errors.len(), 3, "{:?}", set.errors);
    assert!(set.errors.iter().any(|e| {
        e.message
            .contains("bundled theme must be a json or toml file")
    }));
    assert!(
        set.errors
            .iter()
            .any(|e| e.message.contains("escapes package directory"))
    );

    // A theme object inline name overrides the file stem for matching.
    write(
        &package,
        "themes/override.json",
        r#"{"name":"alpha","x":9}"#,
    );
    let overridden = load_package_resources_with_themes(
        &package,
        &[],
        &[],
        &["themes/override.json".to_string()],
        ResourceSource::Extension,
    );
    assert_eq!(overridden.themes.len(), 1);
    assert_eq!(overridden.themes[0].name, "alpha");
    assert_eq!(
        overridden.themes[0].path,
        package.join("themes/override.json")
    );
    assert_eq!(overridden.themes[0].description, None);
    let serde_roundtrip: Theme =
        serde_json::from_str(&serde_json::to_string(&overridden.themes[0]).unwrap()).unwrap();
    assert_eq!(serde_roundtrip, overridden.themes[0]);
}
