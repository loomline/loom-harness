//! Context epoch switch taxonomy and deterministic S0 digest helpers.

use loom_core::{SystemPrompt, ToolDefinition};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

/// Reason why request projection opened a new `context_epoch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpochSwitchReason {
    Initial,
    DurableCompaction,
    Microcompact,
    SystemPromptChanged,
    ToolSchemaChanged,
    SecurityRevocation,
    BranchSwitch,
    SecurityErasure,
    ExplicitReset,
    PrefixDiverged,
}

impl EpochSwitchReason {
    /// Canonical `snake_case` wire identifier matching serde serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::DurableCompaction => "durable_compaction",
            Self::Microcompact => "microcompact",
            Self::SystemPromptChanged => "system_prompt_changed",
            Self::ToolSchemaChanged => "tool_schema_changed",
            Self::SecurityRevocation => "security_revocation",
            Self::BranchSwitch => "branch_switch",
            Self::SecurityErasure => "security_erasure",
            Self::ExplicitReset => "explicit_reset",
            Self::PrefixDiverged => "prefix_diverged",
        }
    }
}

/// Lowercase hex-encoded SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let hash = digest(&SHA256, bytes);
    let raw = hash.as_ref();
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Deterministic SHA-256 digest of the rendered system prompt text.
pub fn system_prompt_digest(system_prompt: &SystemPrompt) -> String {
    sha256_hex(system_prompt.render().as_bytes())
}

/// Deterministic SHA-256 digest of a single [`ToolDefinition`].
///
/// `serde_json` without `preserve_order` encodes object keys in sorted
/// `BTreeMap` order, making JSON serialization canonical across runs.
pub fn tool_definition_digest(tool: &ToolDefinition) -> String {
    let bytes = serde_json::to_vec(tool).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Return `(tool_name, tool_definition_digest)` pairs in exposure order so
/// callers can distinguish tail-only activation appends from removals,
/// replacements, or reorderings.
pub fn tool_definitions_with_digests(tools: &[ToolDefinition]) -> Vec<(String, String)> {
    tools
        .iter()
        .map(|tool| (tool.name.clone(), tool_definition_digest(tool)))
        .collect()
}

/// Deterministic SHA-256 digest over the full ordered list of exposed tools.
pub fn tool_schema_digest(tools: &[ToolDefinition]) -> String {
    let bytes = serde_json::to_vec(tools).unwrap_or_default();
    sha256_hex(&bytes)
}

#[cfg(test)]
mod tests {
    use loom_core::{PromptSection, SystemPrompt, ToolDefinition};
    use serde_json::json;

    use super::*;

    #[test]
    fn digests_are_deterministic_regardless_of_json_key_order() {
        let tool_a = ToolDefinition {
            name: "alpha".to_string(),
            description: "desc".to_string(),
            parameters: json!({"type": "object", "properties": {"b": {"type": "string"}, "a": {"type": "number"}}}),
        };
        let tool_b = ToolDefinition {
            name: "alpha".to_string(),
            description: "desc".to_string(),
            parameters: json!({"properties": {"a": {"type": "number"}, "b": {"type": "string"}}, "type": "object"}),
        };
        assert_eq!(
            tool_definition_digest(&tool_a),
            tool_definition_digest(&tool_b)
        );
        assert_eq!(tool_schema_digest(&[tool_a]), tool_schema_digest(&[tool_b]));
    }

    #[test]
    fn system_prompt_digest_tracks_rendered_changes() {
        let p1 = SystemPrompt {
            sections: vec![PromptSection::new("role", "Role", "one")],
        };
        let p2 = SystemPrompt {
            sections: vec![PromptSection::new("role", "Role", "two")],
        };
        assert_eq!(system_prompt_digest(&p1), system_prompt_digest(&p1));
        assert_ne!(system_prompt_digest(&p1), system_prompt_digest(&p2));
    }
}
