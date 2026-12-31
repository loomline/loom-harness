use super::*;

#[test]
fn synchronized_frame_writes_markers_on_success() {
    let mut writer = Vec::new();
    let result: Result<(), &str> = synchronized_frame(&mut writer, || Ok(()));
    assert_eq!(result, Ok(()));
    let mut expected = Vec::new();
    expected.extend_from_slice(SYNC_BEGIN);
    expected.extend_from_slice(SYNC_END);
    assert_eq!(writer, expected);
}

#[test]
fn synchronized_frame_writes_end_marker_on_error() {
    let mut writer = Vec::new();
    let result: Result<(), &str> = synchronized_frame(&mut writer, || Err("draw failed"));
    assert_eq!(result, Err("draw failed"));
    let mut expected = Vec::new();
    expected.extend_from_slice(SYNC_BEGIN);
    expected.extend_from_slice(SYNC_END);
    assert_eq!(writer, expected);
}

#[test]
fn mouse_capture_only_enabled_for_fullscreen_capable_profile() {
    let mut profile = CapabilityProfile {
        mouse_reporting: true,
        ..CapabilityProfile::default()
    };
    assert!(should_enable_mouse(TerminalMode::Fullscreen, &profile));
    assert!(!should_enable_mouse(TerminalMode::Inline, &profile));
    profile.mouse_reporting = false;
    assert!(!should_enable_mouse(TerminalMode::Fullscreen, &profile));
    // crossterm routes mouse capture through the WinAPI console mode on
    // Windows instead of emitting escape sequences, so queueing the
    // command there produces no bytes.
    #[cfg(not(windows))]
    {
        let enable = mouse_capture_bytes(true);
        let disable = mouse_capture_bytes(false);
        assert!(!enable.is_empty());
        assert!(!disable.is_empty());
        assert_ne!(enable, disable);
    }
    #[cfg(windows)]
    {
        assert!(mouse_capture_bytes(true).is_empty());
        assert!(mouse_capture_bytes(false).is_empty());
    }
}

#[test]
fn kitty_keyboard_requires_local_tty_without_mux_or_ssh() {
    let mut profile = CapabilityProfile {
        is_tty: true,
        kitty_keyboard: true,
        ..CapabilityProfile::default()
    };
    assert!(should_enable_kitty_keyboard(&profile));

    profile.ssh = true;
    assert!(!should_enable_kitty_keyboard(&profile));
    profile.ssh = false;

    profile.multiplexer = Some(Multiplexer::Tmux);
    assert!(!should_enable_kitty_keyboard(&profile));
    profile.multiplexer = None;

    profile.is_tty = false;
    assert!(!should_enable_kitty_keyboard(&profile));
    profile.is_tty = true;

    profile.kitty_keyboard = false;
    assert!(!should_enable_kitty_keyboard(&profile));

    #[cfg(not(windows))]
    {
        let push = keyboard_enhancement_bytes(true);
        let pop = keyboard_enhancement_bytes(false);
        assert!(!push.is_empty());
        assert!(!pop.is_empty());
        assert_ne!(push, pop);
    }
    #[cfg(windows)]
    {
        assert!(keyboard_enhancement_bytes(true).is_empty());
        assert!(keyboard_enhancement_bytes(false).is_empty());
    }
}

#[test]
fn active_flag_transitions_are_idempotent() {
    let mut flag = ActiveFlag::default();
    assert!(!flag.is_active());
    assert!(!flag.deactivate());
    assert!(flag.activate());
    assert!(!flag.activate());
    assert!(flag.is_active());
    assert!(flag.deactivate());
    assert!(!flag.deactivate());
    assert!(!flag.is_active());
}

#[test]
fn screen_transitions_manage_per_screen_kitty_stack_and_image_delete() {
    let pop = keyboard_enhancement_bytes(false);
    let push = keyboard_enhancement_bytes(true);
    let enter_alt = b"\x1b[?1049h";
    let leave_alt = b"\x1b[?1049l";
    let delete_img = image::encode_delete_image(InlineImageProtocol::Kitty).unwrap();

    let to_alt = build_main_to_alt_bytes(Vec::new(), Some(delete_img), true, false, true);
    let pop_pos = to_alt.windows(pop.len()).position(|w| w == pop).unwrap();
    let enter_pos = to_alt
        .windows(enter_alt.len())
        .position(|w| w == enter_alt)
        .unwrap();
    let push_pos = to_alt.windows(push.len()).position(|w| w == push).unwrap();
    assert!(pop_pos < enter_pos, "pop main stack before entering alt");
    assert!(enter_pos < push_pos, "push alt stack after entering alt");

    let cleanup = build_main_to_alt_cleanup_bytes(false, true, true);
    let c_pop = cleanup.windows(pop.len()).position(|w| w == pop).unwrap();
    let c_leave = cleanup
        .windows(leave_alt.len())
        .position(|w| w == leave_alt)
        .unwrap();
    let c_push = cleanup.windows(push.len()).position(|w| w == push).unwrap();
    assert!(c_pop < c_leave, "cleanup pops alt stack before leaving alt");
    assert!(
        c_leave < c_push,
        "cleanup restores main stack after leaving alt"
    );

    let to_main = build_alt_to_main_bytes(Some(delete_img), false, true, true);
    let del_pos = to_main
        .windows(delete_img.len())
        .position(|w| w == delete_img.as_bytes())
        .unwrap();
    let pop_pos = to_main.windows(pop.len()).position(|w| w == pop).unwrap();
    let leave_pos = to_main
        .windows(leave_alt.len())
        .position(|w| w == leave_alt)
        .unwrap();
    let push_pos = to_main.windows(push.len()).position(|w| w == push).unwrap();
    assert!(del_pos < leave_pos, "delete image before leaving alt");
    assert!(pop_pos < leave_pos, "pop alt stack before leaving alt");
    assert!(leave_pos < push_pos, "push main stack after leaving alt");
}

#[test]
fn fullscreen_disables_iterm2_images_and_suppresses_osc133_with_osc7501() {
    assert_eq!(
        fullscreen_image_protocol(TerminalMode::Fullscreen, InlineImageProtocol::Kitty),
        InlineImageProtocol::Kitty
    );
    assert_eq!(
        fullscreen_image_protocol(TerminalMode::Fullscreen, InlineImageProtocol::Iterm2),
        InlineImageProtocol::None
    );
    assert_eq!(
        fullscreen_image_protocol(TerminalMode::Inline, InlineImageProtocol::Kitty),
        InlineImageProtocol::None
    );

    let mut profile = CapabilityProfile {
        osc133_prompt_zones: true,
        osc7501_status: true,
        ..CapabilityProfile::default()
    };
    assert!(!should_emit_osc133(&profile));
    profile.osc7501_status = false;
    assert!(should_emit_osc133(&profile));
}

#[test]
fn welcome_image_transition_redraws_on_content_change_in_same_buffer() {
    let png_a = b"png-content-a";
    let png_b = b"png-content-b";
    let key_a = welcome_image_key((2, 3, 10, 5), png_a, InlineImageProtocol::Kitty);
    let key_b = welcome_image_key((2, 3, 10, 5), png_b, InlineImageProtocol::Kitty);
    assert_ne!(key_a, key_b);

    let mut bytes = b"TEXT".to_vec();
    assert!(append_welcome_image_transition(
        &mut bytes,
        Some(key_a),
        Some((key_b, png_b))
    ));
    let text = String::from_utf8(bytes).unwrap();
    let delete_seq = image::encode_delete_image(InlineImageProtocol::Kitty).unwrap();
    assert!(text.starts_with("TEXT"));
    assert!(text.contains(delete_seq));
    assert!(text.contains("\x1b_Ga=T,f=100"));

    let mut unchanged = b"TEXT".to_vec();
    assert!(!append_welcome_image_transition(
        &mut unchanged,
        Some(key_b),
        Some((key_b, png_b))
    ));
    assert_eq!(unchanged, b"TEXT");
}

#[test]
fn modify_other_keys_fallback_only_when_kitty_disabled() {
    let mut profile = CapabilityProfile {
        is_tty: true,
        kitty_keyboard: false,
        modify_other_keys: true,
        ..CapabilityProfile::default()
    };
    assert!(should_enable_modify_other_keys(&profile));

    profile.kitty_keyboard = true;
    assert!(!should_enable_modify_other_keys(&profile));

    profile.kitty_keyboard = false;
    profile.modify_other_keys = false;
    assert!(!should_enable_modify_other_keys(&profile));

    profile.modify_other_keys = true;
    profile.is_tty = false;
    assert!(!should_enable_modify_other_keys(&profile));
}

#[test]
fn dec2031_requires_tty_and_profile_flag() {
    let mut profile = CapabilityProfile {
        is_tty: true,
        dec2031_color_scheme: true,
        ..CapabilityProfile::default()
    };
    assert!(should_enable_dec2031(&profile));

    profile.dec2031_color_scheme = false;
    assert!(!should_enable_dec2031(&profile));

    profile.dec2031_color_scheme = true;
    profile.is_tty = false;
    assert!(!should_enable_dec2031(&profile));
}
