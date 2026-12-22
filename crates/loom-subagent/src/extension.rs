//! Adapter between subagent definitions and the generic extension-value
//! registration channel in `loom-ext`.

use loom_core::error::{ErrorKind, LoomError};
use loom_ext::abi::ExtensionContributionSet;
use loom_ext::{
    ExtensionApi, ExtensionSnapshot, ExtensionValue, RegistrationHandle, SUBAGENT_REGISTER,
};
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

/// Registers a subagent definition through the generic extension-value
/// channel while preserving capability checks, stale-generation detection,
/// validation, and last-wins replacement by name.
pub fn register_subagent(
    api: &mut ExtensionApi<'_>,
    definition: SubagentDefinition,
) -> Result<RegistrationHandle, LoomError> {
    // Match typed registration ordering: capability and generation checks
    // precede definition validation.
    api.context().require_capability(SUBAGENT_REGISTER)?;
    api.context().ensure_current()?;
    definition.validate()?;
    let name = definition.name.clone();
    let value = encode_subagent_definition(&definition)?;
    api.register_extension_value(
        SUBAGENT_REGISTER,
        ExtensionValue::new(SUBAGENT_DEFINITION_KIND, name, value),
    )
}

/// Decodes active subagent definitions from generic extension values in
/// snapshot registration order. Values of the adapter kind that fail decoding
/// or validation are ignored.
pub fn subagent_definitions(snapshot: &ExtensionSnapshot) -> Vec<SubagentDefinition> {
    snapshot
        .extension_values_of_kind(SUBAGENT_DEFINITION_KIND)
        .iter()
        .filter_map(|entry| decode_subagent_definition(&entry.value).ok())
        .collect()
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
