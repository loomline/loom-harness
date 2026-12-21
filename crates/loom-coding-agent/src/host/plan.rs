//! Runtime [`PlanState`] adapter over the coding-agent [`PlanModeState`].
//!
//! The coding plan state owns the plan path (confined under the session state
//! directory), the active flag shared with plan tools, and the permission
//! overlay semantics (explicit rules win, `exit_plan_mode` asks, read-only
//! calls stay allowed, plan-path writes require confinement).

use loom_core::{LoomError, PermissionDecision, PermissionRequest};
use loom_runtime::session::SessionPlanState as PlanState;

use crate::permission::PlanModeState;

/// Runtime plan-state seam backed by a coding-agent [`PlanModeState`].
#[derive(Clone)]
pub struct CodingPlanState {
    plan: PlanModeState,
}

impl CodingPlanState {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }

    pub fn plan_state(&self) -> &PlanModeState {
        &self.plan
    }
}

impl PlanState for CodingPlanState {
    fn is_active(&self) -> bool {
        self.plan.is_active()
    }

    fn set_active(&self, active: bool) -> Result<(), LoomError> {
        self.plan.set_active(active);
        Ok(())
    }

    fn contents(&self) -> Option<String> {
        self.plan.plan_contents()
    }

    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision {
        self.plan
            .overlay_permission(base, base_has_matching_rule, request)
    }
}
