//! Tools contributed by [`super::PlanExtension`].

use std::io::Write;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::PlanExtShared;
use crate::permission::PlanModeState;

fn write_confined_plan_file(
    plan: &PlanModeState,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    if !plan.plan_path_is_confined() {
        return Err(format!(
            "refusing to write plan through a symlinked path: {}",
            plan.plan_path().display()
        ));
    }
    std::fs::create_dir_all(plan.plan_dir()).map_err(|err| {
        format!(
            "failed to create plan directory {}: {err}",
            plan.plan_dir().display()
        )
    })?;
    if !plan.plan_path_is_confined() {
        return Err(format!(
            "refusing to write plan through a symlinked path: {}",
            plan.plan_path().display()
        ));
    }
    let path = plan.plan_path();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(&path)
        .map_err(|err| format!("failed to write plan {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed to inspect plan {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "refusing to write plan to non-regular file: {}",
            path.display()
        ));
    }
    file.set_len(0)
        .map_err(|err| format!("failed to truncate plan {}: {err}", path.display()))?;
    file.write_all(bytes)
        .map_err(|err| format!("failed to write plan {}: {err}", path.display()))?;
    Ok(path)
}

pub const ENTER_PLAN_MODE_TOOL: &str = "enter_plan_mode";
pub const EXIT_PLAN_MODE_TOOL: &str = "exit_plan_mode";
pub const WRITE_PLAN_TOOL: &str = "write_plan";

pub struct EnterPlanModeTool {
    shared: PlanExtShared,
}

impl EnterPlanModeTool {
    pub fn new(shared: PlanExtShared) -> Self {
        Self { shared }
    }
}

#[async_trait]
impl Tool for EnterPlanModeTool {
    fn name(&self) -> &str {
        ENTER_PLAN_MODE_TOOL
    }

    fn description(&self) -> &str {
        "Enter read-only planning mode: inspect the workspace, author the plan with write_plan, then call exit_plan_mode for user approval."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let scope = self.shared.current_scope();
        self.shared.set_active_and_sync(true, &scope).await;
        ToolResult::text(format!(
            "plan mode enabled; write your plan to {} then call exit_plan_mode",
            self.shared.plan().plan_path().display()
        ))
    }
}

#[derive(Debug, Deserialize)]
struct WritePlanArgs {
    content: String,
}

/// Confined plan-file authoring tool owned by [`super::PlanExtension`].
///
/// Writes strictly to the session's confined plan file after refusing any
/// symlinked path component. Never widens or bypasses `PermissionPolicy`.
pub struct WritePlanTool {
    shared: PlanExtShared,
}

impl WritePlanTool {
    pub fn new(shared: PlanExtShared) -> Self {
        Self { shared }
    }
}

#[async_trait]
impl Tool for WritePlanTool {
    fn name(&self) -> &str {
        WRITE_PLAN_TOOL
    }

    fn description(&self) -> &str {
        "Write or replace the active session plan markdown file inside the confined plans directory."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Plan markdown content"
                }
            },
            "required": ["content"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default().with_file_edit_hint(true)
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        if !self.shared.plan().is_active() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "write_plan is only available while plan mode is active; call enter_plan_mode first",
            );
        }
        let args = match parse_tool_args::<WritePlanArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let plan = self.shared.plan();
        let path = match write_confined_plan_file(plan, args.content.as_bytes()) {
            Ok(path) => path,
            Err(err) => return ToolResult::error(err),
        };
        let scope = self.shared.current_scope();
        self.shared.set_active_and_sync(true, &scope).await;
        ToolResult::text(format!("plan updated at {}", path.display()))
    }
}

#[derive(Debug, Deserialize)]
struct ExitPlanModeArgs {
    plan: String,
}

pub struct ExitPlanModeTool {
    shared: PlanExtShared,
}

impl ExitPlanModeTool {
    pub fn new(shared: PlanExtShared) -> Self {
        Self { shared }
    }
}

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        EXIT_PLAN_MODE_TOOL
    }

    fn description(&self) -> &str {
        "Submit the final plan for user approval: writes the plan to the plan file and leaves plan mode once approved."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "Final plan markdown"
                }
            },
            "required": ["plan"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default().with_file_edit_hint(true)
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let plan = self.shared.plan();
        if !plan.is_active() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "exit_plan_mode is only available while plan mode is active; call enter_plan_mode first",
            );
        }
        let args = match parse_tool_args::<ExitPlanModeArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let path = match write_confined_plan_file(plan, args.plan.as_bytes()) {
            Ok(path) => path,
            Err(err) => return ToolResult::error(err),
        };
        let scope = self.shared.current_scope();
        self.shared.set_active_and_sync(false, &scope).await;
        ToolResult::text(format!(
            "plan saved to {}; plan mode disabled",
            path.display()
        ))
    }
}
