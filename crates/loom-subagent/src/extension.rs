//! Adapter between subagent definitions and the generic extension-value
//! registration channel in `loom-ext`.

use loom_core::error::{ErrorKind, LoomError};
use loom_ext::abi::ExtensionContributionSet;
use serde_json::Value;

use crate::definition::{SubagentDefinition, validate_definition};

/// Generic extension-value kind used to store subagent definitions.
pub const SUBAGENT_DEFINITION_KIND: &str = "subagent";

/// Encodes a subagent definition as JSON for generic extension registration.
pub fn encode_subagent_definition(definition: &SubagentDefinition) -> Result<Value, LoomError> {
    serde_json::to_value(definition).map_err(|error| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "failed to encode subagent definition `{}`: {error}",
                definition.name
            ),
        )
    })
}

/// Decodes and validates one subagent definition from a generic value.
pub fn decode_subagent_definition(value: &Value) -> Result<SubagentDefinition, LoomError> {
    let definition: SubagentDefinition =
        serde_json::from_value(value.clone()).map_err(|error| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid subagent definition value: {error}"),
            )
        })?;
    validate_definition(&definition)?;
    Ok(definition)
}

/// Decodes active subagent definitions from an ABI [`ExtensionContributionSet`]
/// in registration order. Entries that fail decoding or validation are ignored.
pub fn subagent_definitions_from_contributions(
    contributions: &ExtensionContributionSet,
) -> Vec<SubagentDefinition> {
    contributions
        .subagents()
        .filter_map(|value| decode_subagent_definition(value).ok())
        .collect()
}
