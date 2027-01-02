//! Slash command, RPC handlers, session-log persistence, and generic UI
//! descriptor/document helpers for [`super::PlanExtension`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, CommandContext, CommandOutcome, HostServiceRouter,
    RichCommandSpec, SERVICE_SESSION_LOG, SERVICE_UI, ServiceCall, ServiceError, ServiceHandler,
};
use loom_ui_contract::{UiDescriptor, UiDescriptorLevel, UiDocument, UiNode, UiSlot};
use serde_json::{Value, json};

use super::PlanExtShared;

pub const PLAN_EXTENSION_ID: &str = "plan";
pub const PLAN_STATE_KEY: &str = "state";
pub const PLAN_FOOTER_DESCRIPTOR_ID: &str = "status";

/// Persist plan mode state in the branch-aware session log via `SERVICE_SESSION_LOG`.
pub(super) async fn persist_plan_state(
    router: &Arc<dyn HostServiceRouter>,
    generation: u64,
    scope: &AbiExecutionScope,
    active: bool,
    plan_path: &std::path::Path,
    lease: Option<&loom_ext::abi::CallLease>,
) {
    // Plan status already renders in the footer descriptor (`sync_footer_descriptor`);
    // duplicating `status` on ExtensionState adds a redundant `"state: plan"` badge.
    let params = json!({
        "key": PLAN_STATE_KEY,
        "value": {
            "active": active,
            "plan_file": plan_path.to_string_lossy(),
        },
        "status": Value::Null,
    });
    let mut call = ServiceCall::new(
        PLAN_EXTENSION_ID,
        generation,
        scope.clone(),
        CancellationToken::new(),
        SERVICE_SESSION_LOG,
        "set_state",
        params,
    );
    call.lease = lease.cloned();
    if let Err(err) = router.invoke(call).await {
        tracing::debug!(error = %err, "plan extension failed to persist state");
    }
}

/// Read the latest branch-local plan state from `SERVICE_SESSION_LOG`.
pub(super) async fn read_persisted_plan_state(
    router: &Arc<dyn HostServiceRouter>,
    generation: u64,
    scope: &AbiExecutionScope,
) -> Option<(bool, Option<String>)> {
    let call = ServiceCall::new(
        PLAN_EXTENSION_ID,
        generation,
        scope.clone(),
        CancellationToken::new(),
        SERVICE_SESSION_LOG,
        "read_entries",
        json!({}),
    );
    let response = router.invoke(call).await.ok()?;
    let entries = response.get("entries")?.as_array()?;
    let mut latest: Option<(bool, Option<String>)> = None;
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("state") {
            continue;
        }
        if entry.get("key").and_then(Value::as_str) != Some(PLAN_STATE_KEY) {
            continue;
        }
        let Some(value) = entry.get("value") else {
            continue;
        };
        let active = value
            .get("active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let plan_file = value
            .get("plan_file")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        latest = Some((active, plan_file));
    }
    latest
}

/// Update or remove the footer status descriptor via `SERVICE_UI`.
pub(super) async fn sync_footer_descriptor(
    router: &Arc<dyn HostServiceRouter>,
    generation: u64,
    scope: &AbiExecutionScope,
    active: bool,
    lease: Option<&loom_ext::abi::CallLease>,
) {
    let mut call = if active {
        let descriptor = UiDescriptor {
            extension: PLAN_EXTENSION_ID.to_string(),
            id: PLAN_FOOTER_DESCRIPTOR_ID.to_string(),
            slot: UiSlot::Footer,
            text: "plan".to_string(),
            title: Some("Plan Mode".to_string()),
            detail: Some("read-only planning active".to_string()),
            level: Some(UiDescriptorLevel::Info),
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        };
        ServiceCall::new(
            PLAN_EXTENSION_ID,
            generation,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "set_descriptor",
            json!({ "descriptor": descriptor }),
        )
    } else {
        ServiceCall::new(
            PLAN_EXTENSION_ID,
            generation,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "remove_descriptor",
            json!({ "id": PLAN_FOOTER_DESCRIPTOR_ID }),
        )
    };
    call.lease = lease.cloned();
    let _ = router.invoke(call).await;
}

/// Build a generic [`UiDocument`] modal presenting the current plan.
pub fn plan_ui_document(plan_path: &std::path::Path, contents: Option<&str>) -> UiDocument {
    let raw = contents
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("(no plan yet)");
    let max_text = loom_ui_contract::MAX_UI_TEXT_BYTES.saturating_sub(128);
    let mut body = vec![UiNode::Text {
        text: plan_path.display().to_string(),
        link: None,
    }];
    let mut remaining = raw;
    let mut chunk_count = 0usize;
    while !remaining.is_empty() && chunk_count < 8 {
        let end = if remaining.len() <= max_text {
            remaining.len()
        } else {
            let mut idx = max_text;
            while idx > 0 && !remaining.is_char_boundary(idx) {
                idx -= 1;
            }
            if idx == 0 {
                break;
            }
            idx
        };
        body.push(UiNode::Markdown {
            text: remaining[..end].to_string(),
        });
        remaining = &remaining[end..];
        chunk_count += 1;
    }
    UiDocument {
        title: Some("Plan".to_string()),
        body,
        actions: Vec::new(),
    }
}

async fn try_show_plan_modal(
    shared: &PlanExtShared,
    scope: &AbiExecutionScope,
    lease: Option<&loom_ext::abi::CallLease>,
) -> bool {
    let Some((generation, router)) = shared.router() else {
        return false;
    };
    let document = plan_ui_document(
        &shared.plan().plan_path(),
        shared.plan().plan_contents().as_deref(),
    );
    let mut call = ServiceCall::new(
        PLAN_EXTENSION_ID,
        generation,
        scope.clone(),
        CancellationToken::new(),
        SERVICE_UI,
        "show",
        json!({ "document": document }),
    );
    call.lease = lease.cloned();
    router.invoke(call).await.is_ok()
}

fn format_plan_status(shared: &PlanExtShared) -> String {
    let plan = shared.plan();
    let state = if plan.is_active() {
        "active"
    } else {
        "inactive"
    };
    match plan.plan_contents() {
        Some(contents) => format!(
            "plan mode: {state}\nplan ({}):\n{contents}",
            plan.plan_path().display()
        ),
        None => format!(
            "plan mode: {state}\nno plan yet ({})",
            plan.plan_path().display()
        ),
    }
}

/// `/plan [status|on|off|view]` command contributed by [`super::PlanExtension`].
pub struct PlanAbiCommand {
    shared: PlanExtShared,
}

impl PlanAbiCommand {
    pub fn new(shared: PlanExtShared) -> Self {
        Self { shared }
    }
}

#[async_trait]
impl AbiCommand for PlanAbiCommand {
    fn spec(&self) -> RichCommandSpec {
        RichCommandSpec {
            name: "plan".to_string(),
            description: Some("Show the plan or toggle plan mode".to_string()),
            argument_hint: Some("[status|on|off|view]".to_string()),
            overrides_local: true,
            ..RichCommandSpec::new("plan")
        }
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        let output = match args.trim().to_ascii_lowercase().as_str() {
            "" | "status" => format_plan_status(&self.shared),
            "on" => {
                self.shared.set_active_and_sync(true, &ctx.scope).await;
                "plan mode enabled".to_string()
            }
            "off" => {
                self.shared.set_active_and_sync(false, &ctx.scope).await;
                "plan mode disabled".to_string()
            }
            "view" => {
                let _ = try_show_plan_modal(&self.shared, &ctx.scope, None).await;
                match self.shared.plan().plan_contents() {
                    Some(contents) => format!(
                        "plan ({}):\n{contents}",
                        self.shared.plan().plan_path().display()
                    ),
                    None => format!("no plan yet ({})", self.shared.plan().plan_path().display()),
                }
            }
            _ => {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "usage: /plan [status|on|off|view]",
                ));
            }
        };
        Ok(CommandOutcome {
            output: Some(output),
            output_mode: None,
        })
    }
}

/// RPC handler backing `ext/plan/status`, `ext/plan/toggle`, and `ext/plan/view`.
pub struct PlanRpcHandler {
    shared: PlanExtShared,
    method: &'static str,
}

impl PlanRpcHandler {
    pub fn new(shared: PlanExtShared, method: &'static str) -> Self {
        Self { shared, method }
    }
}

#[async_trait]
impl ServiceHandler for PlanRpcHandler {
    fn service_name(&self) -> &str {
        PLAN_EXTENSION_ID
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match self.method {
            "status" => {
                let plan = self.shared.plan();
                Ok(json!({
                    "active": plan.is_active(),
                    "plan_file": plan.plan_path().to_string_lossy(),
                    "contents": plan.plan_contents(),
                }))
            }
            "toggle" => {
                let next = match call.params.get("active") {
                    Some(Value::Bool(active)) => *active,
                    Some(Value::Null) | None => !self.shared.plan().is_active(),
                    Some(_) => {
                        return Err(ServiceError::InvalidParams(
                            "ext/plan/toggle `active` must be a boolean".to_string(),
                        ));
                    }
                };
                self.shared
                    .set_active_and_sync_with_lease(next, &call.scope, call.lease.as_ref())
                    .await;
                let plan = self.shared.plan();
                Ok(json!({
                    "active": plan.is_active(),
                    "plan_file": plan.plan_path().to_string_lossy(),
                    "contents": plan.plan_contents(),
                }))
            }
            "view" => {
                let shown =
                    try_show_plan_modal(&self.shared, &call.scope, call.lease.as_ref()).await;
                let plan = self.shared.plan();
                Ok(json!({
                    "active": plan.is_active(),
                    "plan_file": plan.plan_path().to_string_lossy(),
                    "contents": plan.plan_contents(),
                    "shown": shown,
                }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown plan RPC method `{other}`"
            ))),
        }
    }
}
