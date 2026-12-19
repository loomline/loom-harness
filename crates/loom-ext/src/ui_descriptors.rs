//! Extension-facing extension UI descriptors, client capability negotiation, and
//! optional sandboxed `ui://` resource declarations.
//!
//! Every descriptor carries a plain-text fallback and bounded validation so
//! hosts and frontends can reject malformed payloads before anything renders.
//! Rich resources stay declarative: the protocol validates URI, CSP origins,
//! permissions, and JSON-RPC message shape but never ships an HTML renderer.

use std::collections::BTreeSet;

use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::event::Generation;
use crate::ui::{MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_TEXT_BYTES};

/// Maximum number of UI descriptors in one snapshot or event.
pub const MAX_UI_DESCRIPTORS: usize = 128;
/// Maximum number of render descriptors in one snapshot or event.
pub const MAX_UI_RENDER_DESCRIPTORS: usize = 64;
/// Maximum serialized byte length of a descriptor collection.
pub const MAX_UI_DESCRIPTOR_BYTES: usize = MAX_UI_DOCUMENT_BYTES;
/// Maximum serialized byte length of a structured content payload.
pub const MAX_UI_STRUCTURED_CONTENT_BYTES: usize = 16 * 1024;
/// Maximum number of declared resources in one snapshot.
pub const MAX_UI_RESOURCES: usize = 64;
/// Maximum number of allowlist entries in one CSP directive.
pub const MAX_UI_CSP_ENTRIES: usize = 16;
/// Maximum byte length of one CSP origin.
pub const MAX_UI_CSP_ORIGIN_BYTES: usize = 256;
/// Maximum serialized byte length of one resource message.
pub const MAX_UI_RESOURCE_MESSAGE_BYTES: usize = 16 * 1024;

/// Builds the structured error returned when a host or client lacks the
/// optional rich UI resource surface.
pub fn ui_unsupported(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message.into())
        .with_details(serde_json::json!({ "reason": REASON_UI_UNSUPPORTED }))
}

/// Structured `InvalidRequest` reason for malformed descriptors.
pub const REASON_INVALID_UI_DESCRIPTOR: &str = "invalid_ui_descriptor";
/// Structured `InvalidRequest` reason for malformed resource declarations.
pub const REASON_INVALID_UI_RESOURCE: &str = "invalid_ui_resource";
/// Structured `InvalidRequest` reason when a negotiated client cannot accept a
/// rich UI declaration or message.
pub const REASON_UI_UNSUPPORTED: &str = "ui_unsupported";

fn is_false(value: &bool) -> bool {
    !*value
}

fn invalid(reason: &str, path: impl Into<String>, message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message.into()).with_details(serde_json::json!({
        "reason": reason,
        "path": path.into(),
    }))
}

fn check_text(value: &str, path: &str, max_bytes: usize, reason: &str) -> Result<(), LoomError> {
    if value.len() > max_bytes {
        return Err(invalid(
            reason,
            path,
            format!("text exceeds {max_bytes} bytes"),
        ));
    }
    Ok(())
}

fn check_required_text(value: &str, path: &str, reason: &str) -> Result<(), LoomError> {
    check_text(value, path, MAX_UI_TEXT_BYTES, reason)?;
    if value.trim().is_empty() {
        return Err(invalid(
            reason,
            path,
            "plain-text fallback must not be empty",
        ));
    }
    Ok(())
}

fn check_identifier(value: &str, path: &str, reason: &str) -> Result<(), LoomError> {
    if value.is_empty() || value.len() > MAX_UI_ID_BYTES {
        return Err(invalid(
            reason,
            path,
            format!("identifier must be 1..={MAX_UI_ID_BYTES} bytes"),
        ));
    }
    let mut chars = value.chars();
    let first = chars.next().expect("non-empty identifier");
    if !first.is_ascii_alphabetic()
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
    {
        return Err(invalid(
            reason,
            path,
            "identifier must match [A-Za-z][A-Za-z0-9_.:-]*",
        ));
    }
    Ok(())
}

fn check_id(value: &str, path: &str, reason: &str) -> Result<(), LoomError> {
    if value.is_empty() || value.len() > MAX_UI_ID_BYTES {
        return Err(invalid(
            reason,
            path,
            format!("id must be 1..={MAX_UI_ID_BYTES} bytes"),
        ));
    }
    let mut chars = value.chars();
    let first = chars.next().expect("non-empty id");
    if !first.is_ascii_alphabetic()
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(invalid(
            reason,
            path,
            "id must match [A-Za-z][A-Za-z0-9_-]*",
        ));
    }
    Ok(())
}

/// Declarative presentation slot a descriptor targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSlot {
    Status,
    Widget,
    Header,
    Footer,
    Toast,
}

impl UiSlot {
    pub const ALL: [UiSlot; 5] = [
        UiSlot::Status,
        UiSlot::Widget,
        UiSlot::Header,
        UiSlot::Footer,
        UiSlot::Toast,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiSlot::Status => "status",
            UiSlot::Widget => "widget",
            UiSlot::Header => "header",
            UiSlot::Footer => "footer",
            UiSlot::Toast => "toast",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "status" => Some(UiSlot::Status),
            "widget" => Some(UiSlot::Widget),
            "header" => Some(UiSlot::Header),
            "footer" => Some(UiSlot::Footer),
            "toast" => Some(UiSlot::Toast),
            _ => None,
        }
    }
}

/// Severity hint for a descriptor; frontends pick their own styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiDescriptorLevel {
    Info,
    Warning,
    Error,
    Success,
}

/// Optional bounded progress information attached to a descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiDescriptorProgress {
    pub current: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// Host sink for extension UI descriptors and structured render descriptors.
///
/// Implementations own per-session presentation state and enforce collection
/// limits and generation liveness; contexts stamp and validate descriptors
/// before calling the sink so scripts cannot spoof another extension.
pub trait UiDescriptorSink: Send + Sync {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError>;

    fn remove_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        id: &str,
    ) -> Result<bool, LoomError>;

    fn set_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError>;

    fn remove_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError>;

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError>;
}

/// One declarative UI descriptor keyed by `(extension, id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiDescriptor {
    pub extension: String,
    pub id: String,
    pub slot: UiSlot,
    /// Plain-text fallback; always required and rendered when rich output is
    /// unavailable or unsupported.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<UiDescriptorLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<UiDescriptorProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_type: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,
}

/// Kind of structured renderer a [`UiRenderDescriptor`] overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiRenderKind {
    Message,
    Entry,
    Tool,
}

impl UiRenderKind {
    pub const ALL: [UiRenderKind; 3] = [
        UiRenderKind::Message,
        UiRenderKind::Entry,
        UiRenderKind::Tool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiRenderKind::Message => "message",
            UiRenderKind::Entry => "entry",
            UiRenderKind::Tool => "tool",
        }
    }
}

/// Declarative renderer hint for extension content, keyed by
/// `(extension, kind, custom_type)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiRenderDescriptor {
    pub extension: String,
    pub kind: UiRenderKind,
    pub custom_type: String,
    /// Plain-text rendering used when the client lacks rich rendering support.
    pub fallback_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
}

/// Validates a descriptor identifier for removal and lookup paths.
pub(crate) fn validate_ui_descriptor_id(id: &str) -> Result<(), LoomError> {
    check_id(id, "id", REASON_INVALID_UI_DESCRIPTOR)
}

/// Validates a render descriptor custom type for removal and lookup paths.
pub(crate) fn validate_render_custom_type(custom_type: &str) -> Result<(), LoomError> {
    check_identifier(custom_type, "custom_type", REASON_INVALID_UI_DESCRIPTOR)
}

/// Validates one descriptor against protocol bounds.
pub fn validate_ui_descriptor(descriptor: &UiDescriptor) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    check_identifier(&descriptor.extension, "extension", reason)?;
    check_id(&descriptor.id, "id", reason)?;
    check_required_text(&descriptor.text, "text", reason)?;
    if let Some(title) = &descriptor.title {
        check_text(title, "title", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(detail) = &descriptor.detail {
        check_text(detail, "detail", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(custom_type) = &descriptor.custom_type {
        check_identifier(custom_type, "custom_type", reason)?;
    }
    if let Some(progress) = &descriptor.progress
        && let Some(total) = progress.total
    {
        if total == 0 {
            return Err(invalid(
                reason,
                "progress.total",
                "progress total must be positive",
            ));
        }
        if progress.current > total {
            return Err(invalid(
                reason,
                "progress.current",
                "progress current must not exceed total",
            ));
        }
    }
    Ok(())
}

/// Validates a full descriptor collection: count, per-descriptor bounds,
/// unique `(extension, id)` keys, and total serialized bytes.
pub fn validate_ui_descriptors(descriptors: &[UiDescriptor]) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    if descriptors.len() > MAX_UI_DESCRIPTORS {
        return Err(invalid(
            reason,
            "ui_descriptors",
            format!("descriptor count exceeds {MAX_UI_DESCRIPTORS}"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, descriptor) in descriptors.iter().enumerate() {
        validate_ui_descriptor(descriptor)
            .map_err(|error| with_prefixed_path(error, format!("ui_descriptors[{index}]")))?;
        if !seen.insert((descriptor.extension.as_str(), descriptor.id.as_str())) {
            return Err(invalid(
                reason,
                format!("ui_descriptors[{index}]"),
                format!(
                    "duplicate descriptor key: ({}, {})",
                    descriptor.extension, descriptor.id
                ),
            ));
        }
    }
    check_collection_bytes(descriptors, "ui_descriptors", reason)
}

/// Validates one render descriptor against protocol bounds.
pub fn validate_ui_render_descriptor(descriptor: &UiRenderDescriptor) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    check_identifier(&descriptor.extension, "extension", reason)?;
    check_identifier(&descriptor.custom_type, "custom_type", reason)?;
    check_required_text(&descriptor.fallback_text, "fallback_text", reason)?;
    if let Some(title) = &descriptor.title {
        check_text(title, "title", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(label) = &descriptor.label {
        check_text(label, "label", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(accent) = &descriptor.accent {
        check_text(accent, "accent", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(content) = &descriptor.structured_content {
        check_structured_content(content, "structured_content", reason)?;
    }
    Ok(())
}

/// Validates a full render descriptor collection.
pub fn validate_ui_render_descriptors(descriptors: &[UiRenderDescriptor]) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    if descriptors.len() > MAX_UI_RENDER_DESCRIPTORS {
        return Err(invalid(
            reason,
            "ui_render_descriptors",
            format!("render descriptor count exceeds {MAX_UI_RENDER_DESCRIPTORS}"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, descriptor) in descriptors.iter().enumerate() {
        validate_ui_render_descriptor(descriptor).map_err(|error| {
            with_prefixed_path(error, format!("ui_render_descriptors[{index}]"))
        })?;
        if !seen.insert((
            descriptor.extension.as_str(),
            descriptor.kind.as_str(),
            descriptor.custom_type.as_str(),
        )) {
            return Err(invalid(
                reason,
                format!("ui_render_descriptors[{index}]"),
                format!(
                    "duplicate render descriptor key: ({}, {}, {})",
                    descriptor.extension,
                    descriptor.kind.as_str(),
                    descriptor.custom_type
                ),
            ));
        }
    }
    check_collection_bytes(descriptors, "ui_render_descriptors", reason)
}

fn check_collection_bytes<T: Serialize + ?Sized>(
    value: &T,
    path: &str,
    reason: &str,
) -> Result<(), LoomError> {
    let serialized = serde_json::to_vec(value)
        .map_err(|error| invalid(reason, path, format!("value is not serializable: {error}")))?;
    if serialized.len() > MAX_UI_DESCRIPTOR_BYTES {
        return Err(invalid(
            reason,
            path,
            format!("payload exceeds {MAX_UI_DESCRIPTOR_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn with_prefixed_path(mut error: LoomError, prefix: String) -> LoomError {
    let mut details = error
        .details
        .take()
        .unwrap_or_else(|| serde_json::json!({}));
    let child = details
        .get("path")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_string();
    details["path"] = JsonValue::String(format!("{prefix}.{child}"));
    error.with_details(details)
}

fn check_structured_content(
    content: &JsonValue,
    path: &str,
    reason: &str,
) -> Result<(), LoomError> {
    let serialized = serde_json::to_vec(content).map_err(|error| {
        invalid(
            reason,
            path,
            format!("structured content is not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_STRUCTURED_CONTENT_BYTES {
        return Err(invalid(
            reason,
            path,
            format!("structured content exceeds {MAX_UI_STRUCTURED_CONTENT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// One client capability slot: the five descriptor slots plus structured
/// render descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiCapabilitySlot {
    Status,
    Widget,
    Header,
    Footer,
    Toast,
    Render,
}

impl UiCapabilitySlot {
    pub const ALL: [UiCapabilitySlot; 6] = [
        UiCapabilitySlot::Status,
        UiCapabilitySlot::Widget,
        UiCapabilitySlot::Header,
        UiCapabilitySlot::Footer,
        UiCapabilitySlot::Toast,
        UiCapabilitySlot::Render,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiCapabilitySlot::Status => "status",
            UiCapabilitySlot::Widget => "widget",
            UiCapabilitySlot::Header => "header",
            UiCapabilitySlot::Footer => "footer",
            UiCapabilitySlot::Toast => "toast",
            UiCapabilitySlot::Render => "render",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "status" => Some(UiCapabilitySlot::Status),
            "widget" => Some(UiCapabilitySlot::Widget),
            "header" => Some(UiCapabilitySlot::Header),
            "footer" => Some(UiCapabilitySlot::Footer),
            "toast" => Some(UiCapabilitySlot::Toast),
            "render" => Some(UiCapabilitySlot::Render),
            _ => None,
        }
    }

    fn from_slot(slot: UiSlot) -> Self {
        match slot {
            UiSlot::Status => UiCapabilitySlot::Status,
            UiSlot::Widget => UiCapabilitySlot::Widget,
            UiSlot::Header => UiCapabilitySlot::Header,
            UiSlot::Footer => UiCapabilitySlot::Footer,
            UiSlot::Toast => UiCapabilitySlot::Toast,
        }
    }
}

/// Parsed UI capabilities advertised by a client during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientUiCapabilities {
    pub slots: BTreeSet<UiCapabilitySlot>,
    pub rich_ui: bool,
    pub ui_resources: bool,
}

impl ClientUiCapabilities {
    /// Every descriptor slot and render descriptors, no rich resource surface.
    pub fn all() -> Self {
        Self {
            slots: UiCapabilitySlot::ALL.into_iter().collect(),
            rich_ui: false,
            ui_resources: false,
        }
    }

    pub fn none() -> Self {
        Self::default()
    }

    pub fn supports_slot(&self, slot: UiSlot) -> bool {
        self.slots.contains(&UiCapabilitySlot::from_slot(slot))
    }

    pub fn supports_render(&self) -> bool {
        self.slots.contains(&UiCapabilitySlot::Render)
    }

    pub fn supports_resources(&self) -> bool {
        self.rich_ui && self.ui_resources
    }

    pub fn is_enabled(&self) -> bool {
        !self.slots.is_empty() || self.rich_ui || self.ui_resources
    }
}

/// Parses the `initialize` `capabilities` value into UI capabilities.
///
/// Accepts the legacy boolean `extension_ui` flag (true means every descriptor
/// slot plus render descriptors), or an object under `extension_ui`, `ui`, or
/// the capabilities root with `slots`, `rich_ui`, and `ui_resources` fields.
/// Unknown capability fields are ignored. Missing or false yields no support.
pub fn parse_client_ui_capabilities(
    capabilities: Option<&JsonValue>,
) -> Result<ClientUiCapabilities, LoomError> {
    let Some(capabilities) = capabilities else {
        return Ok(ClientUiCapabilities::none());
    };
    if capabilities.is_null() {
        return Ok(ClientUiCapabilities::none());
    }
    let raw = if let Some(ext) = capabilities.get("extension_ui") {
        ext
    } else if let Some(ui) = capabilities.get("ui") {
        ui
    } else if capabilities.get("slots").is_some()
        || capabilities.get("rich_ui").is_some()
        || capabilities.get("ui_resources").is_some()
    {
        capabilities
    } else {
        return Ok(ClientUiCapabilities::none());
    };
    match raw {
        JsonValue::Null => Ok(ClientUiCapabilities::none()),
        JsonValue::Bool(false) => Ok(ClientUiCapabilities::none()),
        JsonValue::Bool(true) => Ok(ClientUiCapabilities::all()),
        JsonValue::Object(object) => {
            let mut caps = ClientUiCapabilities::all();
            if let Some(slots) = object.get("slots") {
                let array = slots.as_array().ok_or_else(|| {
                    invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.slots",
                        "slots must be an array of slot names",
                    )
                })?;
                caps.slots.clear();
                for (index, entry) in array.iter().enumerate() {
                    let name = entry.as_str().ok_or_else(|| {
                        invalid(
                            REASON_INVALID_UI_DESCRIPTOR,
                            format!("capabilities.extension_ui.slots[{index}]"),
                            "slot names must be strings",
                        )
                    })?;
                    let slot = UiCapabilitySlot::parse(name).ok_or_else(|| {
                        invalid(
                            REASON_INVALID_UI_DESCRIPTOR,
                            format!("capabilities.extension_ui.slots[{index}]"),
                            format!("unknown UI capability slot: {name}"),
                        )
                    })?;
                    caps.slots.insert(slot);
                }
            }
            if let Some(value) = object.get("rich_ui") {
                caps.rich_ui = value.as_bool().ok_or_else(|| {
                    invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.rich_ui",
                        "rich_ui must be a boolean",
                    )
                })?;
            }
            if let Some(value) = object.get("ui_resources") {
                caps.ui_resources = value.as_bool().ok_or_else(|| {
                    invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.ui_resources",
                        "ui_resources must be a boolean",
                    )
                })?;
            }
            Ok(caps)
        }
        _ => Err(invalid(
            REASON_INVALID_UI_DESCRIPTOR,
            "capabilities.extension_ui",
            "extension_ui capability must be a boolean or object",
        )),
    }
}

/// Declared Content-Security-Policy allowlist for a rich resource. Only
/// allowlisted `https://` origins are accepted; inline, eval, data, and
/// wildcard sources are rejected by validation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiCspPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connect_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub img_src: Vec<String>,
}

/// Declarative permission requested by a rich UI resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiResourcePermission {
    ReadSession,
    WriteSession,
    ClipboardRead,
    ClipboardWrite,
    Network,
}

/// One optional `ui://` resource declaration with plain-text fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceDeclaration {
    pub uri: String,
    pub extension: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub fallback_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
    #[serde(default)]
    pub csp: UiCspPolicy,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<UiResourcePermission>,
}

/// Error object carried by a resource JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
}

/// Bounded JSON-RPC 2.0 envelope exchanged with a rich UI resource
/// (`postMessage`). Either a request/notification (`method`) or a response
/// (`result`/`error`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceMessage {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<UiResourceError>,
}

impl UiResourceMessage {
    pub fn request(id: i64, method: impl Into<String>, params: Option<JsonValue>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(JsonValue::from(id)),
            method: Some(method.into()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn notification(method: impl Into<String>, params: Option<JsonValue>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.into()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn result(id: JsonValue, result: JsonValue) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: JsonValue, error: UiResourceError) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(error),
        }
    }
}

fn check_csp_origins(entries: &[String], path: &str) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if entries.len() > MAX_UI_CSP_ENTRIES {
        return Err(invalid(
            reason,
            path,
            format!("CSP directive exceeds {MAX_UI_CSP_ENTRIES} entries"),
        ));
    }
    for (index, origin) in entries.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        check_text(origin, &item_path, MAX_UI_CSP_ORIGIN_BYTES, reason)?;
        let Some(rest) = origin.strip_prefix("https://") else {
            return Err(invalid(reason, &item_path, "CSP origins must use https://"));
        };
        if rest.is_empty()
            || rest.contains('*')
            || rest.contains('/')
            || rest.contains(' ')
            || origin
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(invalid(
                reason,
                &item_path,
                "CSP origins must be exact https origins without wildcards or paths",
            ));
        }
    }
    Ok(())
}

/// Validates one rich resource declaration: URI scheme and extension match,
/// fallback text, structured content bounds, CSP allowlist restrictions, and
/// permission list bounds.
pub fn validate_ui_resource_declaration(
    declaration: &UiResourceDeclaration,
) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    check_identifier(&declaration.extension, "extension", reason)?;
    let Some(rest) = declaration.uri.strip_prefix("ui://") else {
        return Err(invalid(reason, "uri", "resource uri must start with ui://"));
    };
    if declaration.uri.len() > MAX_UI_TEXT_BYTES
        || declaration
            .uri
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid(reason, "uri", "resource uri is malformed"));
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    if authority != declaration.extension {
        return Err(invalid(
            reason,
            "uri",
            "resource uri authority must match the declaring extension",
        ));
    }
    if path.is_none_or(str::is_empty) {
        return Err(invalid(
            reason,
            "uri",
            "resource uri must include a path after ui://<extension>/",
        ));
    }
    check_required_text(&declaration.fallback_text, "fallback_text", reason)?;
    if let Some(title) = &declaration.title {
        check_text(title, "title", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(content) = &declaration.structured_content {
        check_structured_content(content, "structured_content", reason)?;
    }
    check_csp_origins(&declaration.csp.script_src, "csp.script_src")?;
    check_csp_origins(&declaration.csp.connect_src, "csp.connect_src")?;
    check_csp_origins(&declaration.csp.style_src, "csp.style_src")?;
    check_csp_origins(&declaration.csp.img_src, "csp.img_src")?;
    if declaration.permissions.len() > 16 {
        return Err(invalid(
            reason,
            "permissions",
            "permission list exceeds 16 entries",
        ));
    }
    check_collection_bytes(declaration, "ui_resource", reason)
}

/// Validates a list of resource declarations (count, each declaration, unique
/// URIs, total bytes).
pub fn validate_ui_resources(resources: &[UiResourceDeclaration]) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if resources.len() > MAX_UI_RESOURCES {
        return Err(invalid(
            reason,
            "ui_resources",
            format!("resource count exceeds {MAX_UI_RESOURCES}"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, resource) in resources.iter().enumerate() {
        validate_ui_resource_declaration(resource)
            .map_err(|error| with_prefixed_path(error, format!("ui_resources[{index}]")))?;
        if !seen.insert(resource.uri.as_str()) {
            return Err(invalid(
                reason,
                format!("ui_resources[{index}]"),
                format!("duplicate resource uri: {}", resource.uri),
            ));
        }
    }
    check_collection_bytes(resources, "ui_resources", reason)
}

/// Validates one bounded resource JSON-RPC message: JSON-RPC 2.0 version,
/// request/response shape, allowlisted methods, id shape, and total size.
pub fn validate_ui_resource_message(message: &UiResourceMessage) -> Result<(), LoomError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if message.jsonrpc != "2.0" {
        return Err(invalid(
            reason,
            "jsonrpc",
            "resource message jsonrpc must be \"2.0\"",
        ));
    }
    let has_method = message.method.is_some();
    let has_response = message.result.is_some() || message.error.is_some();
    if has_method && has_response {
        return Err(invalid(
            reason,
            "message",
            "resource message cannot carry both method and result/error",
        ));
    }
    if !has_method && !has_response {
        return Err(invalid(
            reason,
            "message",
            "resource message must carry method or result/error",
        ));
    }
    if let Some(id) = &message.id {
        match id {
            JsonValue::String(value) => {
                check_text(value, "id", MAX_UI_ID_BYTES, reason)?;
            }
            JsonValue::Number(_) | JsonValue::Null => {}
            _ => {
                return Err(invalid(
                    reason,
                    "id",
                    "resource message id must be a string, number, or null",
                ));
            }
        }
    }
    if let Some(method) = &message.method {
        let allowed = method == "ui/initialize"
            || method == "tools/call"
            || method.starts_with("ui/notifications/");
        if !allowed {
            return Err(invalid(
                reason,
                "method",
                format!("resource message method is not allowed: {method}"),
            ));
        }
        if method.starts_with("ui/notifications/") && message.id.is_some() {
            return Err(invalid(
                reason,
                "id",
                "resource notifications must not carry an id",
            ));
        }
    }
    if has_response {
        if message.result.is_some() && message.error.is_some() {
            return Err(invalid(
                reason,
                "message",
                "resource response cannot carry both result and error",
            ));
        }
        if message.id.is_none() {
            return Err(invalid(reason, "id", "resource response must carry an id"));
        }
        if let Some(error) = &message.error {
            check_text(&error.message, "error.message", MAX_UI_TEXT_BYTES, reason)?;
            if let Some(data) = &error.data {
                check_structured_content(data, "error.data", reason)?;
            }
        }
    }
    if let Some(params) = &message.params {
        check_structured_content(params, "params", reason)?;
    }
    if let Some(result) = &message.result {
        check_structured_content(result, "result", reason)?;
    }
    let serialized = serde_json::to_vec(message).map_err(|error| {
        invalid(
            reason,
            "message",
            format!("resource message is not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_RESOURCE_MESSAGE_BYTES {
        return Err(invalid(
            reason,
            "message",
            format!("resource message exceeds {MAX_UI_RESOURCE_MESSAGE_BYTES} bytes"),
        ));
    }
    Ok(())
}
