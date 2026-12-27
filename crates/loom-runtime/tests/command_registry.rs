//! Behavioral tests for the unified `CommandRegistry` in `loom-runtime`.

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod extension_support;
mod session_support;

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_protocol::results::{
    CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandOutputAction,
};
use loom_resources::{ResourceSet, ResourceSnapshot};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, CommandSpec, RuntimeCommandHandler, RuntimeHooks,
    SkillsRuntimeConfig,
};
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

struct ModeMutatingHandler;

#[async_trait]
impl RuntimeCommandHandler for ModeMutatingHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let arg = args.trim();
        if arg.is_empty() {
            return Ok(CommandExecutionOutcome::new(format!(
                "mode={}",
                ctx.permission_mode()
            )));
        }
        ctx.set_permission_mode(PermissionMode::new(arg))?;
        ctx.mark_commands_changed();
        Ok(CommandExecutionOutcome::new(format!("set={arg}")))
    }
}

#[tokio::test]
async fn skill_canonical_and_collision_free_aliases_are_unified_across_listers_and_executor() {
    let env = TestEnv::new();
    for (name, body) in [
        ("solo", "SOLO BODY"),
        ("shadowed-host", "HOST SHADOWED SKILL"),
        ("shadowed-template", "TEMPLATE SHADOWED SKILL"),
        ("shadowed-action", "ACTION SHADOWED SKILL"),
    ] {
        let dir = env.config_dir.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Skill {name}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let prompts_dir = env.config_dir.join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    std::fs::write(
        prompts_dir.join("shadowed-template.md"),
        "---\ndescription: Template wins bare name\n---\nTEMPLATE BODY $1\n",
    )
    .unwrap();

    let host_descriptor = CommandInfo {
        name: "shadowed-host".to_string(),
        description: "Host command".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };
    let action_descriptor = CommandInfo {
        name: "shadowed-action".to_string(),
        description: "Frontend action".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: Some(CommandAction::new(CommandActionKind::PickModel)),
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };

    let hooks = RuntimeHooks::new()
        .with_command_spec(CommandSpec::handler(
            host_descriptor,
            Arc::new(ModeMutatingHandler),
        ))
        .with_action_command(action_descriptor);

    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        hooks,
    );

    // command_infos and protocol_command_infos produce identical unified descriptors.
    let infos = session.command_infos();
    assert_eq!(infos, session.protocol_command_infos());

    let solo = infos.iter().find(|c| c.name == "skill:solo").unwrap();
    assert_eq!(solo.aliases, vec!["solo"]);
    assert_eq!(solo.kind, CommandKind::Skill);
    assert_eq!(solo.output_action, CommandOutputAction::SubmitToModel);
    assert_eq!(solo.source.as_deref(), Some("skills/solo"));

    // Colliding skills keep canonical `skill:<name>` without bare aliases.
    for colliding in ["shadowed-host", "shadowed-template", "shadowed-action"] {
        let skill_cmd = infos
            .iter()
            .find(|c| c.name == format!("skill:{colliding}"))
            .unwrap();
        assert!(
            skill_cmd.aliases.is_empty(),
            "colliding skill {colliding} must not claim alias: {skill_cmd:?}"
        );
    }

    // Running bare alias resolves to canonical skill descriptor and SubmitToModel.
    let solo_run = session.run_command_outcome("solo", "arg1").await.unwrap();
    assert!(solo_run.output.contains("SOLO BODY"));
    assert_eq!(solo_run.output_action, CommandOutputAction::SubmitToModel);
    assert_eq!(
        solo_run.command.as_ref().map(|c| c.name.as_str()),
        Some("skill:solo")
    );
    assert_eq!(
        solo_run.command.as_ref().map(|c| c.aliases.as_slice()),
        Some(&["solo".to_string()][..])
    );

    // Bare template wins over same-named skill; `skill:` still reaches skill.
    let tpl_run = session
        .run_command_outcome("shadowed-template", "foo")
        .await
        .unwrap();
    assert_eq!(tpl_run.output, "TEMPLATE BODY foo");
    assert_eq!(
        tpl_run.command.as_ref().map(|c| c.kind),
        Some(CommandKind::Template)
    );
    let skill_run = session
        .run_command_outcome("skill:shadowed-template", "")
        .await
        .unwrap();
    assert!(skill_run.output.contains("TEMPLATE SHADOWED SKILL"));

    // ActionOnly command cannot execute on the server (and does not fall through to skill).
    let action_err = session
        .run_command_outcome("shadowed-action", "")
        .await
        .unwrap_err();
    assert_eq!(action_err.kind, ErrorKind::InvalidRequest);
    assert!(action_err.message.contains("client-side action"));

    // Stateful RuntimeCommandHandler mutates session state via `&mut CommandContext`.
    assert!(!session.take_commands_changed());
    let mode_set = session
        .run_command_outcome("shadowed-host", "accept-edits")
        .await
        .unwrap();
    assert_eq!(mode_set.output, "set=accept-edits");
    assert_eq!(session.permission_mode().as_str(), "accept-edits");
    assert!(session.take_commands_changed());
    assert!(!session.take_commands_changed());
}

#[tokio::test]
async fn skills_disabled_and_disable_slash_command_are_rejected_uniformly() {
    let env = TestEnv::new();
    let dir = env.config_dir.join("skills/no-slash");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: no-slash\ndescription: Hidden from slash\ndisable-slash-command: true\n---\nBODY\n",
    )
    .unwrap();
    let ok_dir = env.config_dir.join("skills/active");
    std::fs::create_dir_all(&ok_dir).unwrap();
    std::fs::write(
        ok_dir.join("SKILL.md"),
        "---\nname: active\ndescription: Active skill\n---\nACTIVE BODY\n",
    )
    .unwrap();

    // Enabled skills: `no-slash` omitted from list and rejected on both forms.
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|c| c.name == "skill:no-slash")
    );
    let err = session
        .run_command_outcome("SKILL:no-slash", "")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    let bare_err = session
        .run_command_outcome("no-slash", "")
        .await
        .unwrap_err();
    assert_eq!(bare_err.kind, ErrorKind::NotFound);

    // Disabled skills: neither `skill:active` nor `active` is listed or runnable.
    let mut disabled = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new().with_skills_config(SkillsRuntimeConfig::disabled()),
    );
    assert!(disabled.command_infos().is_empty());
    assert_eq!(
        disabled
            .run_command_outcome("skill:active", "")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        disabled
            .run_command_outcome("active", "")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[tokio::test]
async fn swap_resource_snapshot_triggers_commands_changed_when_command_list_changes() {
    let env = TestEnv::new();
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    assert!(!session.take_commands_changed());

    let mut next_resources = ResourceSet::default();
    next_resources
        .templates
        .push(loom_resources::PromptTemplate {
            name: "brief".to_string(),
            description: Some("Write a brief".to_string()),
            body: "Brief: $1".to_string(),
            source: loom_resources::ResourceSource::User,
            path: std::path::PathBuf::from("brief.md"),
            filter_scope: None,
        });
    let next_snapshot = Arc::new(ResourceSnapshot::from_resources(
        2,
        2,
        Arc::new(next_resources),
        &loom_resources::DefaultSkillIndexRenderer,
        None,
        true,
    ));
    session.swap_resource_snapshot(next_snapshot);
    assert!(session.take_commands_changed());
    assert!(!session.take_commands_changed());
}

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
#[tokio::test]
async fn extension_skill_prefix_is_rejected_with_diagnostic_and_output_mode_is_preserved() {
    use extension_support::{RecordingAdapter, RecordingSource, TestExt, spec_with};
    use loom_ext::abi::{
        AbiCommand, CommandContext as AbiCommandContext, CommandOutcome, CommandOutputMode,
        RichCommandSpec,
    };

    struct DynamicExtCommand {
        spec: RichCommandSpec,
        outcome: CommandOutcome,
    }

    #[async_trait]
    impl AbiCommand for DynamicExtCommand {
        fn spec(&self) -> RichCommandSpec {
            self.spec.clone()
        }

        async fn execute(
            &self,
            args: &str,
            _ctx: AbiCommandContext,
        ) -> Result<CommandOutcome, LoomError> {
            let mut out = self.outcome.clone();
            if let Some(prefix) = &out.output {
                out.output = Some(format!("{prefix}:{args}"));
            }
            Ok(out)
        }
    }

    let make_cmd = |name: &str,
                    spec_mode: CommandOutputMode,
                    runtime_mode: Option<CommandOutputMode>,
                    output: &str|
     -> Arc<dyn AbiCommand> {
        let mut spec = RichCommandSpec::new(name);
        spec.description = Some(format!("Ext {name}"));
        spec.output_mode = spec_mode;
        Arc::new(DynamicExtCommand {
            spec,
            outcome: CommandOutcome {
                output: Some(output.to_string()),
                output_mode: runtime_mode,
            },
        })
    };

    let env = TestEnv::new();
    let skill_dir = env.config_dir.join("skills/deploy");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: deploy\ndescription: Real deploy skill\n---\nREAL SKILL BODY\n",
    )
    .unwrap();

    let ext = TestExt::new("cmd-ext")
        .with_command(make_cmd(
            "skill:deploy",
            CommandOutputMode::Display,
            None,
            "hijacked",
        ))
        .with_command(make_cmd(
            "SKILL:upper",
            CommandOutputMode::Display,
            None,
            "hijacked-upper",
        ))
        .with_command(make_cmd(
            "dynamic",
            CommandOutputMode::Display,
            Some(CommandOutputMode::SubmitToModel),
            "promoted",
        ));
    let adapter = Arc::new(RecordingAdapter::new(vec![Arc::new(ext)]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));

    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_extension_host_spec(spec_with(adapter, source));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    // Extension commands claiming `skill:` (case-insensitive) are dropped and diagnosed.
    let infos = session.command_infos();
    let deploy = infos.iter().find(|c| c.name == "skill:deploy").unwrap();
    assert_eq!(deploy.kind, CommandKind::Skill);
    assert!(
        !infos
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case("skill:upper"))
    );

    let diagnostics = session.resource_diagnostics();
    assert!(
        diagnostics.iter().any(|d| {
            d.name.as_deref() == Some("skill:deploy") && d.message.contains("reserved `skill:`")
        }),
        "{diagnostics:?}"
    );
    assert!(
        diagnostics.iter().any(|d| {
            d.name.as_deref() == Some("SKILL:upper") && d.message.contains("reserved `skill:`")
        }),
        "{diagnostics:?}"
    );

    // Executing `skill:deploy` runs the real skill, never the hijacking extension.
    let real_skill = session
        .run_command_outcome("skill:deploy", "")
        .await
        .unwrap();
    assert!(real_skill.output.contains("REAL SKILL BODY"));

    // Extension CommandOutcome.output_mode overrides descriptor's default Display.
    let dynamic = session.run_command_outcome("dynamic", "arg").await.unwrap();
    assert_eq!(dynamic.output, "promoted:arg");
    assert_eq!(dynamic.output_action, CommandOutputAction::SubmitToModel);
    assert_eq!(
        dynamic.command.as_ref().map(|c| c.name.as_str()),
        Some("dynamic")
    );
}

struct TaggedHandler(&'static str);

#[async_trait]
impl RuntimeCommandHandler for TaggedHandler {
    async fn handle(
        &self,
        _ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        Ok(CommandExecutionOutcome::new(format!("{}:{args}", self.0)))
    }
}

#[tokio::test]
async fn host_spec_alias_never_shadows_canonical_spec_or_template_and_resolves_when_free() {
    let env = TestEnv::new();
    let prompts_dir = env.config_dir.join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    std::fs::write(
        prompts_dir.join("gamma.md"),
        "---\ndescription: Canonical template gamma\n---\nTEMPLATE GAMMA $1\n",
    )
    .unwrap();

    let alpha_spec = CommandInfo {
        name: "alpha".to_string(),
        description: "Alpha command".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: vec![
            "beta".to_string(),
            "gamma".to_string(),
            "alpha-short".to_string(),
        ],
        has_completions: false,
        keybinding_hint: None,
    };
    let beta_spec = CommandInfo {
        name: "beta".to_string(),
        description: "Canonical beta spec".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };

    let hooks = RuntimeHooks::new()
        .with_command_spec(CommandSpec::handler(
            alpha_spec,
            Arc::new(TaggedHandler("alpha")),
        ))
        .with_command_spec(CommandSpec::handler(
            beta_spec,
            Arc::new(TaggedHandler("beta")),
        ));

    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        hooks,
    );

    let infos = session.command_infos();
    let alpha = infos
        .iter()
        .find(|c| c.name == "alpha")
        .expect("alpha listed");
    let beta = infos
        .iter()
        .find(|c| c.name == "beta")
        .expect("beta listed");
    let gamma = infos
        .iter()
        .find(|c| c.name == "gamma")
        .expect("gamma template listed");

    assert_eq!(beta.description, "Canonical beta spec");
    assert_eq!(gamma.kind, CommandKind::Template);
    assert_eq!(
        alpha.aliases,
        vec!["alpha-short"],
        "aliases colliding with canonical spec `beta` or template `gamma` must be dropped"
    );

    // Executing canonical `beta` and `gamma` runs them, not `alpha`.
    let beta_run = session.run_command_outcome("beta", "x").await.unwrap();
    assert_eq!(beta_run.output, "beta:x");
    assert_eq!(
        beta_run.command.as_ref().map(|c| c.name.as_str()),
        Some("beta")
    );

    let gamma_run = session.run_command_outcome("gamma", "y").await.unwrap();
    assert_eq!(gamma_run.output, "TEMPLATE GAMMA y");
    assert_eq!(
        gamma_run.command.as_ref().map(|c| c.kind),
        Some(CommandKind::Template)
    );

    // Non-colliding alias resolves and executes identically to canonical `alpha`.
    let resolved_alias = session
        .resolve_command_info("ALPHA-SHORT")
        .expect("case-insensitive alias lookup");
    assert_eq!(resolved_alias.name, "alpha");
    let alias_run = session
        .run_command_outcome("ALPHA-SHORT", "z")
        .await
        .unwrap();
    assert_eq!(alias_run.output, "alpha:z");
    assert_eq!(
        alias_run.command.as_ref().map(|c| c.name.as_str()),
        Some("alpha")
    );
    assert_eq!(
        alias_run.command.as_ref().map(|c| c.aliases.as_slice()),
        Some(&["alpha-short".to_string()][..])
    );
}

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
#[tokio::test]
async fn command_registry_matches_ascii_case_insensitively_across_all_tiers_and_skills() {
    use extension_support::{RecordingAdapter, RecordingSource, TestExt, spec_with};
    use loom_ext::abi::{
        AbiCommand, CommandContext as AbiCommandContext, CommandOutcome, CommandOutputMode,
        RichCommandSpec,
    };

    struct FixedExtCommand {
        spec: RichCommandSpec,
        tag: &'static str,
    }

    #[async_trait]
    impl AbiCommand for FixedExtCommand {
        fn spec(&self) -> RichCommandSpec {
            self.spec.clone()
        }

        async fn execute(
            &self,
            args: &str,
            _ctx: AbiCommandContext,
        ) -> Result<CommandOutcome, LoomError> {
            Ok(CommandOutcome {
                output: Some(format!("{}:{args}", self.tag)),
                output_mode: Some(CommandOutputMode::Display),
            })
        }
    }

    let make_ext = |name: &str, tag: &'static str| -> Arc<dyn AbiCommand> {
        Arc::new(FixedExtCommand {
            spec: RichCommandSpec::new(name),
            tag,
        })
    };

    let env = TestEnv::new();
    for (name, body) in [
        ("deploy", "DEPLOY SKILL BODY"),
        ("review", "REVIEW SKILL BODY"),
    ] {
        let dir = env.config_dir.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Skill {name}\n---\n{body}\n"),
        )
        .unwrap();
    }

    let ext = TestExt::new("case-ext")
        .with_command(make_ext("foo", "ext-foo"))
        .with_command(make_ext("Review", "ext-review"));
    let adapter = Arc::new(RecordingAdapter::new(vec![Arc::new(ext)]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));

    let host_foo = CommandInfo {
        name: "FOO".to_string(),
        description: "Host FOO shadowed by extension foo".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };
    let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
        host_foo,
        Arc::new(TaggedHandler("host-foo")),
    ));

    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_extension_host_spec(spec_with(adapter, source));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();

    // (a) Extension `foo` drops host `FOO`, and `execute("FOO", "")` runs extension `foo`.
    let infos = session.command_infos();
    assert!(infos.iter().any(|c| c.name == "foo"));
    assert!(!infos.iter().any(|c| c.name == "FOO"));
    assert_eq!(
        session.resolve_command_info("FOO").map(|c| c.name),
        Some("foo".to_string())
    );
    let foo_run = session.run_command_outcome("FOO", "1").await.unwrap();
    assert_eq!(foo_run.output, "ext-foo:1");
    assert_eq!(
        foo_run.command.as_ref().map(|c| c.name.as_str()),
        Some("foo")
    );

    // (b) `resolve_descriptor("skill:DEPLOY")` and `execute("skill:DEPLOY", "")` both resolve `deploy`.
    let deploy_desc = session
        .resolve_command_info("skill:DEPLOY")
        .expect("case-insensitive skill: lookup");
    assert_eq!(deploy_desc.name, "skill:deploy");
    let deploy_run = session
        .run_command_outcome("skill:DEPLOY", "")
        .await
        .unwrap();
    assert!(deploy_run.output.contains("DEPLOY SKILL BODY"));
    assert_eq!(
        deploy_run.command.as_ref().map(|c| c.name.as_str()),
        Some("skill:deploy")
    );

    // (c) Extension `Review` suppresses skill alias `review`, and `execute("review", "")` runs `Review`.
    let review_skill = infos.iter().find(|c| c.name == "skill:review").unwrap();
    assert!(
        review_skill.aliases.is_empty(),
        "extension `Review` must suppress skill alias `review`: {review_skill:?}"
    );
    let review_run = session.run_command_outcome("review", "arg").await.unwrap();
    assert_eq!(review_run.output, "ext-review:arg");
    assert_eq!(
        review_run.command.as_ref().map(|c| c.name.as_str()),
        Some("Review")
    );
}

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
#[tokio::test]
async fn silent_command_output_mode_maps_to_protocol_silent() {
    use extension_support::{RecordingAdapter, RecordingSource, TestExt, spec_with};
    use loom_ext::abi::{
        AbiCommand, CommandContext as AbiCommandContext, CommandOutcome, CommandOutputMode,
        RichCommandSpec,
    };

    struct StaticExtCommand {
        spec: RichCommandSpec,
        outcome: CommandOutcome,
    }

    #[async_trait]
    impl AbiCommand for StaticExtCommand {
        fn spec(&self) -> RichCommandSpec {
            self.spec.clone()
        }

        async fn execute(
            &self,
            _args: &str,
            _ctx: AbiCommandContext,
        ) -> Result<CommandOutcome, LoomError> {
            Ok(self.outcome.clone())
        }
    }

    let mut silent_spec = RichCommandSpec::new("quiet");
    silent_spec.description = Some("Silent command".to_string());
    silent_spec.output_mode = CommandOutputMode::Silent;

    let mut override_spec = RichCommandSpec::new("override-quiet");
    override_spec.description = Some("Display overridden to silent".to_string());
    override_spec.output_mode = CommandOutputMode::Display;

    let ext = TestExt::new("silent-ext")
        .with_command(Arc::new(StaticExtCommand {
            spec: silent_spec,
            outcome: CommandOutcome {
                output: Some("internal".to_string()),
                output_mode: None,
            },
        }))
        .with_command(Arc::new(StaticExtCommand {
            spec: override_spec,
            outcome: CommandOutcome {
                output: Some("suppressed".to_string()),
                output_mode: Some(CommandOutputMode::Silent),
            },
        }));

    let adapter = Arc::new(RecordingAdapter::new(vec![Arc::new(ext)]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_extension_host_spec(spec_with(adapter, source));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let infos = session.command_infos();
    let quiet_info = infos.iter().find(|c| c.name == "quiet").unwrap();
    assert_eq!(quiet_info.output_action, CommandOutputAction::Silent);

    let quiet_run = session.run_command_outcome("quiet", "").await.unwrap();
    assert_eq!(quiet_run.output_action, CommandOutputAction::Silent);

    let override_run = session
        .run_command_outcome("override-quiet", "")
        .await
        .unwrap();
    assert_eq!(override_run.output_action, CommandOutputAction::Silent);
}

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
#[tokio::test]
async fn extension_command_action_maps_known_kinds_and_ignores_unknown() {
    use extension_support::{RecordingAdapter, RecordingSource, TestExt, spec_with};
    use loom_ext::abi::{
        AbiCommand, CommandContext as AbiCommandContext, CommandOutcome, RichCommandSpec,
    };
    use loom_protocol::results::CommandActionKind;

    struct ActionExtCommand {
        spec: RichCommandSpec,
    }

    #[async_trait]
    impl AbiCommand for ActionExtCommand {
        fn spec(&self) -> RichCommandSpec {
            self.spec.clone()
        }

        async fn execute(
            &self,
            _args: &str,
            _ctx: AbiCommandContext,
        ) -> Result<CommandOutcome, LoomError> {
            Ok(CommandOutcome::default())
        }
    }

    let make = |name: &str, action: Option<&str>| {
        let mut spec = RichCommandSpec::new(name);
        spec.action = action.map(str::to_string);
        Arc::new(ActionExtCommand { spec })
    };

    let ext = TestExt::new("action-ext")
        .with_command(make("model-cmd", Some("pick_model")))
        .with_command(make("perm-cmd", Some("pick_permission_mode")))
        .with_command(make("reload-cmd", Some("reload_extensions")))
        .with_command(make("unknown-cmd", Some("not_a_real_action")))
        .with_command(make("blank-cmd", Some("   ")));

    let adapter = Arc::new(RecordingAdapter::new(vec![Arc::new(ext)]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_extension_host_spec(spec_with(adapter, source));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let infos = session.command_infos();
    let action_of = |name: &str| {
        infos
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .action
            .as_ref()
            .map(|a| a.kind)
    };
    assert_eq!(action_of("model-cmd"), Some(CommandActionKind::PickModel));
    assert_eq!(
        action_of("perm-cmd"),
        Some(CommandActionKind::PickPermissionMode)
    );
    assert_eq!(
        action_of("reload-cmd"),
        Some(CommandActionKind::ReloadExtensions)
    );
    assert_eq!(action_of("unknown-cmd"), None);
    assert_eq!(action_of("blank-cmd"), None);

    let run = session.run_command_outcome("model-cmd", "").await.unwrap();
    assert_eq!(
        run.command.and_then(|c| c.action).map(|a| a.kind),
        Some(CommandActionKind::PickModel)
    );
}
