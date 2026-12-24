use std::path::PathBuf;

use loom_core::ErrorKind;
use loom_resources::{
    PromptTemplate, ResourceError, ResourceFilterRule, ResourceFilterSet, ResourceKind,
    ResourceScope, ResourceSet, ResourceSource, Skill, SkillOrigin, SkillOriginScope, Theme,
    scope_for_source, wildcard_match,
};
use serde_json::json;

fn parse(lines: &[&str]) -> ResourceFilterSet {
    ResourceFilterSet::parse(lines).unwrap()
}

fn skill(name: &str, source: ResourceSource) -> Skill {
    Skill::inline(
        name,
        format!("{name} desc"),
        format!("{name} body"),
        SkillOrigin::inline(SkillOriginScope::from_resource_source(source), name),
    )
}

fn template(name: &str, source: ResourceSource) -> PromptTemplate {
    PromptTemplate {
        name: name.to_string(),
        description: None,
        body: format!("{name} body"),
        source,
        path: PathBuf::from(format!("/virtual/{name}.md")),
        filter_scope: None,
    }
}

fn theme(name: &str, source: ResourceSource) -> Theme {
    Theme {
        name: name.to_string(),
        description: None,
        data: json!({"x": 1}),
        source,
        path: PathBuf::from(format!("/virtual/{name}.json")),
        filter_scope: None,
    }
}

#[test]
fn parses_rules_and_records_variants() {
    let set = parse(&[
        "  !skills/secret  ",
        "+user:skills/good*",
        "+project/prompts/keep?",
        "-all:themes/dark",
        "-extension:themes/legacy*",
        "+all:themes/*",
    ]);
    assert_eq!(
        set.rules(),
        &[
            ResourceFilterRule::Exclude {
                pattern: "skills/secret".to_string(),
            },
            ResourceFilterRule::Include {
                scope: ResourceScope::User,
                pattern: "skills/good*".to_string(),
            },
            ResourceFilterRule::Include {
                scope: ResourceScope::Project,
                pattern: "prompts/keep?".to_string(),
            },
            ResourceFilterRule::ExcludeScoped {
                scope: ResourceScope::All,
                pattern: "themes/dark".to_string(),
            },
            ResourceFilterRule::ExcludeScoped {
                scope: ResourceScope::Extension,
                pattern: "themes/legacy*".to_string(),
            },
            ResourceFilterRule::Include {
                scope: ResourceScope::All,
                pattern: "themes/*".to_string(),
            },
        ]
    );
    assert!(!set.is_empty());
    assert!(ResourceFilterSet::default().is_empty());
}

#[test]
fn malformed_rules_are_config_errors() {
    let invalid = [
        vec![""],
        vec!["   "],
        vec!["skills/foo"],
        vec!["# comment"],
        vec!["!"],
        vec!["!   "],
        vec!["+user:"],
        vec!["+user"],
        vec!["+bogus:skills/foo"],
        vec!["-unknown:x"],
        vec!["+user:skills/"],
        vec!["!skills/"],
        vec!["!bogus/foo"],
        vec!["!/foo"],
        vec!["+:/foo"],
        vec!["+user:skills/foo", ""],
    ];
    for lines in invalid {
        let err = ResourceFilterSet::parse(&lines).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config, "{lines:?}: {err}");
    }
    assert!(
        ResourceFilterSet::parse(Vec::<String>::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn wildcard_matching_handles_star_and_question() {
    assert!(wildcard_match("*", "anything"));
    assert!(wildcard_match("a*c", "abc"));
    assert!(wildcard_match("a*c", "ac"));
    assert!(wildcard_match("a*c", "a123c"));
    assert!(!wildcard_match("a*c", "abd"));
    assert!(wildcard_match("a?c", "abc"));
    assert!(!wildcard_match("a?c", "ac"));
    assert!(!wildcard_match("a?c", "abbc"));
    assert!(wildcard_match("a**c", "aXXc"));
    assert!(wildcard_match("", ""));
    assert!(!wildcard_match("", "x"));
}

#[test]
fn global_and_kind_patterns_match_by_name_or_kind_prefix() {
    let set = parse(&["!skills/secret", "!hidden", "!prompts/foo*", "!themes/a?c"]);
    assert!(!set.allows(ResourceKind::Skill, "secret", ResourceScope::User));
    assert!(set.allows(ResourceKind::Prompt, "secret", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Prompt, "hidden", ResourceScope::Project));
    assert!(!set.allows(ResourceKind::Theme, "hidden", ResourceScope::Extension));
    assert!(!set.allows(ResourceKind::Prompt, "foobar", ResourceScope::User));
    assert!(set.allows(ResourceKind::Skill, "foobar", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Theme, "abc", ResourceScope::Project));
    assert!(set.allows(ResourceKind::Theme, "ac", ResourceScope::Project));
    assert!(set.allows(ResourceKind::Theme, "abcd", ResourceScope::Project));
    assert!(set.allows(ResourceKind::Skill, "other", ResourceScope::Package));

    // Bare pattern matches any kind; singular kind prefix is accepted too.
    let singular = parse(&["!skill/special"]);
    assert!(!singular.allows(ResourceKind::Skill, "special", ResourceScope::User));
    assert!(singular.allows(ResourceKind::Prompt, "special", ResourceScope::User));
}

#[test]
fn scoped_negatives_only_deny_their_scope() {
    let set = parse(&[
        "-user:skills/local",
        "-project:skills/project-*",
        "-all:themes/no",
    ]);
    assert!(!set.allows(ResourceKind::Skill, "local", ResourceScope::User));
    assert!(set.allows(ResourceKind::Skill, "local", ResourceScope::Project));
    assert!(set.allows(ResourceKind::Skill, "local", ResourceScope::Extension));
    assert!(!set.allows(ResourceKind::Skill, "project-one", ResourceScope::Project));
    assert!(set.allows(ResourceKind::Skill, "project-one", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Theme, "no", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Theme, "no", ResourceScope::Extension));
    // `all` scope on `allows` only consults unscoped/all rules.
    assert!(!set.allows(ResourceKind::Theme, "no", ResourceScope::All));
    assert!(set.allows(ResourceKind::Skill, "local", ResourceScope::All));
}

#[test]
fn positive_includes_are_allowlists_for_applicable_scopes() {
    let set = parse(&["+user:skills/good*", "+user:themes/dark"]);
    // User skills require matching the user include allowlist.
    assert!(set.allows(ResourceKind::Skill, "good-one", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Skill, "other", ResourceScope::User));
    // Project skills are not subject to a user-scoped include.
    assert!(set.allows(ResourceKind::Skill, "other", ResourceScope::Project));
    // Multiple include entries for the same scope form an OR allowlist.
    assert!(set.allows(ResourceKind::Theme, "dark", ResourceScope::User));
    assert!(!set.allows(ResourceKind::Theme, "light", ResourceScope::User));
    assert!(set.allows(ResourceKind::Theme, "light", ResourceScope::Project));
    // Include rules scope to `(scope, kind)`: prompts in `User` have no
    // applicable include rule so they remain allowed.
    assert!(set.allows(ResourceKind::Prompt, "anything", ResourceScope::User));

    let all_scope = parse(&["+all:prompts/shared*"]);
    assert!(all_scope.allows(ResourceKind::Prompt, "shared", ResourceScope::Project));
    assert!(all_scope.allows(ResourceKind::Prompt, "shared-one", ResourceScope::Extension));
    assert!(!all_scope.allows(ResourceKind::Prompt, "private", ResourceScope::Project));
    // Kind-prefixed `all` include applies only to that kind across all scopes.
    assert!(all_scope.allows(ResourceKind::Skill, "other", ResourceScope::User));

    // Negative rules still win over a matching include.
    let with_deny = parse(&["+user:skills/*", "!skills/secret", "-user:skills/private*"]);
    assert!(with_deny.allows(ResourceKind::Skill, "public", ResourceScope::User));
    assert!(!with_deny.allows(ResourceKind::Skill, "secret", ResourceScope::User));
    assert!(!with_deny.allows(ResourceKind::Skill, "private-1", ResourceScope::User));
    assert!(with_deny.allows(ResourceKind::Skill, "other", ResourceScope::Project));
    assert!(with_deny.allows(ResourceKind::Prompt, "any", ResourceScope::User));
    let theme_only = parse(&["+user:themes/*"]);
    assert!(theme_only.allows(ResourceKind::Theme, "any", ResourceScope::User));
    assert!(theme_only.allows(ResourceKind::Skill, "any", ResourceScope::User));

    // Bare and wildcard-kind include patterns apply to every kind in that scope.
    let wildcard_kind = parse(&["+user:*/good*"]);
    assert!(wildcard_kind.allows(ResourceKind::Skill, "good-1", ResourceScope::User));
    assert!(!wildcard_kind.allows(ResourceKind::Skill, "other", ResourceScope::User));
    assert!(!wildcard_kind.allows(ResourceKind::Prompt, "other", ResourceScope::User));
    assert!(wildcard_kind.allows(ResourceKind::Theme, "good-dark", ResourceScope::User));
}

#[test]
fn scope_mapping_and_apply_filter_all_resource_kinds() {
    assert_eq!(scope_for_source(ResourceSource::User), ResourceScope::User);
    assert_eq!(
        scope_for_source(ResourceSource::Project),
        ResourceScope::Project
    );
    assert_eq!(
        scope_for_source(ResourceSource::Extension),
        ResourceScope::Extension
    );

    let filter = parse(&[
        "!skills/secret",
        "-project:skills/proj-drop",
        "+extension:skills/ext-keep*",
        "+extension:themes/ext-keep*",
        "-extension:themes/ext-drop*",
    ]);
    let mut set = ResourceSet {
        skills: vec![
            skill("secret", ResourceSource::User),
            skill("user-ok", ResourceSource::User),
            skill("proj-drop", ResourceSource::Project),
            skill("proj-ok", ResourceSource::Project),
            skill("ext-keep", ResourceSource::Extension),
            skill("ext-drop", ResourceSource::Extension),
        ],
        templates: vec![
            template("user-template", ResourceSource::User),
            template("proj-template", ResourceSource::Project),
        ],
        themes: vec![
            theme("user-theme", ResourceSource::User),
            theme("ext-keep-dark", ResourceSource::Extension),
            theme("ext-drop-dark", ResourceSource::Extension),
        ],
        errors: vec![ResourceError::new("/tmp/x", "boom")],
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    };

    filter.apply(&mut set, ResourceScope::All);
    let skill_names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(skill_names, vec!["user-ok", "proj-ok", "ext-keep"]);
    assert_eq!(
        set.templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["user-template", "proj-template"]
    );
    let theme_names: Vec<&str> = set.themes.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(theme_names, vec!["user-theme", "ext-keep-dark"]);
    assert_eq!(set.errors.len(), 1);
    assert_eq!(set.errors[0].message, "boom");

    // An explicit scope applies to every resource in the set (for package or
    // bundled layers whose source enum has no dedicated variant).
    let package_filter = parse(&["-package:skills/pkg-drop", "+bundled:themes/bundled-*"]);
    let mut package_set = ResourceSet {
        skills: vec![
            skill("pkg-drop", ResourceSource::User),
            skill("pkg-keep", ResourceSource::Project),
        ],
        templates: vec![template("pkg-template", ResourceSource::User)],
        themes: vec![theme("pkg-theme", ResourceSource::Extension)],
        errors: Vec::new(),
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    };
    package_filter.apply(&mut package_set, ResourceScope::Package);
    assert_eq!(
        package_set
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["pkg-keep"]
    );
    assert_eq!(package_set.templates.len(), 1);
    assert_eq!(package_set.themes.len(), 1);

    let mut bundled_set = ResourceSet {
        themes: vec![
            theme("bundled-ok", ResourceSource::User),
            theme("other", ResourceSource::Project),
        ],
        ..ResourceSet::default()
    };
    package_filter.apply(&mut bundled_set, ResourceScope::Bundled);
    let remaining: Vec<&str> = bundled_set.themes.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(remaining, vec!["bundled-ok"]);
}

#[test]
fn package_and_bundled_templates_and_themes_preserve_filter_scope_across_apply_and_resolve() {
    use loom_resources::{
        load_package_resources_with_origin, resolve_template_candidates, resolve_theme_candidates,
    };

    let dir = tempfile::tempdir().unwrap();
    let pkg_dir = dir.path().join("pkg");
    let builtin_dir = dir.path().join("builtin");
    std::fs::create_dir_all(pkg_dir.join("prompts")).unwrap();
    std::fs::create_dir_all(pkg_dir.join("themes")).unwrap();
    std::fs::create_dir_all(builtin_dir.join("prompts")).unwrap();
    std::fs::create_dir_all(builtin_dir.join("themes")).unwrap();

    std::fs::write(pkg_dir.join("prompts/pkg-prompt.md"), "Package prompt").unwrap();
    std::fs::write(
        pkg_dir.join("themes/pkg-theme.json"),
        r#"{"name":"pkg-theme","accent":"blue"}"#,
    )
    .unwrap();
    std::fs::write(
        builtin_dir.join("prompts/builtin-prompt.md"),
        "Builtin prompt",
    )
    .unwrap();
    std::fs::write(
        builtin_dir.join("themes/builtin-theme.json"),
        r#"{"name":"builtin-theme","accent":"green"}"#,
    )
    .unwrap();

    let pkg_set = load_package_resources_with_origin(
        &pkg_dir,
        &[],
        &["prompts/pkg-prompt.md".to_string()],
        &["themes/pkg-theme.json".to_string()],
        SkillOriginScope::UserPackage,
        Some("demo-pkg"),
    );
    let builtin_set = load_package_resources_with_origin(
        &builtin_dir,
        &[],
        &["prompts/builtin-prompt.md".to_string()],
        &["themes/builtin-theme.json".to_string()],
        SkillOriginScope::Builtin,
        Some("builtin-pkg"),
    );

    assert_eq!(
        pkg_set.templates[0].effective_filter_scope(),
        ResourceScope::Package
    );
    assert_eq!(
        pkg_set.themes[0].effective_filter_scope(),
        ResourceScope::Package
    );
    assert_eq!(
        builtin_set.templates[0].effective_filter_scope(),
        ResourceScope::Bundled
    );
    assert_eq!(
        builtin_set.themes[0].effective_filter_scope(),
        ResourceScope::Bundled
    );

    let user_prompt = template("user-prompt", ResourceSource::User);
    let user_theme = theme("user-theme", ResourceSource::User);

    // `-package:*` and `-bundled:*` exclude package/bundled templates and themes while preserving user resources.
    let drop_pkg_and_bundled = parse(&["-package:*", "-bundled:*"]);
    let mut combined = ResourceSet {
        templates: vec![
            user_prompt.clone(),
            pkg_set.templates[0].clone(),
            builtin_set.templates[0].clone(),
        ],
        themes: vec![
            user_theme.clone(),
            pkg_set.themes[0].clone(),
            builtin_set.themes[0].clone(),
        ],
        ..ResourceSet::default()
    };
    drop_pkg_and_bundled.apply(&mut combined, ResourceScope::All);
    assert_eq!(
        combined
            .templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["user-prompt"]
    );
    assert_eq!(
        combined
            .themes
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["user-theme"]
    );

    // `+user:prompts/only-*` allowlists ONLY `User` prompts, leaving `Package` and `Bundled` prompts unaffected.
    let user_allowlist = parse(&["+user:prompts/only-*"]);
    let mut diags = Vec::new();
    let resolved_templates = resolve_template_candidates(
        vec![
            template("only-keep", ResourceSource::User),
            template("user-drop", ResourceSource::User),
            pkg_set.templates[0].clone(),
            builtin_set.templates[0].clone(),
        ],
        &user_allowlist,
        &mut diags,
    );
    assert_eq!(
        resolved_templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["builtin-prompt", "only-keep", "pkg-prompt"]
    );

    // `resolve_theme_candidates` also honors stamped `Package` / `Bundled` scopes.
    let resolved_themes = resolve_theme_candidates(
        vec![
            user_theme,
            pkg_set.themes[0].clone(),
            builtin_set.themes[0].clone(),
        ],
        &drop_pkg_and_bundled,
        &mut diags,
    );
    assert_eq!(
        resolved_themes
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["user-theme"]
    );
}
