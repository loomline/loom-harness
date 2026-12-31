//! Descriptor-driven permission mode resolution, safe cycling, local `/mode`
//! completions, and quick-switch helpers. Zero hardcoded mode IDs live here.

use loom_app_client::{
    ApprovalMode, ClientError, PendingInteraction, PermissionModeDescriptor, PermissionModeRisk,
    ServerCapabilities, TriggerItem, TriggerKind,
};

use crate::transcript::NoticeLevel;

use super::effects::Effect;
use super::modals::Modal;
use super::state::AppState;

/// Stashed approval resolution waiting for a quick-switch `SetPermissionMode`
/// RPC to commit before emitting `ResolveInteraction` on the control lane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingQuickSwitchApproval {
    pub(crate) id: u64,
    pub(crate) session_id: String,
    pub(crate) interaction: PendingInteraction,
    pub(crate) resolution: loom_app_client::InteractionResolution,
}

impl AppState {
    pub(super) fn try_quick_switch_approval(
        &mut self,
        key: crate::input::KeyStroke,
    ) -> Option<Vec<Effect>> {
        if self.read_only {
            return None;
        }
        let interaction = match self.modals.top() {
            Some(Modal::Approval {
                interaction,
                feedback: None,
                guard_until,
                ..
            }) if !guard_until.is_some_and(|until| std::time::Instant::now() < until) => {
                interaction
            }
            _ => return None,
        };
        if !super::modal_keys::plain_char(key).is_some_and(|c| c.eq_ignore_ascii_case(&'g')) {
            return None;
        }
        let target_id = quick_switch_target(
            &self.capabilities,
            self.info.permission_mode.as_deref(),
            interaction,
        )?
        .id
        .clone();
        let interaction = interaction.clone();
        let id = self.next_quick_switch_id();
        self.pending_quick_switch.push(PendingQuickSwitchApproval {
            id,
            session_id: self.session_id.clone(),
            interaction,
            resolution: loom_app_client::InteractionResolution::approved_with_scope(
                loom_app_client::GrantScope::Once,
            ),
        });
        if let Some(modal) = self.modals.pop() {
            self.cleanup_closed_modal(&modal);
        }
        self.advance_interaction_queue();
        Some(vec![Effect::SetPermissionMode {
            mode: target_id,
            quick_switch_id: Some(id),
        }])
    }

    pub(crate) fn apply_permission_mode_set_outcome(
        &mut self,
        session_id: &str,
        quick_switch_id: Option<u64>,
        result: Result<String, ClientError>,
    ) -> Vec<Effect> {
        let pending = quick_switch_id.and_then(|id| {
            self.pending_quick_switch
                .iter()
                .position(|item| item.id == id && item.session_id == session_id)
                .map(|idx| self.pending_quick_switch.remove(idx))
        });
        match result {
            Ok(mode) => {
                self.info.permission_mode = Some(mode.clone());
                let label = mode_display_label(&self.capabilities, &mode);
                let message = if label == mode {
                    format!("Permission mode set to {mode}")
                } else {
                    format!("Permission mode set to {label} ({mode})")
                };
                self.transcript.push_notice(message, NoticeLevel::Dim);
                if let Some(pending) = pending {
                    let still_pending = self.pending.get(&pending.interaction.id).is_some()
                        || self
                            .child_pending_approvals
                            .contains_key(&pending.interaction.id);
                    if still_pending {
                        let interaction = pending.interaction;
                        return vec![Effect::ResolveInteraction {
                            interaction_id: interaction.id,
                            session_id: interaction.session_id,
                            invocation_id: interaction.invocation_id,
                            operation_id: interaction.operation_id,
                            attempt: interaction.attempt,
                            argument_digest: interaction.argument_digest,
                            resolution: pending.resolution,
                        }];
                    }
                }
                Vec::new()
            }
            Err(error) => {
                self.report_error("set permission mode", &error);
                if let Some(pending) = pending {
                    let still_pending = self.pending.get(&pending.interaction.id).is_some()
                        || self
                            .child_pending_approvals
                            .contains_key(&pending.interaction.id);
                    if still_pending {
                        self.requeue_interaction_front(&pending.interaction);
                    }
                }
                Vec::new()
            }
        }
    }

    pub(crate) fn should_submit_exact_mode_completion(&self, key: crate::input::KeyStroke) -> bool {
        if key.code != crossterm::event::KeyCode::Enter
            || !key.modifiers.is_empty()
            || !self.command_completion.is_open()
        {
            return false;
        }
        let cmd = self.command_completion.command();
        let prefix = self.command_completion.prefix().trim();
        if prefix.is_empty() {
            return false;
        }
        let is_mode_cmd = self.commands.iter().any(|entry| {
            matches!(
                entry.action,
                Some(loom_app_client::CommandAction {
                    kind: loom_app_client::CommandActionKind::PickPermissionMode,
                    ..
                })
            ) && (entry.name.eq_ignore_ascii_case(cmd)
                || entry.aliases.iter().any(|a| a.eq_ignore_ascii_case(cmd)))
        });
        is_mode_cmd && resolve_mode_id(&self.capabilities, prefix).is_some()
    }
}

/// Resolve a canonical permission mode id or alias (case-insensitive) against
/// advertised `permission_mode_descriptors`.
pub(crate) fn resolve_mode_descriptor<'a>(
    capabilities: &'a ServerCapabilities,
    input: &str,
) -> Option<&'a PermissionModeDescriptor> {
    let needle = input.trim();
    if needle.is_empty() {
        return None;
    }
    capabilities
        .permission_mode_descriptors
        .iter()
        .find(|desc| desc.matches_input(needle))
}

/// True when a descriptor id is inside the server's advertised accepted-mode
/// ceiling. An empty `permission_modes` list falls back to descriptors alone
/// for older servers that only advertise descriptors.
pub(crate) fn descriptor_allowed(capabilities: &ServerCapabilities, id: &str) -> bool {
    capabilities.permission_modes.is_empty()
        || capabilities.permission_modes.iter().any(|mode| mode == id)
}

/// Resolve a mode argument against descriptors first (canonical id + aliases),
/// then case-insensitively against raw `capabilities.permission_modes`.
pub(crate) fn resolve_mode_id(capabilities: &ServerCapabilities, input: &str) -> Option<String> {
    let needle = input.trim();
    if needle.is_empty() {
        return None;
    }
    if let Some(desc) = resolve_mode_descriptor(capabilities, needle)
        && descriptor_allowed(capabilities, &desc.id)
    {
        return Some(desc.id.clone());
    }
    capabilities
        .permission_modes
        .iter()
        .find(|mode| mode.eq_ignore_ascii_case(needle))
        .cloned()
}

/// Display label for a permission mode id, preferring its advertised `label`.
pub(crate) fn mode_display_label(capabilities: &ServerCapabilities, mode_id: &str) -> String {
    capabilities
        .permission_mode_descriptors
        .iter()
        .find(|desc| desc.id == mode_id)
        .and_then(|desc| desc.label.as_deref())
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(mode_id)
        .to_string()
}

/// Return the next enabled, `cycle_eligible` mode after `current`. High-risk
/// or non-eligible modes are never entered via cycling.
pub(crate) fn next_cycle_mode(
    capabilities: &ServerCapabilities,
    current: Option<&str>,
) -> Option<String> {
    // Without descriptors the client cannot know `cycle_eligible` or risk, so
    // cycling fails closed instead of silently entering high-risk modes.
    if capabilities.permission_mode_descriptors.is_empty() {
        return None;
    }
    let eligible: Vec<String> = capabilities
        .permission_mode_descriptors
        .iter()
        .filter(|desc| {
            desc.cycle_eligible
                && desc.disabled_reason.is_none()
                && desc.risk != Some(PermissionModeRisk::High)
                && descriptor_allowed(capabilities, &desc.id)
        })
        .map(|desc| desc.id.clone())
        .collect();
    if eligible.len() <= 1 {
        return None;
    }
    let idx = current
        .and_then(|cur| eligible.iter().position(|id| id == cur))
        .map(|pos| (pos + 1) % eligible.len())
        .unwrap_or(0);
    eligible.get(idx).cloned()
}

/// Build `/mode <prefix>` completion items from advertised descriptors (id,
/// aliases, and label) or raw mode ids when descriptors are absent.
pub(crate) fn mode_completion_items(
    capabilities: &ServerCapabilities,
    prefix: &str,
) -> Vec<TriggerItem> {
    let needle = prefix.trim().to_ascii_lowercase();
    let mut prefix_items = Vec::new();
    let mut substring_items = Vec::new();
    if !capabilities.permission_mode_descriptors.is_empty() {
        for desc in &capabilities.permission_mode_descriptors {
            if desc.disabled_reason.is_some() || !descriptor_allowed(capabilities, &desc.id) {
                continue;
            }
            let label = desc.label.clone().unwrap_or_else(|| desc.id.clone());
            let desc_text = if desc.aliases.is_empty() {
                desc.description.clone()
            } else {
                let alias_note = format!("aliases: {}", desc.aliases.join(", "));
                match &desc.description {
                    Some(d) => Some(format!("{d} ({alias_note})")),
                    None => Some(alias_note),
                }
            };
            let matches_prefix = desc.id.to_ascii_lowercase().starts_with(&needle)
                || desc
                    .aliases
                    .iter()
                    .any(|a| a.to_ascii_lowercase().starts_with(&needle));
            let matches_label = label.to_ascii_lowercase().contains(&needle);
            if needle.is_empty() || matches_prefix || matches_label {
                let item = TriggerItem {
                    id: desc.id.clone(),
                    label,
                    insert_text: desc.id.clone(),
                    description: desc_text.unwrap_or_default(),
                    kind: TriggerKind::Custom,
                    group: None,
                    color: None,
                    disambiguator: None,
                };
                if needle.is_empty() || matches_prefix {
                    prefix_items.push(item);
                } else {
                    substring_items.push(item);
                }
            }
        }
    } else {
        for mode in &capabilities.permission_modes {
            if needle.is_empty() || mode.to_ascii_lowercase().starts_with(&needle) {
                prefix_items.push(TriggerItem {
                    id: mode.clone(),
                    label: mode.clone(),
                    insert_text: mode.clone(),
                    description: String::new(),
                    kind: TriggerKind::Custom,
                    group: None,
                    color: None,
                    disambiguator: None,
                });
            }
        }
    }
    prefix_items.extend(substring_items);
    prefix_items
}

/// Optional quick-switch mode offered inside a standard approval modal when
/// the current mode is a low-risk `cycle_eligible` mode and a medium-risk
/// `cycle_eligible` mode is available. Never offered for `UserOnce` approvals.
pub(crate) fn quick_switch_target<'a>(
    capabilities: &'a ServerCapabilities,
    current: Option<&str>,
    interaction: &PendingInteraction,
) -> Option<&'a PermissionModeDescriptor> {
    if interaction.approval_mode == ApprovalMode::UserOnce {
        return None;
    }
    let current_id = current?;
    let current_desc = capabilities
        .permission_mode_descriptors
        .iter()
        .find(|d| d.id == current_id)?;
    if !current_desc.cycle_eligible || current_desc.risk != Some(PermissionModeRisk::Low) {
        return None;
    }
    capabilities.permission_mode_descriptors.iter().find(|d| {
        d.cycle_eligible
            && d.disabled_reason.is_none()
            && d.risk == Some(PermissionModeRisk::Medium)
            && descriptor_allowed(capabilities, &d.id)
    })
}

/// Effective selectable permission mode ids: uses `permission_modes` when
/// non-empty, otherwise falls back to advertised `permission_mode_descriptors` ids.
pub(crate) fn effective_mode_ids(capabilities: &ServerCapabilities) -> Vec<String> {
    if !capabilities.permission_modes.is_empty() {
        capabilities.permission_modes.clone()
    } else {
        capabilities
            .permission_mode_descriptors
            .iter()
            .map(|d| d.id.clone())
            .collect()
    }
}

/// Build a high-risk confirmation modal for direct `/mode <arg>` invocations,
/// matching the exact confirmation UX used by picker selection.
pub(crate) fn high_risk_confirmation_modal(
    capabilities: &ServerCapabilities,
    current: Option<String>,
    target_id: &str,
) -> Modal {
    let descriptors = capabilities.permission_mode_descriptors.clone();
    let modes = effective_mode_ids(capabilities);
    let selected = modes
        .iter()
        .position(|candidate| candidate == target_id)
        .unwrap_or(0);
    Modal::PermissionModePicker {
        modes,
        descriptors,
        current,
        selected,
        confirming: Some(selected),
    }
}
