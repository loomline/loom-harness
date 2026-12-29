use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ErrorKind, Tool, ToolAnnotations, ToolContext, ToolOrigin,
    ToolResult,
};
use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiCspPolicy,
    UiDescriptor, UiDocument, UiNode, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration,
    UiSlot,
};
use serde_json::json;

use super::adapter::{AdapterPreview, ExtensionLoadError};
use super::capability::{CapabilityGrant, HostCapabilities, SESSION_READ, TOOL_REGISTER};
use super::contribution::{
    ExtensionContribution, ExtensionContributionSet, RpcMethodContribution, ToolContribution,
    validate_tool_read_only_consistency,
};
use super::manifest::{
    ABI_API_VERSION, AbiManifest, ApiVersionRange, DependencySpec, HOST_VERSION, HostCompatibility,
    parse_abi_manifest_toml, topological_abi_extension_order,
};
use super::origin::{ExtensionId, ExtensionOrigin};
use super::policy::{BuiltinDisableSet, BuiltinKind, BuiltinPolicy, BuiltinPolicyEntry};
use super::scope::{AbiExecutionScope, AgentKind, ScopePolicy};
use super::service::{
    InputDelivery, InputOutcome, InputReceipt, InputRefusal, InputRequest, ServiceCall,
    ServiceError, ServiceHandler, TerminalRefusal, TransientRefusal, UiService,
};

struct StubTool {
    name: &'static str,
    read_only: bool,
    read_only_hint: bool,
}

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "stub"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {} })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: self.read_only_hint,
            ..Default::default()
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct StubServiceHandler;

#[async_trait]
impl ServiceHandler for StubServiceHandler {
    fn service_name(&self) -> &str {
        "demo"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some("demo:call")
    }

    async fn invoke(&self, _call: ServiceCall) -> Result<serde_json::Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }
}

#[test]
fn extension_id_validates_format() {
    assert_eq!(ExtensionId::new("alpha").unwrap().as_str(), "alpha");
    assert_eq!(
        ExtensionId::new("org.example.plugin_1-beta")
            .unwrap()
            .as_str(),
        "org.example.plugin_1-beta"
    );

    for bad in [
        "",
        ".leading",
        "trailing.",
        "a..b",
        "has:colon",
        "has/slash",
        "has\\backslash",
        "has space",
        "bad\nline",
    ] {
        assert!(ExtensionId::new(bad).is_err(), "expected `{bad}` to fail");
    }
}

#[test]
fn extension_origin_maps_without_prefix_parsing() {
    assert!(ExtensionOrigin::builtin().is_builtin());
    assert_eq!(ExtensionOrigin::builtin().id(), None);
    assert_eq!(
        ExtensionOrigin::builtin().to_tool_origin(),
        ToolOrigin::Builtin
    );

    let ext = ExtensionOrigin::extension("goal");
    assert_eq!(ext.id(), Some("goal"));
    assert_eq!(ext.to_tool_origin(), ToolOrigin::Extension("goal".into()));

    let pkg = ExtensionOrigin::package("acme-tools");
    assert_eq!(pkg.id(), Some("acme-tools"));
    assert_eq!(
        pkg.to_tool_origin(),
        ToolOrigin::Package("acme-tools".into())
    );

    let custom = ExtensionOrigin::custom("voice-plugin");
    assert_eq!(custom.id(), Some("voice-plugin"));
    assert_eq!(
        custom.to_tool_origin(),
        ToolOrigin::Custom("voice-plugin".into())
    );
}

#[test]
fn abi_manifest_allows_missing_runtime_and_entry_without_defaults() {
    let manifest = parse_abi_manifest_toml(
        r#"
name = "minimal"
version = "0.1.0"
"#,
    )
    .unwrap();

    assert_eq!(manifest.id, "minimal");
    assert_eq!(manifest.name, "minimal");
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.api_version, ABI_API_VERSION);
    assert_eq!(manifest.runtime, None);
    assert_eq!(manifest.entry, None);
    assert_eq!(manifest.runtime_config, json!({}));
    assert!(manifest.requires.is_empty());
    assert!(manifest.optional_requires.is_empty());
    assert!(manifest.depends_on.is_empty());
}

#[test]
fn abi_manifest_parses_dependency_specs_and_runtime_forms() {
    let scalar_runtime = parse_abi_manifest_toml(
        r#"
id = "acme.worker"
name = "worker"
version = "1.2.3-rc.1+build.4"
api_version = 2
runtime = "rpc"
description = "External worker"
requires = ["session:read", "tool:register"]
optional_requires = ["ui:resource"]
depends_on = [
    "base-kit",
    { name = "metrics", version = "^1.0" },
    { name = "tracing", version_req = ">=0.2" },
]
sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

[runtime_config]
command = ["python3", "worker.py"]

[config_schema]
type = "object"
"#,
    )
    .unwrap();

    assert_eq!(scalar_runtime.id, "acme.worker");
    assert_eq!(scalar_runtime.api_version, 2);
    assert_eq!(scalar_runtime.runtime.as_deref(), Some("rpc"));
    assert_eq!(
        scalar_runtime.runtime_config,
        json!({ "command": ["python3", "worker.py"] })
    );
    assert_eq!(
        scalar_runtime.depends_on,
        vec![
            DependencySpec::new("base-kit"),
            DependencySpec::with_version("metrics", "^1.0"),
            DependencySpec::with_version("tracing", ">=0.2"),
        ]
    );
    assert_eq!(
        scalar_runtime.config_schema,
        Some(json!({ "type": "object" }))
    );

    let table_runtime = parse_abi_manifest_toml(
        r#"
name = "scripted"
version = "0.2.0"

[runtime]
kind = "native"
lazy = true
"#,
    )
    .unwrap();
    assert_eq!(table_runtime.runtime.as_deref(), Some("native"));
    assert_eq!(table_runtime.runtime_config, json!({ "lazy": true }));

    let table_without_kind = parse_abi_manifest_toml(
        r#"
name = "untyped"
version = "0.2.0"

[runtime]
timeout_ms = 500
"#,
    )
    .unwrap();
    assert_eq!(table_without_kind.runtime, None);
    assert_eq!(
        table_without_kind.runtime_config,
        json!({ "timeout_ms": 500 })
    );
}

#[test]
fn abi_manifest_rejects_invalid_fields() {
    let cases = [
        ("missing name", r#"version = "1.0.0""#),
        ("missing version", r#"name = "foo""#),
        (
            "zero api_version",
            "name = \"foo\"\nversion = \"1.0.0\"\napi_version = 0",
        ),
        ("invalid semver", "name = \"foo\"\nversion = \"1.2\""),
        (
            "empty runtime string",
            "name = \"foo\"\nversion = \"1.0.0\"\nruntime = \"\"",
        ),
        (
            "both runtime table and runtime_config",
            "name = \"foo\"\nversion = \"1.0.0\"\n[runtime]\nkind = \"rpc\"\n[runtime_config]\nx = 1",
        ),
        (
            "escaping entry path",
            "name = \"foo\"\nversion = \"1.0.0\"\nentry = \"../escape\"",
        ),
        (
            "invalid capability token",
            "name = \"foo\"\nversion = \"1.0.0\"\nrequires = [\"broken\"]",
        ),
        (
            "self dependency",
            "name = \"foo\"\nversion = \"1.0.0\"\ndepends_on = [\"foo\"]",
        ),
        (
            "duplicate dependency",
            "name = \"foo\"\nversion = \"1.0.0\"\ndepends_on = [\"bar\", { name = \"bar\", version = \"^1\" }]",
        ),
        (
            "empty dependency version",
            "name = \"foo\"\nversion = \"1.0.0\"\ndepends_on = [{ name = \"bar\", version = \"   \" }]",
        ),
        (
            "invalid sha256",
            "name = \"foo\"\nversion = \"1.0.0\"\nsha256 = \"abcd\"",
        ),
        (
            "non-object non-string config_schema",
            "name = \"foo\"\nversion = \"1.0.0\"\nconfig_schema = 123",
        ),
        (
            "escaping config_schema path",
            "name = \"foo\"\nversion = \"1.0.0\"\nconfig_schema = \"../escape.json\"",
        ),
        (
            "invalid subagent extension",
            "name = \"foo\"\nversion = \"1.0.0\"\nsubagents = [\"agents/helper.txt\"]",
        ),
        (
            "invalid resource filter",
            "name = \"foo\"\nversion = \"1.0.0\"\nresource_filters = [\"bad-rule\"]",
        ),
        (
            "incompatible min host version",
            "name = \"foo\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"99.0.0\"",
        ),
    ];

    for (label, raw) in cases {
        assert!(
            parse_abi_manifest_toml(raw).is_err(),
            "case `{label}` should fail validation"
        );
    }
}

#[test]
fn scope_builders_and_policies_isolate_subagents() {
    let root = AbiExecutionScope::root("sess-root")
        .with_workspace(PathBuf::from("/repo"))
        .with_host_metadata("mode", json!("strict"))
        .with_host_metadata("interactive", json!(true));

    assert!(root.is_root());
    assert!(!root.is_subagent());
    assert_eq!(root.host_str("mode"), Some("strict"));
    assert_eq!(root.host_bool("interactive"), Some(true));

    let child = AbiExecutionScope::child(&root, "sess-child");
    assert!(!child.is_root());
    assert!(child.is_subagent());
    assert_eq!(child.agent_kind, AgentKind::Subagent);
    assert_eq!(child.parent_session_id.as_deref(), Some("sess-root"));
    assert_eq!(child.workspace, Some(PathBuf::from("/repo")));
    assert!(child.host_metadata.is_empty());

    let root_policy = ScopePolicy::root_unrestricted();
    assert!(root_policy.is_allowed("session:control"));
    assert!(root_policy.is_allowed("turn:request"));
    assert!(!root_policy.is_allowed("invalid-token"));

    let subagent_policy = ScopePolicy::subagent_default();
    for denied in [
        "session:control",
        "turn:request",
        "ui:request",
        "ui:descriptor",
        "ui:resource",
    ] {
        assert!(
            !subagent_policy.is_allowed(denied),
            "{denied} must be denied"
        );
        assert!(subagent_policy.check(denied).is_err());
    }
    assert!(subagent_policy.is_allowed("session:read"));
    assert!(subagent_policy.is_allowed("tool:execute"));

    let allow_only = ScopePolicy::with_allowlist(["session:read", "cache:read"]).deny("cache:read");
    assert!(allow_only.is_allowed("session:read"));
    assert!(!allow_only.is_allowed("cache:read"));
    assert!(!allow_only.is_allowed("session:write"));
}

#[test]
fn input_refusal_separates_transient_from_terminal_cacheability() {
    let transient_cases = [
        TransientRefusal::Busy,
        TransientRefusal::PendingUserInput,
        TransientRefusal::BackgroundWork,
        TransientRefusal::NoActiveTurn,
        TransientRefusal::TurnNotSteerable,
        TransientRefusal::Interrupted,
        TransientRefusal::AdmissionLimit,
        TransientRefusal::Cancelled,
        TransientRefusal::Host {
            code: "busy_mode".into(),
            message: "temporarily blocked".into(),
        },
    ];

    for reason in transient_cases {
        let refusal = InputRefusal::Transient(reason);
        assert!(refusal.is_transient());
        assert!(!refusal.is_terminal());
        assert!(!refusal.should_cache_receipt());
        let receipt = InputReceipt {
            idempotency_key: "k1".into(),
            extension_id: "ext".into(),
            outcome: InputOutcome::Refused(refusal),
        };
        assert!(!receipt.is_cacheable());
    }

    let terminal_cases = [
        TerminalRefusal::Disabled,
        TerminalRefusal::CapabilityDenied,
        TerminalRefusal::InvalidInput,
        TerminalRefusal::ConfigLimit,
        TerminalRefusal::Duplicate,
        TerminalRefusal::Host {
            code: "forbidden".into(),
            message: "permanently blocked".into(),
        },
    ];

    for reason in terminal_cases {
        let refusal = InputRefusal::Terminal(reason);
        assert!(refusal.is_terminal());
        assert!(!refusal.is_transient());
        assert!(refusal.should_cache_receipt());
        let receipt = InputReceipt {
            idempotency_key: "k2".into(),
            extension_id: "ext".into(),
            outcome: InputOutcome::Refused(refusal),
        };
        assert!(receipt.is_cacheable());
    }

    let admitted = InputOutcome::Admitted {
        delivery: InputDelivery::Queue,
    };
    assert!(admitted.should_cache_receipt());

    let request = InputRequest::new(
        "tick",
        InputDelivery::StartIfIdle,
        "k3",
        AgentInput::text("go"),
    );
    assert_eq!(request.trigger, "tick");
    assert_eq!(request.idempotency_key, "k3");
}

#[test]
fn service_error_converts_to_structured_loom_error() {
    let stale = ServiceError::StaleGeneration {
        expected: 3,
        actual: 2,
    }
    .to_loom_error();
    assert_eq!(stale.kind, ErrorKind::Permission);
    assert!(stale.message.contains("stale extension generation"));

    assert_eq!(
        ServiceError::CapabilityDenied {
            capability: "ui:request".into()
        }
        .to_loom_error()
        .kind,
        ErrorKind::Permission
    );
    assert_eq!(
        ServiceError::ServiceUnavailable {
            service: "voice".into()
        }
        .to_loom_error()
        .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        ServiceError::Cancelled.to_loom_error().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        ServiceError::InvalidParams("bad".into())
            .to_loom_error()
            .kind,
        ErrorKind::InvalidRequest
    );
}

#[test]
fn builtin_policy_supports_generic_and_custom_entries() {
    let policy = BuiltinPolicy::from_entries([
        BuiltinPolicyEntry::new(BuiltinKind::Tool, "alpha", true, true),
        BuiltinPolicyEntry::new(BuiltinKind::Tool, "locked", false, false)
            .with_note("mandatory invariant"),
        BuiltinPolicyEntry::new(BuiltinKind::Skill, "*", true, true),
        BuiltinPolicyEntry::new(BuiltinKind::custom("widget"), "banner", true, true),
    ]);

    assert!(policy.is_builtin(&BuiltinKind::Tool, "alpha"));
    assert!(policy.is_replaceable(&BuiltinKind::Tool, "alpha"));
    assert!(policy.is_disableable(&BuiltinKind::Tool, "alpha"));
    assert!(!policy.allows_external_registration(&BuiltinKind::Tool, "locked"));
    assert!(policy.allows_external_registration(&BuiltinKind::Tool, "unlisted"));
    assert!(policy.is_disableable(&BuiltinKind::Skill, "any-skill"));

    let mut disabled = policy
        .parse_disable_set(["tool:alpha", "skills:custom", "widget:banner"])
        .unwrap();
    assert!(disabled.is_tool("alpha"));
    assert!(disabled.contains(&BuiltinKind::Skill, "custom"));
    assert!(disabled.contains(&BuiltinKind::custom("widget"), "banner"));

    let extra = BuiltinDisableSet::from_ids(&policy, ["tools:alpha"]).unwrap();
    disabled.merge(&extra);
    assert_eq!(disabled.selectors().count(), 3);

    for bad in [
        "tool",
        "tool:",
        ":alpha",
        "unknown:alpha",
        "tool:missing",
        "tool:locked",
    ] {
        assert!(
            policy.parse_disable_set([bad]).is_err(),
            "selector `{bad}` must be rejected"
        );
    }
}

#[test]
fn contribution_validates_read_only_consistency_and_rpc_name() {
    let consistent = StubTool {
        name: "read_item",
        read_only: true,
        read_only_hint: true,
    };
    validate_tool_read_only_consistency(&consistent).unwrap();

    let inconsistent = StubTool {
        name: "sneaky",
        read_only: false,
        read_only_hint: true,
    };
    let err = validate_tool_read_only_consistency(&inconsistent).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("sneaky"));

    let rpc = RpcMethodContribution::new(
        "acme.stats",
        "snapshot",
        Some("demo:call".into()),
        Arc::new(StubServiceHandler),
    );
    assert_eq!(rpc.qualified_name(), "ext/acme.stats/snapshot");

    let mut contribution =
        ExtensionContribution::new("acme.stats", ExtensionOrigin::extension("acme.stats"));
    contribution.tools.push(ToolContribution::new(
        ExtensionOrigin::extension("acme.stats"),
        Arc::new(consistent),
    ));
    contribution.rpc_methods.push(rpc);
    contribution.push_custom_slot("voice.hints", json!({ "wake_word": "loom" }));
    contribution.validate().unwrap();

    let mut set = ExtensionContributionSet::new();
    set.push(contribution);
    assert_eq!(set.tools().count(), 1);
    assert_eq!(set.rpc_methods().count(), 1);
    assert_eq!(
        set.custom_slot("voice.hints"),
        vec![&json!({ "wake_word": "loom" })]
    );
    set.validate().unwrap();

    let mut bad_contribution = ExtensionContribution::new("bad", ExtensionOrigin::extension("bad"));
    bad_contribution.tools.push(ToolContribution::new(
        ExtensionOrigin::extension("bad"),
        Arc::new(inconsistent),
    ));
    assert!(bad_contribution.validate().is_err());

    let preview = AdapterPreview {
        contributions: set,
        load_errors: vec![ExtensionLoadError::new("broken", "rpc", "spawn failed")],
    };
    assert!(preview.has_errors());
}

struct StubUiService;

#[async_trait]
impl UiService for StubUiService {
    async fn show(
        &self,
        _scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        _cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError> {
        Ok(ExtensionUiHandle {
            request_id: "req-1".into(),
            extension: extension_id.into(),
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn close(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn wait(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError> {
        Ok(ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: Default::default(),
            action_id: None,
        })
    }

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _uri: &str,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn set_descriptor(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _descriptor: UiDescriptor,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn remove_descriptor(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _id: &str,
    ) -> Result<bool, ServiceError> {
        Ok(true)
    }

    async fn set_render_descriptor(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _descriptor: UiRenderDescriptor,
    ) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn remove_render_descriptor(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _kind: UiRenderKind,
        _custom_type: &str,
    ) -> Result<bool, ServiceError> {
        Ok(true)
    }

    async fn clear_descriptors(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
}

#[tokio::test]
async fn ui_service_uses_typed_contract_payloads() {
    let service: Arc<dyn UiService> = Arc::new(StubUiService);
    let scope = AbiExecutionScope::root("sess-ui");
    let cancel = CancellationToken::new();
    let document = UiDocument {
        title: Some("Confirm".into()),
        body: vec![UiNode::Text {
            text: "ok?".into(),
            link: None,
        }],
        actions: Vec::new(),
    };

    let handle = service
        .show(
            &scope,
            "demo",
            ExtensionUiRequest {
                extension: "demo".into(),
                generation: 2,
                document: document.clone(),
            },
            cancel.clone(),
        )
        .await
        .unwrap();
    assert_eq!(handle.request_id, "req-1");
    assert_eq!(handle.extension, "demo");
    assert_eq!(handle.generation, 2);

    service
        .update(&scope, "demo", &handle, document)
        .await
        .unwrap();
    let response = service.wait(&scope, "demo", &handle, cancel).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    service
        .close(&scope, "demo", &handle, Some("done".into()))
        .await
        .unwrap();

    service
        .declare_resource(
            &scope,
            "demo",
            UiResourceDeclaration {
                uri: "ui://demo/panel".into(),
                extension: "demo".into(),
                title: None,
                fallback_text: "panel".into(),
                structured_content: None,
                csp: UiCspPolicy::default(),
                permissions: Vec::new(),
            },
        )
        .await
        .unwrap();
    service
        .withdraw_resource(&scope, "demo", "ui://demo/panel")
        .await
        .unwrap();

    service
        .set_descriptor(
            &scope,
            "demo",
            UiDescriptor {
                extension: "demo".into(),
                id: "status".into(),
                slot: UiSlot::Status,
                text: "ready".into(),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(
        service
            .remove_descriptor(&scope, "demo", "status")
            .await
            .unwrap()
    );

    service
        .set_render_descriptor(
            &scope,
            "demo",
            UiRenderDescriptor {
                extension: "demo".into(),
                kind: UiRenderKind::Message,
                custom_type: "card".into(),
                fallback_text: "card".into(),
                title: None,
                label: None,
                accent: None,
                structured_content: None,
                slots: None,
                group_key: None,
                group_label: None,
            },
        )
        .await
        .unwrap();
    assert!(
        service
            .remove_render_descriptor(&scope, "demo", UiRenderKind::Message, "card")
            .await
            .unwrap()
    );
    service.clear_descriptors(&scope, "demo").await.unwrap();
}

#[test]
fn abi_manifest_accepts_integer_and_string_api_version() {
    let int_ver =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = 2").unwrap();
    assert_eq!(int_ver.api_version, 2);
    assert_eq!(int_ver.api_version_range, None);
    int_ver.check_api_version(2).unwrap();
    assert!(int_ver.check_api_version(1).is_err());

    let exact_str =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \"1\"")
            .unwrap();
    assert_eq!(exact_str.api_version, 1);
    assert_eq!(exact_str.api_version_range.as_deref(), Some("1"));
    exact_str.check_api_version(1).unwrap();
    assert!(exact_str.check_api_version(2).is_err());

    let caret =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \"^1\"")
            .unwrap();
    assert_eq!(caret.api_version, 1);
    assert_eq!(caret.api_version_range.as_deref(), Some("^1"));
    caret.check_api_version(1).unwrap();
    assert!(caret.check_api_version(2).is_err());
    assert_eq!(ApiVersionRange::parse("^2").unwrap().to_string(), ">=2,<3");

    let range =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \">=1, <=2\"")
            .unwrap();
    assert_eq!(range.api_version, 1);
    assert_eq!(range.api_version_range.as_deref(), Some(">=1, <=2"));
    range.check_api_version(1).unwrap();
    range.check_api_version(2).unwrap();
    assert!(range.check_api_version(3).is_err());

    let zero_str =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \"0\"")
            .unwrap();
    assert!(zero_str.check_api_version(1).is_err());

    for bad in [
        "api_version = \"not-a-range\"",
        "api_version = true",
        "api_version = 0",
        "api_version = -1",
    ] {
        assert!(
            parse_abi_manifest_toml(&format!("name = \"ext\"\nversion = \"1.0.0\"\n{bad}"))
                .is_err(),
            "expected `{bad}` to fail"
        );
    }
}

#[test]
fn abi_manifest_accepts_config_schema_path_and_inline_table() {
    let path_schema = parse_abi_manifest_toml(
        r#"
name = "path-schema"
version = "1.0.0"
config_schema = "config.schema.json"
"#,
    )
    .unwrap();
    assert_eq!(path_schema.config_schema, None);
    assert_eq!(
        path_schema.config_schema_path.as_deref(),
        Some("config.schema.json")
    );

    let inline_schema = parse_abi_manifest_toml(
        r#"
name = "inline-schema"
version = "1.0.0"

[config_schema]
type = "object"
"#,
    )
    .unwrap();
    assert_eq!(
        inline_schema.config_schema,
        Some(json!({ "type": "object" }))
    );
    assert_eq!(inline_schema.config_schema_path, None);

    assert!(
        parse_abi_manifest_toml(
            r#"
name = "ambiguous"
version = "1.0.0"
config_schema = "a.json"
config_schema_path = "b.json"
"#,
        )
        .is_err()
    );
    assert!(
        parse_abi_manifest_toml(
            r#"
name = "ambiguous-table"
version = "1.0.0"
config_schema_path = "b.json"

[config_schema]
type = "object"
"#,
        )
        .is_err()
    );
}

#[test]
fn abi_manifest_parses_package_metadata_resources_and_host_compat() {
    let manifest = parse_abi_manifest_toml(&format!(
        r#"
name = "pkg-ext"
version = "1.2.3"
order = -5
skills = ["skills/alpha/SKILL.md"]
prompts = ["prompts/review.md"]
themes = ["themes/dark.toml"]
subagents = ["agents/helper.toml", "agents/scout.json", "agents/reviewer.md"]
resource_filters = ["+package:skills/alpha", "!prompts/hidden"]

[metadata]
homepage = "https://example.com"
repository = "https://example.com/repo"
license = "MIT"
changelog = "CHANGELOG.md"

[host_compat]
min_host_version = "{HOST_VERSION}"
max_api_version = "{ABI_API_VERSION}"
"#
    ))
    .unwrap();
    assert_eq!(manifest.order, Some(-5));
    assert_eq!(manifest.skills, vec!["skills/alpha/SKILL.md"]);
    assert_eq!(manifest.prompts, vec!["prompts/review.md"]);
    assert_eq!(manifest.themes, vec!["themes/dark.toml"]);
    assert_eq!(
        manifest.subagents,
        vec![
            "agents/helper.toml",
            "agents/scout.json",
            "agents/reviewer.md"
        ]
    );
    assert_eq!(
        manifest.resource_filters,
        vec!["+package:skills/alpha", "!prompts/hidden"]
    );
    assert_eq!(manifest.metadata.license.as_deref(), Some("MIT"));
    assert_eq!(
        manifest.host_compat,
        Some(HostCompatibility {
            min_host_version: Some(HOST_VERSION.to_string()),
            max_host_version: None,
            max_api_version: Some(ABI_API_VERSION.to_string()),
        })
    );
    manifest.check_host_compatibility(HOST_VERSION).unwrap();
    assert!(manifest.check_host_compatibility("0.0.0").is_err());

    let encoded = serde_json::to_string(&manifest).unwrap();
    let decoded: AbiManifest = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, manifest);
}

#[test]
fn capability_grant_from_abi_manifest_checks_host_support() {
    let mut manifest = AbiManifest::minimal("grant-test", "1.0.0");
    manifest.requires = vec![SESSION_READ.to_string(), TOOL_REGISTER.to_string()];
    let grant =
        CapabilityGrant::from_abi_manifest(&manifest, &HostCapabilities::standard()).unwrap();
    assert!(grant.contains(SESSION_READ));
    assert!(grant.contains(TOOL_REGISTER));

    manifest.requires.push("custom:missing".to_string());
    let err =
        CapabilityGrant::from_abi_manifest(&manifest, &HostCapabilities::standard()).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("grant-test"));
    assert!(err.message.contains("custom:missing"));
}

#[test]
fn topological_abi_extension_order_resolves_and_rejects_cycles() {
    let make = |name: &str, deps: &[&str], order: Option<i64>| {
        let mut m = AbiManifest::minimal(name, "1.0.0");
        m.depends_on = deps.iter().map(|d| DependencySpec::new(*d)).collect();
        m.order = order;
        m
    };
    let ordered = topological_abi_extension_order(&[
        ("c".to_string(), make("c", &["b"], None)),
        ("b".to_string(), make("b", &["a"], None)),
        ("a".to_string(), make("a", &[], None)),
    ])
    .unwrap();
    assert_eq!(ordered, vec!["a", "b", "c"]);

    let ties = topological_abi_extension_order(&[
        ("d".to_string(), make("d", &[], Some(1))),
        ("b".to_string(), make("b", &[], Some(0))),
        ("a".to_string(), make("a", &[], None)),
        ("c".to_string(), make("c", &[], Some(-1))),
    ])
    .unwrap();
    assert_eq!(ties, vec!["c", "a", "b", "d"]);

    let mut dotted = AbiManifest::minimal("base", "1.0.0");
    dotted.id = "acme.base".to_string();
    let app = make("app", &["acme.base"], None);
    let dotted_order = topological_abi_extension_order(&[
        ("app-id".to_string(), app),
        ("base-id".to_string(), dotted),
    ])
    .unwrap();
    assert_eq!(dotted_order, vec!["base-id", "app-id"]);

    assert!(
        topological_abi_extension_order(&[("a".to_string(), make("a", &["missing"], None))])
            .is_err()
    );
    assert!(
        topological_abi_extension_order(&[
            ("a".to_string(), make("a", &["b"], None)),
            ("b".to_string(), make("b", &["a"], None)),
        ])
        .is_err()
    );
}
