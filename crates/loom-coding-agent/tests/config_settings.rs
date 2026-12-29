use std::time::Duration;

use loom_coding_agent::config::{
    Config, DEFAULT_MAX_CONTEXT_IMAGES, DEFAULT_READ_MAX_IMAGE_BYTES, MediaSettings,
    PermissionRuleConfig, PermissionsSettings, RetrySettings, ToolsSettings, permission_rules,
    resolved_ui_keymap, resolved_ui_mode, resolved_ui_mouse, resolved_ui_notifications,
    resolved_ui_theme, validate_tool_groups,
};
use loom_core::{ErrorKind, PermissionDecision};
use loom_policy::PermissionRule;
use loom_tui::{
    Action, BindingTarget, Context, KeyStroke, MouseMode, MouseSettings, NotificationCondition,
    NotificationMethodSetting, NotificationMode, NotificationPassthrough, NotificationSettings,
    default_keymap, parse_key,
};

fn parse(toml_str: &str) -> Config {
    toml::from_str(toml_str).expect("valid config TOML")
}

#[test]
fn retry_settings_parse_defaults_and_resolve() {
    let parsed = parse(
        r#"
[retry]
max_retries = 5
initial_backoff_ms = 250
max_backoff_ms = 4000
jitter = false
"#,
    );
    assert_eq!(
        parsed.retry,
        RetrySettings {
            max_retries: Some(5),
            initial_backoff_ms: Some(250),
            max_backoff_ms: Some(4000),
            jitter: Some(false),
        }
    );
    let resolved = parsed.retry.resolved();
    assert_eq!(resolved.max_retries, 5);
    assert_eq!(resolved.initial_backoff, Duration::from_millis(250));
    assert_eq!(resolved.max_backoff, Duration::from_millis(4000));
    assert!(!resolved.jitter);

    let defaults = RetrySettings::default().resolved();
    assert_eq!(defaults.max_retries, 3);
    assert_eq!(defaults.initial_backoff, Duration::from_millis(500));
    assert_eq!(defaults.max_backoff, Duration::from_millis(30_000));
    assert!(defaults.jitter);

    let partial = RetrySettings {
        max_retries: Some(1),
        ..RetrySettings::default()
    }
    .resolved();
    assert_eq!(partial.max_retries, 1);
    assert_eq!(partial.initial_backoff, defaults.initial_backoff);
    assert_eq!(partial.max_backoff, defaults.max_backoff);
    assert!(partial.jitter);
}

#[test]
fn tools_settings_parse_and_resolve_timeout() {
    let parsed = parse(
        r#"
[tools]
default_timeout_ms = 10000

[tools.timeouts]
bash = 2000
"#,
    );
    assert_eq!(parsed.tools.default_timeout_ms, Some(10_000));
    assert_eq!(parsed.tools.timeouts.get("bash"), Some(&2000));
    assert_eq!(
        parsed.tools.resolve_timeout("bash"),
        Some(Duration::from_millis(2000))
    );
    assert_eq!(
        parsed.tools.resolve_timeout("grep"),
        Some(Duration::from_millis(10_000))
    );

    let per_tool_only = ToolsSettings {
        default_timeout_ms: None,
        timeouts: [("bash".to_string(), 500)].into_iter().collect(),
        active_groups: None,
    };
    assert_eq!(
        per_tool_only.resolve_timeout("bash"),
        Some(Duration::from_millis(500))
    );
    assert_eq!(per_tool_only.resolve_timeout("read"), None);
    assert_eq!(ToolsSettings::default().resolve_timeout("bash"), None);
}

#[test]
fn media_settings_parse_defaults_and_resolve() {
    let parsed = parse(
        r#"
[media]
max_context_images = 2
read_max_image_bytes = 1024
"#,
    );
    assert_eq!(
        parsed.media,
        MediaSettings {
            max_context_images: Some(2),
            media_hysteresis_slack: None,
            read_max_image_bytes: Some(1024),
            read_max_image_dimension: None,
            read_max_image_base64_bytes: None,
        }
    );
    assert_eq!(parsed.media.resolved_max_context_images(), 2);
    assert_eq!(parsed.media.resolved_read_max_image_bytes(), 1024);

    let defaults = MediaSettings::default();
    assert_eq!(defaults.resolved_max_context_images(), 5);
    assert_eq!(
        defaults.resolved_max_context_images(),
        DEFAULT_MAX_CONTEXT_IMAGES
    );
    assert_eq!(defaults.resolved_read_max_image_bytes(), 5 * 1024 * 1024);
    assert_eq!(
        defaults.resolved_read_max_image_bytes(),
        DEFAULT_READ_MAX_IMAGE_BYTES
    );
}

#[test]
fn load_paths_merges_retry_tools_and_media_layers() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
[retry]
max_retries = 4
initial_backoff_ms = 100
jitter = true

[tools]
default_timeout_ms = 5000

[tools.timeouts]
write = 400

[media]
max_context_images = 3
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[retry]
max_backoff_ms = 1500
jitter = false

[tools]
default_timeout_ms = 8000

[tools.timeouts]
bash = 50

[media]
read_max_image_bytes = 2048
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let retry = config.retry.resolved();
    assert_eq!(retry.max_retries, 4, "user value preserved");
    assert_eq!(retry.initial_backoff, Duration::from_millis(100));
    assert_eq!(retry.max_backoff, Duration::from_millis(1500));
    assert!(!retry.jitter, "project overlay wins");

    assert_eq!(config.tools.default_timeout_ms, Some(8000));
    assert_eq!(config.tools.timeouts.get("bash"), Some(&50));
    assert_eq!(
        config.tools.timeouts.get("write"),
        Some(&400),
        "per-tool maps merge instead of replacing"
    );
    assert_eq!(
        config.tools.resolve_timeout("grep"),
        Some(Duration::from_millis(8000))
    );

    assert_eq!(config.media.max_context_images, Some(3));
    assert_eq!(config.media.read_max_image_bytes, Some(2048));
    assert_eq!(config.media.resolved_max_context_images(), 3);
    assert_eq!(config.media.resolved_read_max_image_bytes(), 2048);
}

#[test]
fn permissions_parse_resolve_default_reasons_and_invalid_action() {
    let parsed = parse(
        r#"
[[permissions.rules]]
action = "allow"
tool = "bash"
command = "git *"

[[permissions.rules]]
action = "ask"
tool = "write"
path = "src/**"

[[permissions.rules]]
action = "deny"
tool = "bash"
argument_contains = "rm -rf"
reason = "blocked"
"#,
    );
    assert_eq!(parsed.permissions.rules.len(), 3);
    assert_eq!(
        parsed.permissions,
        PermissionsSettings {
            readonly_shell: None,
            rules: vec![
                PermissionRuleConfig {
                    action: "allow".to_string(),
                    tool: "bash".to_string(),
                    command: Some("git *".to_string()),
                    path: None,
                    workdir: None,
                    argument_contains: None,
                    reason: None,
                },
                PermissionRuleConfig {
                    action: "ask".to_string(),
                    tool: "write".to_string(),
                    command: None,
                    path: Some("src/**".to_string()),
                    workdir: None,
                    argument_contains: None,
                    reason: None,
                },
                PermissionRuleConfig {
                    action: "deny".to_string(),
                    tool: "bash".to_string(),
                    command: None,
                    path: None,
                    workdir: None,
                    argument_contains: Some("rm -rf".to_string()),
                    reason: Some("blocked".to_string()),
                },
            ],
        }
    );

    let rules = permission_rules(&parsed).unwrap();
    assert_eq!(
        rules,
        vec![
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("git *"),
            PermissionRule::new(
                "write",
                PermissionDecision::ask("rule requires approval: write")
            )
            .with_path("src/**"),
            PermissionRule::new("bash", PermissionDecision::deny("blocked"))
                .with_argument_contains("rm -rf"),
        ]
    );

    let default_deny: Config = toml::from_str(
        r#"
[[permissions.rules]]
action = "deny"
tool = "bash"
"#,
    )
    .unwrap();
    assert_eq!(
        permission_rules(&default_deny).unwrap(),
        vec![PermissionRule::new(
            "bash",
            PermissionDecision::deny("denied by rule: bash")
        )]
    );
    assert!(Config::default().permissions.rules.is_empty());

    let invalid: Config = toml::from_str(
        r#"
[[permissions.rules]]
action = "block"
tool = "bash"
"#,
    )
    .unwrap();
    let error = permission_rules(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error
            .message
            .contains("unknown permission rule action: block"),
        "{error}"
    );
}

#[test]
fn permissions_only_come_from_the_user_config_layer() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
[[permissions.rules]]
action = "allow"
tool = "bash"
command = "git *"
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[[permissions.rules]]
action = "deny"
tool = "*"
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.permissions.rules.len(), 1);
    assert_eq!(config.permissions.rules[0].action, "allow");
    assert_eq!(config.permissions.rules[0].tool, "bash");
    assert_eq!(
        config.permissions.rules[0].command.as_deref(),
        Some("git *")
    );
}

#[test]
fn ui_theme_comes_from_user_layer_and_validates_names() {
    let default = Config::default();
    assert_eq!(default.ui.theme, None);
    assert_eq!(resolved_ui_theme(&default).unwrap(), None);

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "[ui]\ntheme = \"light\"\n").unwrap();
    std::fs::write(&project_path, "[ui]\ntheme = \"dark\"\n").unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.ui.theme.as_deref(), Some("light"));
    assert_eq!(
        resolved_ui_theme(&config).unwrap().as_deref(),
        Some("light")
    );

    // A project file with [ui] still parses, but the project layer can never
    // set or override the user's UI preferences.
    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert_eq!(project_only.ui.theme, None);
    assert_eq!(resolved_ui_theme(&project_only).unwrap(), None);

    for raw in ["  LIGHT ", "\tAuto\n"] {
        let parsed: Config =
            toml::from_str(&format!("[ui]\ntheme = \"{}\"\n", raw.escape_debug())).unwrap();
        let expected = raw.trim().to_ascii_lowercase();
        assert_eq!(
            resolved_ui_theme(&parsed).unwrap(),
            Some(expected),
            "raw={raw:?}"
        );
    }
    for theme in [
        "dark",
        "light",
        "auto",
        "solarized",
        "solarized-dark",
        "ocean_v2",
    ] {
        let parsed: Config = toml::from_str(&format!("[ui]\ntheme = \"{theme}\"\n")).unwrap();
        assert_eq!(resolved_ui_theme(&parsed).unwrap().as_deref(), Some(theme));
    }
    let mixed_custom: Config = toml::from_str("[ui]\ntheme = \"  Ocean-Dark \"\n").unwrap();
    assert_eq!(
        resolved_ui_theme(&mixed_custom).unwrap().as_deref(),
        Some("Ocean-Dark")
    );

    for bad in ["", "   ", "bad theme", "../escape", "line\nbreak"] {
        let invalid: Config =
            toml::from_str(&format!("[ui]\ntheme = \"{}\"\n", bad.escape_debug())).unwrap();
        let error = resolved_ui_theme(&invalid).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "bad={bad:?}");
        assert!(
            error.message.contains("invalid ui theme:"),
            "bad={bad:?}, err={error}"
        );
    }
}

#[test]
fn ui_mode_comes_from_user_layer_and_validates_names() {
    let default = Config::default();
    assert_eq!(default.ui.mode, None);
    assert_eq!(resolved_ui_mode(&default).unwrap(), None);

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "[ui]\nmode = \"inline\"\n").unwrap();
    std::fs::write(&project_path, "[ui]\nmode = \"fullscreen\"\n").unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.ui.mode.as_deref(), Some("inline"));
    assert_eq!(
        resolved_ui_mode(&config).unwrap().as_deref(),
        Some("inline")
    );

    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert_eq!(project_only.ui.mode, None);
    assert_eq!(resolved_ui_mode(&project_only).unwrap(), None);

    for raw in ["fullscreen", "  INLINE ", "auto", "\tAuto\n"] {
        let parsed: Config =
            toml::from_str(&format!("[ui]\nmode = \"{}\"\n", raw.escape_debug())).unwrap();
        let expected = match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => None,
            other => Some(other.to_string()),
        };
        assert_eq!(resolved_ui_mode(&parsed).unwrap(), expected, "raw={raw:?}");
    }
    let invalid: Config = toml::from_str("[ui]\nmode = \"split\"\n").unwrap();
    let error = resolved_ui_mode(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown ui mode: split"), "{error}");
}

#[test]
fn ui_mouse_comes_from_user_layer_and_validates_modes() {
    let default = Config::default();
    assert_eq!(default.ui.mouse, None);
    assert_eq!(default.ui.copy_on_select, None);
    assert_eq!(
        resolved_ui_mouse(&default).unwrap(),
        MouseSettings::default()
    );

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "[ui]\nmouse = \"on\"\ncopy_on_select = true\n").unwrap();
    std::fs::write(
        &project_path,
        "[ui]\nmouse = \"off\"\ncopy_on_select = false\n",
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.ui.mouse.as_deref(), Some("on"));
    assert_eq!(config.ui.copy_on_select, Some(true));
    assert_eq!(
        resolved_ui_mouse(&config).unwrap(),
        MouseSettings::default()
            .with_mode(MouseMode::On)
            .with_copy_on_select(true)
    );

    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert_eq!(project_only.ui.mouse, None);
    assert_eq!(project_only.ui.copy_on_select, None);
    assert_eq!(
        resolved_ui_mouse(&project_only).unwrap(),
        MouseSettings::default(),
        "project [ui] mouse settings must be ignored"
    );

    let cases = [
        ("auto", MouseMode::Auto),
        ("  ON ", MouseMode::On),
        ("enabled", MouseMode::On),
        ("true", MouseMode::On),
        ("off", MouseMode::Off),
        ("disabled", MouseMode::Off),
        ("false", MouseMode::Off),
    ];
    for (raw, mode) in cases {
        let parsed: Config =
            toml::from_str(&format!("[ui]\nmouse = \"{}\"\n", raw.escape_debug())).unwrap();
        assert_eq!(
            resolved_ui_mouse(&parsed).unwrap(),
            MouseSettings::default().with_mode(mode),
            "raw={raw:?}"
        );
    }

    let copy_only: Config = toml::from_str("[ui]\ncopy_on_select = true\n").unwrap();
    assert_eq!(
        resolved_ui_mouse(&copy_only).unwrap(),
        MouseSettings::default().with_copy_on_select(true)
    );
    let invalid: Config = toml::from_str("[ui]\nmouse = \"  BOGUS \"\n").unwrap();
    let error = resolved_ui_mouse(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown ui mouse: bogus"), "{error}");
    assert!(toml::from_str::<Config>("[ui]\ncopy_on_select = \"yes\"\n").is_err());
}

#[test]
fn ui_notifications_come_from_user_layer_and_validate_names() {
    let default = Config::default();
    assert_eq!(
        resolved_ui_notifications(&default).unwrap(),
        NotificationSettings::default()
    );
    assert_eq!(
        resolved_ui_notifications(&default).unwrap(),
        NotificationSettings {
            mode: NotificationMode::Auto,
            condition: NotificationCondition::Unfocused,
            method: NotificationMethodSetting::Auto,
            passthrough: NotificationPassthrough::Auto,
            title_prefix: None,
        }
    );

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        "[ui.notifications]\nmode = \"off\"\ncondition = \"always\"\nmethod = \"osc9\"\npassthrough = \"on\"\n",
    )
    .unwrap();
    std::fs::write(
        &project_path,
        "[ui.notifications]\nmode = \"auto\"\ncondition = \"unfocused\"\nmethod = \"bel\"\npassthrough = \"off\"\n",
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let resolved = resolved_ui_notifications(&config).unwrap();
    assert_eq!(resolved.mode, NotificationMode::Off);
    assert_eq!(resolved.condition, NotificationCondition::Always);
    assert_eq!(resolved.method, NotificationMethodSetting::Osc9);
    assert_eq!(resolved.passthrough, NotificationPassthrough::On);

    // Project [ui] is still ignored: the project file parses but cannot set
    // notification preferences.
    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(project_only.ui.notifications.is_empty());
    assert_eq!(
        resolved_ui_notifications(&project_only).unwrap(),
        NotificationSettings::default()
    );

    for raw in ["  OFF ", "\tAuto\n", "enabled"] {
        let parsed = parse(&format!(
            "[ui.notifications]\nmode = \"{}\"\n",
            raw.escape_debug()
        ));
        let expected = match raw.trim().to_ascii_lowercase().as_str() {
            "off" => NotificationMode::Off,
            _ => NotificationMode::Auto,
        };
        assert_eq!(
            resolved_ui_notifications(&parsed).unwrap().mode,
            expected,
            "raw={raw:?}"
        );
    }
    for raw in [" OSC777 ", "\tOsc9\n", "bel", "auto"] {
        let parsed = parse(&format!(
            "[ui.notifications]\nmethod = \"{}\"\n",
            raw.escape_debug()
        ));
        let expected = match raw.trim().to_ascii_lowercase().as_str() {
            "osc777" => NotificationMethodSetting::Osc777,
            "osc9" => NotificationMethodSetting::Osc9,
            "bel" => NotificationMethodSetting::Bel,
            _ => NotificationMethodSetting::Auto,
        };
        assert_eq!(
            resolved_ui_notifications(&parsed).unwrap().method,
            expected,
            "raw={raw:?}"
        );
    }

    for (body, needle) in [
        ("mode = \"bogus\"", "unknown ui notifications mode: bogus"),
        (
            "condition = \"focused\"",
            "unknown ui notifications condition: focused",
        ),
        (
            "method = \"osc99\"",
            "unknown ui notifications method: osc99",
        ),
        (
            "passthrough = \"maybe\"",
            "unknown ui notifications passthrough: maybe",
        ),
    ] {
        let parsed = parse(&format!("[ui.notifications]\n{body}\n"));
        let error = resolved_ui_notifications(&parsed).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains(needle), "{error}");
    }
}

#[test]
fn tools_active_groups_parse_merge_and_validate() {
    let user = parse(
        r#"
[tools]
active_groups = ["files"]
"#,
    );
    assert_eq!(user.tools.active_groups, Some(vec!["files".to_string()]));
    assert_eq!(ToolsSettings::default().active_groups, None);
    validate_tool_groups(&user).unwrap();

    let project = parse(
        r#"
[tools]
active_groups = ["shell", "files"]
"#,
    );
    let merged = user.merged_with(&project);
    assert_eq!(
        merged.tools.active_groups,
        Some(vec!["shell".to_string(), "files".to_string()])
    );

    let timeout_only = parse(
        r#"
[tools]
default_timeout_ms = 1000
"#,
    );
    let inherited = user.merged_with(&timeout_only);
    assert_eq!(
        inherited.tools.active_groups,
        Some(vec!["files".to_string()])
    );

    let invalid = parse(
        r#"
[tools]
active_groups = ["files", "bogus"]
"#,
    );
    let error = validate_tool_groups(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("unknown tool group: bogus"),
        "{error}"
    );
}

#[test]
fn ui_keymap_resolves_overrides_and_ignores_project_layer() {
    let default = parse("");
    assert_eq!(resolved_ui_keymap(&default).unwrap(), default_keymap());

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
[ui.keymap.global]
help = ["f1", "f5"]

[ui.keymap.composer]
submit = []

[ui.keymap.palette]
palette_accept = "enter"
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[ui.keymap.global]
toggle_tools = "ctrl+k"
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let keymap = resolved_ui_keymap(&config).unwrap();
    let global = [Context::Global, Context::Composer, Context::Transcript];
    let f5 = parse_key("f5").unwrap();
    assert_eq!(keymap.resolve(&global, f5), Some(Action::Help));
    assert_eq!(
        keymap.resolve(&global, KeyStroke::ctrl('o')),
        Some(Action::ToggleTools),
        "project [ui.keymap] must be ignored"
    );
    assert_eq!(
        keymap.resolve(&global, KeyStroke::ctrl('k')),
        None,
        "project [ui.keymap] must be ignored"
    );
    let enter = parse_key("enter").unwrap();
    assert_eq!(
        keymap.binding(Context::Composer, enter),
        Some(BindingTarget::Unbind)
    );
    assert_eq!(keymap.resolve(&global, enter), None);
    assert_eq!(
        keymap.resolve(&[Context::Palette], parse_key("tab").unwrap()),
        None,
        "palette_accept override replaces its default Tab alias"
    );
    assert_eq!(
        keymap.resolve(&[Context::Palette], enter),
        Some(Action::PaletteAccept)
    );

    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(project_only.ui.keymap.is_empty());
    assert_eq!(resolved_ui_keymap(&project_only).unwrap(), default_keymap());

    let cases = [
        (
            "[ui.keymap.composer]\nsubmit = \"enter space\"\n",
            "ui.keymap.composer.submit",
        ),
        (
            "[ui.keymap.global]\nhelp = \"ctrl+c\"\n",
            "ui.keymap.global.help",
        ),
        ("[ui.keymap.global]\nquit = []\n", "ui.keymap.global.quit"),
        (
            "[ui.keymap.global]\nbogus = \"f2\"\n",
            "ui.keymap.global.bogus",
        ),
        ("[ui.keymap.bogus]\nhelp = \"f2\"\n", "ui.keymap.bogus"),
        (
            "[ui.keymap.global]\ntoggle_tools = \"ctrl+k\"\ntoggle_thinking = \"ctrl+k\"\n",
            "ui.keymap.global",
        ),
    ];
    for (body, path) in cases {
        let parsed = parse(body);
        let error = resolved_ui_keymap(&parsed).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains(path), "body={body}\n{error}");
    }

    let unknown_field = dir.path().join("unknown.toml");
    std::fs::write(&unknown_field, "[ui]\nbogus = true\n").unwrap();
    let error = Config::load_paths(Some(&unknown_field), None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown field"), "{error}");
}

#[test]
fn top_level_cache_retention_round_trips_merges_and_forwards_to_runtime_config() {
    use loom_providers::CacheRetention;

    assert_eq!(Config::default().cache_retention, None);
    assert_eq!(Config::default().runtime_config().cache_retention, None);

    let parsed = parse("cache_retention = \"long\"\n");
    assert_eq!(parsed.cache_retention, Some(CacheRetention::Long));
    assert_eq!(
        parsed.runtime_config().cache_retention,
        Some(CacheRetention::Long)
    );

    let serialized = toml::to_string(&parsed).unwrap();
    let reparsed: Config = toml::from_str(&serialized).unwrap();
    assert_eq!(reparsed.cache_retention, Some(CacheRetention::Long));

    let user = parse("cache_retention = \"short\"\n");
    let overlay_none = parse("");
    assert_eq!(
        user.merged_with(&overlay_none).cache_retention,
        Some(CacheRetention::Short),
        "omitted overlay must preserve user cache_retention"
    );
    let overlay_override = parse("cache_retention = \"none\"\n");
    assert_eq!(
        user.merged_with(&overlay_override).cache_retention,
        Some(CacheRetention::None),
        "explicit overlay must win over user cache_retention"
    );
}
