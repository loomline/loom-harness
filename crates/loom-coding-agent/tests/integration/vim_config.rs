use loom_coding_agent::config::{Config, resolved_ui_vim};
use loom_core::ErrorKind;
use loom_tui::VimSettings;

fn parse(toml_str: &str) -> Config {
    toml::from_str(toml_str).expect("valid config TOML")
}

#[test]
fn vim_defaults_disabled_without_escape_sequence() {
    let config = Config::default();
    assert_eq!(config.ui.vim, None);
    assert_eq!(config.ui.vim_escape, None);
    assert_eq!(
        resolved_ui_vim(&config).unwrap(),
        VimSettings {
            enabled: false,
            escape_sequence: None,
        }
    );
}

#[test]
fn vim_settings_parse_and_resolve() {
    let parsed = parse(
        r#"
[ui]
vim = true
vim_escape = "jj"
"#,
    );
    assert_eq!(parsed.ui.vim, Some(true));
    assert_eq!(parsed.ui.vim_escape.as_deref(), Some("jj"));
    assert_eq!(
        resolved_ui_vim(&parsed).unwrap(),
        VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string()))
    );

    let disabled = parse("[ui]\nvim = false\nvim_escape = \" jk \"\n");
    assert_eq!(
        resolved_ui_vim(&disabled).unwrap(),
        VimSettings::enabled(false).with_escape_sequence(Some("jk".to_string()))
    );

    let invalid_type = toml::from_str::<Config>("[ui]\nvim = \"yes\"\n");
    assert!(invalid_type.is_err());
}

#[test]
fn invalid_vim_escape_values_produce_config_errors() {
    for (raw, toml_literal) in [
        ("empty", "\"\""),
        ("one char", "\"j\""),
        ("three chars", "\"jjj\""),
        ("whitespace inside", "\"j j\""),
        ("control newline", "\"j\\n\""),
    ] {
        let config = parse(&format!("[ui]\nvim = true\nvim_escape = {toml_literal}\n"));
        let error = resolved_ui_vim(&config).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "{raw}: {error}");
        assert!(
            error.message.contains("vim_escape"),
            "{raw}: {}",
            error.message
        );
    }
    for valid in ["jj", "jk", "fd", "  jj  "] {
        let config = parse(&format!("[ui]\nvim_escape = \"{valid}\"\n"));
        let resolved = resolved_ui_vim(&config).unwrap();
        assert!(resolved.escape_sequence.is_some(), "valid={valid:?}");
    }
}

#[test]
fn vim_settings_come_from_user_layer_only() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "[ui]\nvim = false\nvim_escape = \"jk\"\n").unwrap();
    std::fs::write(&project_path, "[ui]\nvim = true\nvim_escape = \"jj\"\n").unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.ui.vim, Some(false));
    assert_eq!(config.ui.vim_escape.as_deref(), Some("jk"));
    assert_eq!(
        resolved_ui_vim(&config).unwrap(),
        VimSettings::enabled(false).with_escape_sequence(Some("jk".to_string()))
    );

    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert_eq!(project_only.ui.vim, None);
    assert_eq!(project_only.ui.vim_escape, None);
    assert_eq!(
        resolved_ui_vim(&project_only).unwrap(),
        VimSettings::default()
    );

    let user_only = Config::load_paths(None, Some(&user_path)).unwrap();
    assert_eq!(user_only.ui.vim, Some(false));
    assert_eq!(user_only.ui.vim_escape.as_deref(), Some("jk"));
}
