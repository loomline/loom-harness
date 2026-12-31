use super::*;

fn env_with(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    move |key: &str| {
        pairs
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.clone())
    }
}

#[test]
fn mode_parse_is_case_insensitive_and_trimmed() {
    assert_eq!(ThemeMode::parse("dark"), Some(ThemeMode::Dark));
    assert_eq!(ThemeMode::parse("LIGHT"), Some(ThemeMode::Light));
    assert_eq!(ThemeMode::parse(" Auto "), Some(ThemeMode::Auto));
    assert_eq!(ThemeMode::parse("midnight"), None);
    assert_eq!(ThemeMode::parse(""), None);
    assert_eq!(ThemeMode::default(), ThemeMode::Auto);
    assert_eq!(ThemeMode::Dark.as_str(), "dark");
    assert_eq!(ThemeMode::Light.as_str(), "light");
    assert_eq!(ThemeMode::Auto.as_str(), "auto");
}

#[test]
fn palettes_are_distinct() {
    let dark = Theme::dark();
    let light = Theme::light();
    assert_ne!(dark, light);
    assert_ne!(dark.base, light.base);
    assert_ne!(dark.accent, light.accent);
    assert_ne!(dark.selection, light.selection);
    assert_ne!(dark.code_block, light.code_block);
}

#[test]
fn resolve_precedence() {
    assert_eq!(
        Theme::resolve(ThemeMode::Dark, Some(Background::Light)),
        Theme::dark()
    );
    assert_eq!(
        Theme::resolve(ThemeMode::Light, Some(Background::Dark)),
        Theme::light()
    );
    assert_eq!(
        Theme::resolve(ThemeMode::Auto, Some(Background::Dark)),
        Theme::dark()
    );
    assert_eq!(
        Theme::resolve(ThemeMode::Auto, Some(Background::Light)),
        Theme::light()
    );
    assert_eq!(Theme::resolve(ThemeMode::Auto, None), Theme::dark());
}

#[test]
fn colorfgbg_detection() {
    assert_eq!(
        detect_background_from_env(&env_with(&[("COLORFGBG", "15;0")])),
        Some(Background::Dark)
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("COLORFGBG", "0;7")])),
        Some(Background::Light)
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("COLORFGBG", "0;15")])),
        Some(Background::Light)
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("COLORFGBG", "0;99")])),
        None
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("COLORFGBG", "garbage")])),
        None
    );
}

#[test]
fn term_background_detection_and_fallback() {
    assert_eq!(
        detect_background_from_env(&env_with(&[("TERM_BACKGROUND", "light")])),
        Some(Background::Light)
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("TERM_BACKGROUND", " DARK ")])),
        Some(Background::Dark)
    );
    assert_eq!(
        detect_background_from_env(&env_with(&[("TERM_BACKGROUND", "unknown")])),
        None
    );
    assert_eq!(detect_background_from_env(&env_with(&[])), None);
    // COLORFGBG wins over TERM_BACKGROUND when both are present.
    assert_eq!(
        detect_background_from_env(&env_with(&[
            ("COLORFGBG", "0;0"),
            ("TERM_BACKGROUND", "light")
        ])),
        Some(Background::Dark)
    );
    // Invalid COLORFGBG falls through to TERM_BACKGROUND.
    assert_eq!(
        detect_background_from_env(&env_with(&[
            ("COLORFGBG", "garbage"),
            ("TERM_BACKGROUND", "light")
        ])),
        Some(Background::Light)
    );
}

#[test]
fn osc11_parser_handles_white_black_and_threshold() {
    assert_eq!(
        parse_osc11_background("\x1b]11;rgb:ffff/ffff/ffff\x07"),
        Some(Background::Light)
    );
    assert_eq!(
        parse_osc11_background("\x1b]11;rgb:0000/0000/0000\x1b\\"),
        Some(Background::Dark)
    );
    assert_eq!(
        parse_osc11_background("rgb:ffff/ffff/ffff"),
        Some(Background::Light)
    );
    assert_eq!(
        parse_osc11_background("rgb:00/00/00"),
        Some(Background::Dark)
    );
    assert_eq!(
        parse_osc11_background("rgb:ff/ff/ff"),
        Some(Background::Light)
    );
    // 0x3333 is well below the luminance threshold; 0xcccc is above.
    assert_eq!(
        parse_osc11_background("rgb:3333/3333/3333"),
        Some(Background::Dark)
    );
    assert_eq!(
        parse_osc11_background("rgb:cccc/cccc/cccc"),
        Some(Background::Light)
    );
    assert_eq!(
        parse_osc11_background("rgb:8080/8080/8080"),
        Some(Background::Light)
    );
    assert_eq!(
        parse_osc11_background("rgb:7f7f/7f7f/7f7f"),
        Some(Background::Dark)
    );
}

#[test]
fn osc11_parser_rejects_malformed_and_truncated_replies() {
    assert_eq!(parse_osc11_background(""), None);
    assert_eq!(parse_osc11_background("\x1b]11;rgb:ffff/ffff\x07"), None);
    assert_eq!(
        parse_osc11_background("\x1b]11;rgb:fff/ffff/ffff\x07"),
        None
    );
    assert_eq!(parse_osc11_background("rgb:ffff/ffff/ffff/ffff"), None);
    assert_eq!(parse_osc11_background("rgb:gggg/ffff/ffff"), None);
    assert_eq!(
        parse_osc11_background("\x1b]11;rgba:ffff/ffff/ffff\x07"),
        None
    );
    assert_eq!(parse_osc11_background("not a color"), None);
}

#[test]
fn resolve_theme_auto_uses_env_without_probe() {
    let env = env_with(&[("TERM_BACKGROUND", "light")]);
    assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::light());
    let env = env_with(&[("COLORFGBG", "15;0")]);
    assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::dark());
    let env = env_with(&[]);
    assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::dark());
    let env = env_with(&[("TERM_BACKGROUND", "light")]);
    assert_eq!(resolve_theme(ThemeMode::Dark, &env, false), Theme::dark());
    assert_eq!(resolve_theme(ThemeMode::Light, &env, false), Theme::light());
}

#[test]
fn is_light_matches_palette_background_luminance() {
    assert!(!Theme::dark().is_light());
    assert!(Theme::light().is_light());
    let mut theme = Theme::dark();
    theme.base.bg = Some(Color::Rgb(9, 9, 9));
    assert!(!theme.is_light());
    theme.base.bg = Some(Color::Rgb(250, 250, 250));
    assert!(theme.is_light());
    theme.base.bg = None;
    assert!(!theme.is_light());
    assert!(
        Theme::light()
            .adapt_for_color_depth(ColorDepth::Ansi256)
            .is_light()
    );
    assert!(
        !Theme::dark()
            .adapt_for_color_depth(ColorDepth::Ansi256)
            .is_light()
    );
    assert!(
        Theme::light()
            .adapt_for_color_depth(ColorDepth::Ansi16)
            .is_light()
    );
    assert!(
        !Theme::dark()
            .adapt_for_color_depth(ColorDepth::Ansi16)
            .is_light()
    );
}

#[test]
fn adapt_for_color_depth_strips_or_downsamples_every_style() {
    let plain = Theme::dark().adapt_for_color_depth(ColorDepth::None);
    assert_eq!(plain, Theme::plain());
    assert_eq!(plain.color_depth, ColorDepth::None);
    for style in [
        plain.base,
        plain.dim,
        plain.accent,
        plain.user,
        plain.assistant,
        plain.thinking,
        plain.tool,
        plain.success,
        plain.warning,
        plain.error,
        plain.border,
        plain.selection,
        plain.footer,
        plain.status,
        plain.code_block,
        plain.code_inline,
        plain.link,
        plain.tool_diff_add,
        plain.tool_diff_del,
    ] {
        assert_eq!(style.fg, None);
        assert_eq!(style.bg, None);
        assert_eq!(style.underline_color, None);
    }
    assert!(plain.accent.add_modifier.contains(Modifier::BOLD));
    assert!(plain.selection.add_modifier.contains(Modifier::REVERSED));

    let c256 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi256);
    assert_eq!(c256.color_depth, ColorDepth::Ansi256);
    assert!(matches!(c256.base.fg, Some(Color::Indexed(_))));
    assert!(matches!(c256.accent.fg, Some(Color::Indexed(_))));

    let c16 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi16);
    assert_eq!(c16.color_depth, ColorDepth::Ansi16);
    assert!(!matches!(
        c16.base.fg,
        Some(Color::Rgb(_, _, _) | Color::Indexed(_))
    ));
    assert!(!matches!(
        c16.tool_diff_add.fg,
        Some(Color::Rgb(_, _, _) | Color::Indexed(_))
    ));

    let env = env_with(&[("NO_COLOR", "1")]);
    assert_eq!(resolve_theme(ThemeMode::Dark, &env, false), Theme::plain());
    assert_eq!(resolve_theme(ThemeMode::Light, &env, false), Theme::plain());
    assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::plain());
}
