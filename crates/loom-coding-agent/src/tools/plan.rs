use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::permission::PlanModeState;

pub struct EnterPlanModeTool {
    plan: PlanModeState,
}

impl EnterPlanModeTool {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Tool for EnterPlanModeTool {
    fn name(&self) -> &str {
        "enter_plan_mode"
    }

    fn description(&self) -> &str {
        "Enter read-only planning mode: inspect the workspace, write a plan to the session plans directory, then call exit_plan_mode for user approval."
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
        self.plan.set_active(true);
        ToolResult::text(format!(
            "plan mode enabled; write your plan to {} then call exit_plan_mode",
            self.plan.plan_path().display()
        ))
    }
}

#[derive(Debug, Deserialize)]
struct ExitPlanModeArgs {
    plan: String,
}

pub struct ExitPlanModeTool {
    plan: PlanModeState,
}

impl ExitPlanModeTool {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        "exit_plan_mode"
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
        if !self.plan.is_active() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "exit_plan_mode is only available while plan mode is active; call enter_plan_mode first",
            );
        }
        let args = match parse_tool_args::<ExitPlanModeArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let path = match self.plan.write_plan_file_confined(args.plan.as_bytes()) {
            Ok(path) => path,
            Err(err) => return ToolResult::error(err),
        };
        self.plan.set_active(false);
        ToolResult::text(format!(
            "plan saved to {}; plan mode disabled",
            path.display()
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use loom_core::CancellationToken;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn exit_plan_mode_rejects_inactive_plan_mode_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let plan = PlanModeState::new(&workspace, "sess1");
        let tool = ExitPlanModeTool::new(plan.clone());
        let ctx = ToolContext {
            call_id: "c1".into(),
            tool_name: "exit_plan_mode".into(),
            cancel: CancellationToken::new(),
            updates: None,
            nested_depth: 0,
            ..Default::default()
        };
        let result = tool.execute(json!({"plan": "new plan"}), ctx).await;
        assert!(result.is_error, "{result:?}");
        assert_eq!(
            result.error_kind_of(),
            Some(loom_core::ErrorKind::InvalidRequest)
        );
        assert!(!plan.plan_path().exists());
        assert!(!plan.is_active());
    }

    #[tokio::test]
    async fn exit_plan_mode_refuses_symlinked_plan_target() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let plan = PlanModeState::new(&workspace, "sess1");
        std::fs::create_dir_all(plan.plan_dir()).unwrap();
        let outside = dir.path().join("target.txt");
        std::fs::write(&outside, "keep").unwrap();
        symlink(&outside, plan.plan_path()).unwrap();
        plan.set_active(true);
        let tool = ExitPlanModeTool::new(plan.clone());
        let ctx = ToolContext {
            call_id: "c1".into(),
            tool_name: "exit_plan_mode".into(),
            cancel: CancellationToken::new(),
            updates: None,
            nested_depth: 0,
            ..Default::default()
        };
        let result = tool.execute(json!({"plan": "new plan"}), ctx).await;
        assert!(result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert!(plan.is_active(), "failed exit must not leave plan mode");
    }

    #[tokio::test]
    async fn exit_plan_mode_refuses_non_regular_plan_target() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let plan = PlanModeState::new(&workspace, "sess-dir");
        std::fs::create_dir_all(plan.plan_path()).unwrap();
        plan.set_active(true);
        let tool = ExitPlanModeTool::new(plan.clone());
        let ctx = ToolContext {
            call_id: "c1".into(),
            tool_name: "exit_plan_mode".into(),
            cancel: CancellationToken::new(),
            updates: None,
            nested_depth: 0,
            ..Default::default()
        };
        let result = tool.execute(json!({"plan": "new plan"}), ctx).await;
        assert!(result.is_error, "{result:?}");
        assert!(plan.is_active(), "failed exit must not leave plan mode");
    }
}
