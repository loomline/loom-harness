use std::io::Write;
use std::sync::{Arc, Mutex};

use loom_app_client::{AgentEndReason, InteractionKind};
use loom_tui::{
    AppNotification, Capability, CapabilityProfile, ControlOutcome, EmittedControl, FocusState,
    Multiplexer, NotificationCondition, NotificationContext, NotificationMethod,
    NotificationMethodSetting, NotificationMode, NotificationPassthrough, NotificationPolicy,
    NotificationSettings, NotificationTrigger, RejectReason, TerminalOutput, resolve_notifications,
};

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().expect("buffer poisoned").clone()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("buffer poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn conservative_profile() -> CapabilityProfile {
    CapabilityProfile {
        is_tty: true,
        ..CapabilityProfile::default()
    }
}

fn full_profile() -> CapabilityProfile {
    CapabilityProfile {
        is_tty: true,
        synchronized_output: true,
        alternate_screen: true,
        clipboard_osc52: true,
        notify_osc9: true,
        notify_osc777: true,
        notify_bel: true,
        mouse_reporting: true,
        focus_reporting: true,
        passthrough: true,
        ..CapabilityProfile::default()
    }
}

fn approval(id: &str, tool: &str, reason: Option<&str>) -> NotificationTrigger {
    NotificationTrigger::Interaction {
        id: id.to_string(),
        kind: InteractionKind::ToolApproval {
            call_id: format!("call-{id}"),
            tool_name: tool.to_string(),
            arguments: serde_json::json!({}),
            reason: reason.map(str::to_string),
            annotations: Default::default(),
        },
    }
}

fn context(focus: FocusState) -> NotificationContext {
    NotificationContext::active("/work/ws", Some("demo".to_string()), focus)
}

#[test]
fn settings_defaults_and_serde_are_stable() {
    let defaults = NotificationSettings::default();
    assert_eq!(defaults.mode, NotificationMode::Auto);
    assert_eq!(defaults.condition, NotificationCondition::Unfocused);
    assert_eq!(defaults.method, NotificationMethodSetting::Auto);
    assert_eq!(defaults.passthrough, NotificationPassthrough::Auto);
    assert_eq!(defaults.title_prefix, None);

    let empty: NotificationSettings = serde_json::from_str("{}").expect("empty settings");
    assert_eq!(empty, defaults);

    let parsed: NotificationSettings = serde_json::from_str(
        r#"{"mode":"off","condition":"always","method":"osc777","passthrough":"on"}"#,
    )
    .expect("full settings");
    assert_eq!(parsed.mode, NotificationMode::Off);
    assert_eq!(parsed.condition, NotificationCondition::Always);
    assert_eq!(parsed.method, NotificationMethodSetting::Osc777);
    assert_eq!(parsed.passthrough, NotificationPassthrough::On);
    let encoded = serde_json::to_string(&parsed).expect("serialize");
    let roundtrip: NotificationSettings = serde_json::from_str(&encoded).expect("roundtrip");
    assert_eq!(roundtrip, parsed);

    let partial: NotificationSettings =
        serde_json::from_str(r#"{"method":"bel"}"#).expect("partial");
    assert_eq!(partial.method, NotificationMethodSetting::Bel);
    assert_eq!(partial.mode, NotificationMode::Auto);

    let prefixed: NotificationSettings =
        serde_json::from_str(r#"{"mode":"auto","title_prefix":"host"}"#)
            .expect("prefixed settings");
    assert_eq!(prefixed.title_prefix.as_deref(), Some("host"));
}

#[test]
fn host_title_prefix_is_applied_by_policy() {
    let mut policy = NotificationPolicy::new(
        NotificationSettings::default()
            .with_condition(NotificationCondition::Always)
            .with_title_prefix("host"),
    );
    let trigger = NotificationTrigger::AgentEnd {
        run: 1,
        reason: AgentEndReason::Completed,
    };
    let context =
        NotificationContext::active("/work/ws", Some("demo".to_string()), FocusState::Focused);
    let note = policy.trigger(&trigger, &context).expect("notify");
    assert_eq!(note.title, "host: demo");
}

#[test]
fn parsers_accept_case_insensitive_names_and_reject_unknown() {
    assert_eq!(
        NotificationMode::parse(" OFF "),
        Some(NotificationMode::Off)
    );
    assert_eq!(
        NotificationMode::parse("Auto"),
        Some(NotificationMode::Auto)
    );
    assert_eq!(
        NotificationMode::parse("enabled"),
        Some(NotificationMode::Auto)
    );
    assert_eq!(NotificationMode::parse("bogus"), None);

    assert_eq!(
        NotificationCondition::parse("Always"),
        Some(NotificationCondition::Always)
    );
    assert_eq!(
        NotificationCondition::parse(" unfocused "),
        Some(NotificationCondition::Unfocused)
    );
    assert_eq!(NotificationCondition::parse("whenever"), None);

    assert_eq!(
        NotificationMethodSetting::parse(" OSC777 "),
        Some(NotificationMethodSetting::Osc777)
    );
    assert_eq!(
        NotificationMethodSetting::parse("osc9"),
        Some(NotificationMethodSetting::Osc9)
    );
    assert_eq!(
        NotificationMethodSetting::parse("BEL"),
        Some(NotificationMethodSetting::Bel)
    );
    assert_eq!(NotificationMethodSetting::parse("osc99"), None);

    assert_eq!(
        NotificationPassthrough::parse("ON"),
        Some(NotificationPassthrough::On)
    );
    assert_eq!(
        NotificationPassthrough::parse("off"),
        Some(NotificationPassthrough::Off)
    );
    assert_eq!(NotificationPassthrough::parse("maybe"), None);
}

#[test]
fn resolve_off_clears_notifications_focus_and_passthrough() {
    let mut profile = full_profile();
    profile.multiplexer = Some(Multiplexer::Tmux);
    let settings = NotificationSettings::default().with_mode(NotificationMode::Off);
    let resolved = resolve_notifications(&settings, &profile);
    assert!(!resolved.enabled);
    assert_eq!(resolved.method, None);
    assert!(!resolved.focus_reporting);
    assert!(!resolved.profile.notify_osc777);
    assert!(!resolved.profile.notify_osc9);
    assert!(!resolved.profile.notify_bel);
    assert!(!resolved.profile.focus_reporting);
    assert!(!resolved.profile.passthrough);
}

#[test]
fn resolve_auto_keeps_detected_capabilities() {
    let mut profile = full_profile();
    profile.multiplexer = Some(Multiplexer::Tmux);
    profile.passthrough = false;
    let resolved = resolve_notifications(&NotificationSettings::default(), &profile);
    assert!(resolved.enabled);
    assert_eq!(resolved.method, Some(NotificationMethod::Osc777));
    assert!(resolved.focus_reporting);
    assert!(resolved.profile.notify_osc777);
    assert!(resolved.profile.notify_osc9);
    assert!(resolved.profile.notify_bel);
    assert!(resolved.profile.focus_reporting);
    assert!(!resolved.profile.passthrough);

    let detected = CapabilityProfile::detect_from(
        &|key| match key {
            "TERM" => Some("xterm-256color".to_string()),
            _ => None,
        },
        true,
    );
    let resolved = resolve_notifications(&NotificationSettings::default(), &detected);
    assert_eq!(resolved.method, Some(NotificationMethod::Bel));
    assert!(resolved.focus_reporting);
    assert!(!resolved.profile.passthrough);
}

#[test]
fn explicit_method_forces_capability_even_on_conservative_profiles() {
    let profile = conservative_profile();
    let osc777 = resolve_notifications(
        &NotificationSettings::default().with_method(NotificationMethodSetting::Osc777),
        &profile,
    );
    assert_eq!(osc777.method, Some(NotificationMethod::Osc777));
    assert!(osc777.profile.notify_osc777);
    assert!(!osc777.profile.notify_osc9);
    assert!(!osc777.profile.notify_bel);
    assert!(!osc777.focus_reporting);

    let osc9 = resolve_notifications(
        &NotificationSettings::default().with_method(NotificationMethodSetting::Osc9),
        &profile,
    );
    assert_eq!(osc9.method, Some(NotificationMethod::Osc9));
    assert!(osc9.profile.notify_osc9);
    assert!(!osc9.profile.notify_osc777);
    assert!(!osc9.profile.notify_bel);

    let bel = resolve_notifications(
        &NotificationSettings::default().with_method(NotificationMethodSetting::Bel),
        &full_profile(),
    );
    assert_eq!(bel.method, Some(NotificationMethod::Bel));
    assert!(bel.profile.notify_bel);
    assert!(!bel.profile.notify_osc777);
    assert!(!bel.profile.notify_osc9);
    assert!(bel.focus_reporting);
}

#[test]
fn passthrough_matrix_handles_tmux_screen_zellij_and_off() {
    let settings = |passthrough| NotificationSettings::default().with_passthrough(passthrough);
    let profile_for = |multiplexer, passthrough| {
        let mut profile = full_profile();
        profile.multiplexer = multiplexer;
        profile.passthrough = passthrough;
        profile
    };

    // auto keeps detected (unconfirmed tmux stays off, confirmed screen stays on)
    let auto_tmux = resolve_notifications(
        &settings(NotificationPassthrough::Auto),
        &profile_for(Some(Multiplexer::Tmux), false),
    );
    assert!(!auto_tmux.profile.passthrough);
    let auto_screen = resolve_notifications(
        &settings(NotificationPassthrough::Auto),
        &profile_for(Some(Multiplexer::Screen), true),
    );
    assert!(auto_screen.profile.passthrough);

    // on enables wrapping for tmux and screen only
    for mux in [Multiplexer::Tmux, Multiplexer::Screen] {
        let resolved = resolve_notifications(
            &settings(NotificationPassthrough::On),
            &profile_for(Some(mux), false),
        );
        assert!(
            resolved.profile.passthrough,
            "expected passthrough for {mux:?}"
        );
    }
    // zellij and no multiplexer never get passthrough
    let zellij = resolve_notifications(
        &settings(NotificationPassthrough::On),
        &profile_for(Some(Multiplexer::Zellij), false),
    );
    assert!(!zellij.profile.passthrough);
    let plain = resolve_notifications(
        &settings(NotificationPassthrough::On),
        &profile_for(None, false),
    );
    assert!(!plain.profile.passthrough);

    // off clears confirmed passthrough
    let off = resolve_notifications(
        &settings(NotificationPassthrough::Off),
        &profile_for(Some(Multiplexer::Tmux), true),
    );
    assert!(!off.profile.passthrough);
}

#[test]
fn unfocused_condition_requires_known_lost_focus_unless_always() {
    let mut policy = NotificationPolicy::new(NotificationSettings::default());
    let completed = |run| NotificationTrigger::AgentEnd {
        run,
        reason: AgentEndReason::Completed,
    };

    assert_eq!(
        policy.trigger(&completed(1), &context(FocusState::Unknown)),
        None
    );
    assert_eq!(
        policy.trigger(&completed(2), &context(FocusState::Focused)),
        None
    );

    let queued = policy
        .trigger(&completed(3), &context(FocusState::Unfocused))
        .expect("notify when focus lost");
    assert_eq!(queued.title, "demo");
    assert_eq!(queued.body, "agent completed (/work/ws)");

    // Background tabs count as unfocused even when focus is unknown.
    let background =
        NotificationContext::background("/work/ws", Some("demo".to_string()), FocusState::Unknown);
    assert!(policy.trigger(&completed(4), &background).is_some());

    let mut always = NotificationPolicy::new(
        NotificationSettings::default().with_condition(NotificationCondition::Always),
    );
    assert!(
        always
            .trigger(&completed(1), &context(FocusState::Unknown))
            .is_some()
    );
    assert!(
        always
            .trigger(&completed(2), &context(FocusState::Focused))
            .is_some()
    );
    let always_off = NotificationPolicy::new(
        NotificationSettings::default()
            .with_mode(NotificationMode::Off)
            .with_condition(NotificationCondition::Always),
    );
    let mut always_off = always_off;
    assert_eq!(
        always_off.trigger(&completed(1), &context(FocusState::Unfocused)),
        None
    );
}

#[test]
fn trigger_matrix_builds_reasons_and_dedupes() {
    let mut policy = NotificationPolicy::new(
        NotificationSettings::default().with_condition(NotificationCondition::Always),
    );
    let ctx = context(FocusState::Focused);

    let first = policy
        .trigger(&approval("i1", "bash", Some("needs shell")), &ctx)
        .expect("approval");
    assert_eq!(
        first.body,
        "approval needed for bash: needs shell (/work/ws)"
    );
    assert_eq!(
        policy.trigger(&approval("i1", "bash", Some("needs shell")), &ctx),
        None
    );
    let second = policy
        .trigger(&approval("i2", "edit", None), &ctx)
        .expect("second approval");
    assert_eq!(second.body, "approval needed for edit (/work/ws)");

    let ask = policy
        .trigger(
            &NotificationTrigger::Interaction {
                id: "q1".to_string(),
                kind: InteractionKind::UserInput {
                    prompt: "which file?".to_string(),
                    options: Vec::new(),
                    option_descriptions: Vec::new(),
                    multi_select: false,
                    questions: Vec::new(),
                },
            },
            &ctx,
        )
        .expect("ask_user");
    assert_eq!(ask.body, "input needed: which file? (/work/ws)");

    let extension = policy
        .trigger(
            &NotificationTrigger::ExtensionUiWait {
                id: "ext-1".to_string(),
                prompt: "choose target".to_string(),
            },
            &ctx,
        )
        .expect("extension wait");
    assert_eq!(
        extension.body,
        "waiting for input: choose target (/work/ws)"
    );
    assert_eq!(
        policy.trigger(
            &NotificationTrigger::ExtensionUiWait {
                id: "ext-1".to_string(),
                prompt: "choose target".to_string(),
            },
            &ctx,
        ),
        None
    );

    for (run, reason, expected) in [
        (1, AgentEndReason::Completed, "agent completed (/work/ws)"),
        (2, AgentEndReason::Error, "agent failed: error (/work/ws)"),
        (
            3,
            AgentEndReason::MaxTurns,
            "agent failed: max turns (/work/ws)",
        ),
    ] {
        let notification = policy
            .trigger(
                &NotificationTrigger::AgentEnd {
                    run,
                    reason: reason.clone(),
                },
                &ctx,
            )
            .expect("agent end");
        assert_eq!(notification.body, expected);
        assert_eq!(
            policy.trigger(&NotificationTrigger::AgentEnd { run, reason }, &ctx),
            None
        );
    }
    assert_eq!(
        policy.trigger(
            &NotificationTrigger::AgentEnd {
                run: 9,
                reason: AgentEndReason::Cancelled,
            },
            &ctx,
        ),
        None
    );
}

#[test]
fn context_labels_prefer_session_name_then_workspace() {
    let mut policy = NotificationPolicy::new(
        NotificationSettings::default().with_condition(NotificationCondition::Always),
    );
    let trigger = |run| NotificationTrigger::AgentEnd {
        run,
        reason: AgentEndReason::Completed,
    };
    let unnamed = NotificationContext::active("/work/ws", None, FocusState::Focused);
    let note = policy.trigger(&trigger(1), &unnamed).expect("notify");
    assert_eq!(note.title, "/work/ws");
    assert_eq!(note.body, "agent completed (/work/ws)");

    let empty_name =
        NotificationContext::active("/work/ws", Some("   ".to_string()), FocusState::Focused);
    let note = policy.trigger(&trigger(2), &empty_name).expect("notify");
    assert_eq!(note.title, "/work/ws");

    let no_workspace =
        NotificationContext::active("", Some("named".to_string()), FocusState::Focused);
    let note = policy.trigger(&trigger(3), &no_workspace).expect("notify");
    assert_eq!(note.title, "named");
    assert_eq!(note.body, "agent completed");
}

#[test]
fn resolved_profile_drives_terminal_output_and_sanitizes() {
    let buffer = SharedBuffer::default();
    let resolved = resolve_notifications(
        &NotificationSettings::default()
            .with_method(NotificationMethodSetting::Osc777)
            .with_passthrough(NotificationPassthrough::On),
        &conservative_profile(),
    );
    let mut output = TerminalOutput::new(buffer.clone(), resolved.profile.clone());
    let outcome = output
        .notify("loom: bad\x1b]title\n", "approval needed\x07 (ws)")
        .expect("notify");
    assert_eq!(
        outcome,
        ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc777))
    );
    assert_eq!(
        buffer.bytes(),
        b"\x1b]777;notify;loom: bad]title ;approval needed (ws)\x07"
    );

    // Mode off rejects before writing.
    let disabled = resolve_notifications(
        &NotificationSettings::default().with_mode(NotificationMode::Off),
        &full_profile(),
    );
    let buffer = SharedBuffer::default();
    let mut output = TerminalOutput::new(buffer.clone(), disabled.profile);
    assert_eq!(
        output.notify("T", "B").expect("disabled"),
        ControlOutcome::Unsupported(Capability::Notifications)
    );
    assert!(buffer.bytes().is_empty());
}

#[test]
fn passthrough_on_wraps_tmux_and_screen_but_not_zellij() {
    let mut tmux = full_profile();
    tmux.multiplexer = Some(Multiplexer::Tmux);
    let resolved = resolve_notifications(
        &NotificationSettings::default().with_passthrough(NotificationPassthrough::On),
        &tmux,
    );
    let buffer = SharedBuffer::default();
    let mut output = TerminalOutput::new(buffer.clone(), resolved.profile);
    output.notify("T", "B").expect("tmux notify");
    assert_eq!(
        buffer.bytes(),
        b"\x1bPtmux;\x1b\x1b]777;notify;T;B\x07\x1b\\"
    );

    let mut zellij = full_profile();
    zellij.multiplexer = Some(Multiplexer::Zellij);
    let resolved = resolve_notifications(
        &NotificationSettings::default().with_passthrough(NotificationPassthrough::On),
        &zellij,
    );
    let buffer = SharedBuffer::default();
    let mut output = TerminalOutput::new(buffer.clone(), resolved.profile);
    assert_eq!(
        output.notify("T", "B").expect("zellij notify"),
        ControlOutcome::Unsupported(Capability::MultiplexerPassthrough)
    );
    assert!(buffer.bytes().is_empty());

    let unconfirmed_tmux = {
        let mut profile = tmux;
        profile.passthrough = false;
        resolve_notifications(&NotificationSettings::default(), &profile)
    };
    let buffer = SharedBuffer::default();
    let mut output = TerminalOutput::new(buffer.clone(), unconfirmed_tmux.profile);
    assert_eq!(
        output.notify("T", "B").expect("tmux auto"),
        ControlOutcome::Unsupported(Capability::MultiplexerPassthrough)
    );
    assert!(buffer.bytes().is_empty());
}

#[test]
fn empty_notification_is_rejected_by_output() {
    let resolved = resolve_notifications(
        &NotificationSettings::default().with_method(NotificationMethodSetting::Bel),
        &conservative_profile(),
    );
    let buffer = SharedBuffer::default();
    let mut output = TerminalOutput::new(buffer.clone(), resolved.profile);
    assert_eq!(
        output.notify("\x1b\x07", "\x1b").expect("empty"),
        ControlOutcome::Rejected(RejectReason::Empty)
    );
    assert!(buffer.bytes().is_empty());
}

#[test]
fn app_notification_is_plain_data() {
    let note = AppNotification {
        title: "demo".to_string(),
        body: "agent completed (/work/ws)".to_string(),
    };
    assert_eq!(note.title, "demo");
}
