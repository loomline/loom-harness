//! Regression tests for config strictness (`deny_unknown_fields` on
//! `PermissionRuleConfig`) and `EpochSwitchReason::SecurityRevocation`.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    Message, ModelParams, ProjectionInput, RequestProjector, SystemPrompt, Tool, ToolContext,
    ToolExposure, ToolGroup, ToolOrigin, ToolResult, Toolkit,
};
use loom_runtime::config::PermissionRuleConfig;
use loom_runtime::context::{EpochSwitchReason, RuntimeRequestProjector};
use serde_json::{Value, json};

struct StubTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

fn project(projector: &RuntimeRequestProjector, toolkit: &Toolkit) -> Option<EpochSwitchReason> {
    let sys = SystemPrompt::default();
    let tools = toolkit.active_definitions();
    let tool_specs: Vec<_> = toolkit
        .active_tools()
        .into_iter()
        .map(|t| t.spec())
        .collect();
    let params = ModelParams::default();
    let messages = vec![Message::user("hi")];
    projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                system_prompt: &sys,
                tools: &tools,
                tool_specs: &tool_specs,
                messages: &messages,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    projector
        .last_report()
        .and_then(|report| report.epoch_switch_reason)
}

#[test]
fn permission_rule_config_rejects_unknown_fields() {
    let err = toml::from_str::<PermissionRuleConfig>(
        r#"
action = "deny"
tool = "shell"
typo_field = "oops"
"#,
    )
    .expect_err("unknown field in PermissionRuleConfig must fail deserialization");
    assert!(
        err.to_string().contains("unknown field"),
        "unexpected error: {err}"
    );

    let ok: PermissionRuleConfig = toml::from_str(
        r#"
action = "allow"
tool = "read"
path = "src/**"
"#,
    )
    .expect("valid PermissionRuleConfig must deserialize");
    assert_eq!(ok.action, "allow");
    assert_eq!(ok.tool, "read");
}

#[test]
fn projector_emits_security_revocation_on_revoked_generation_and_schema_changed_otherwise() {
    let mut toolkit = Toolkit::new(vec![], vec![]);
    toolkit.register_dynamic_group(
        ToolGroup::new("ext:demo", "demo", vec!["t1"], false),
        vec![(
            Arc::new(StubTool {
                name: "t1",
                description: "v1",
            }) as Arc<dyn Tool>,
            ToolOrigin::extension("demo"),
        )],
    );
    toolkit.activate_tool("t1").unwrap();

    let projector = RuntimeRequestProjector::standalone(4).with_toolkit_generation(&toolkit);
    assert_eq!(
        project(&projector, &toolkit),
        Some(EpochSwitchReason::Initial)
    );
    assert_eq!(projector.context_epoch(), 1);

    // Routine catalog bump emits ToolSchemaChanged.
    toolkit.bump_catalog_generation();
    assert_eq!(
        project(&projector, &toolkit),
        Some(EpochSwitchReason::ToolSchemaChanged)
    );
    assert_eq!(projector.context_epoch(), 2);

    // Security revocation bump emits SecurityRevocation.
    toolkit.bump_revocation_generation();
    assert_eq!(
        project(&projector, &toolkit),
        Some(EpochSwitchReason::SecurityRevocation)
    );
    assert_eq!(projector.context_epoch(), 3);
    assert_eq!(
        projector.last_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SecurityRevocation)
    );
}

#[test]
fn migrate_state_from_filtered_pruning_active_tool_emits_security_revocation() {
    let previous = Toolkit::new(vec![], vec![]);
    previous.register_dynamic_group(
        ToolGroup::new("ext:untrusted", "untrusted", vec!["risky"], false),
        vec![(
            Arc::new(StubTool {
                name: "risky",
                description: "risky tool",
            }) as Arc<dyn Tool>,
            ToolOrigin::extension("untrusted"),
        )],
    );
    previous.activate_tool("risky").unwrap();

    let projector = RuntimeRequestProjector::standalone(4).with_toolkit_generation(&previous);
    assert_eq!(
        project(&projector, &previous),
        Some(EpochSwitchReason::Initial)
    );
    assert_eq!(previous.revocation_generation(), 0);

    let rebuilt = Toolkit::new(vec![], vec![]);
    rebuilt.migrate_state_from_filtered(
        &previous,
        |_name, origin| !matches!(origin, ToolOrigin::Extension(id) if id == "untrusted"),
    );
    assert!(rebuilt.revocation_generation() > previous.revocation_generation());

    // Rebind readers to the rebuilt toolkit (as RuntimeSession::rebuild_agent does).
    let gen_toolkit = rebuilt.clone();
    projector
        .set_catalog_generation_reader(Some(Arc::new(move || gen_toolkit.catalog_generation())));
    let rev_toolkit = rebuilt.clone();
    projector.set_revocation_generation_reader(Some(Arc::new(move || {
        rev_toolkit.revocation_generation()
    })));

    assert_eq!(
        project(&projector, &rebuilt),
        Some(EpochSwitchReason::SecurityRevocation)
    );
}
