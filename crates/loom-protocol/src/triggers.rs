//! Domain-agnostic trigger and mention descriptor contracts backing
//! `trigger/list`.

use serde::{Deserialize, Serialize};

/// Classification of a completion trigger item supplied by a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// An active or tracked child session.
    Subsession,
    /// A selectable agent/session profile.
    Profile,
    /// A workspace or host resource reference.
    Resource,
    /// Host-defined trigger item.
    Custom,
}

/// One selectable completion item inside a [`TriggerGroup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerItem {
    pub id: String,
    pub label: String,
    pub insert_text: String,
    #[serde(default)]
    pub description: String,
    pub kind: TriggerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disambiguator: Option<String>,
}

/// A named group of trigger items sharing a prefix and kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerGroup {
    pub prefix: String,
    pub kind: TriggerKind,
    pub title: String,
    #[serde(default)]
    pub items: Vec<TriggerItem>,
}

/// Request parameters for `trigger/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerListParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

/// Response payload for `trigger/list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TriggerListResult {
    #[serde(default)]
    pub groups: Vec<TriggerGroup>,
}
