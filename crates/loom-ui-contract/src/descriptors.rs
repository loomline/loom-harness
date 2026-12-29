//! Declarative UI descriptors, render descriptors, and fail-closed client
//! capability negotiation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::document::{MAX_UI_DOCUMENT_BYTES, MAX_UI_TEXT_BYTES};
use crate::error::UiContractError;
use crate::validate::{
    check_collection_bytes, check_extension_id, check_id_syntax, check_identifier,
    check_required_text, check_structured_content, check_text, is_false,
};

/// Maximum number of UI descriptors in one snapshot or event.
pub const MAX_UI_DESCRIPTORS: usize = 128;
/// Maximum number of render descriptors in one snapshot or event.
pub const MAX_UI_RENDER_DESCRIPTORS: usize = 64;
/// Maximum serialized byte length of a descriptor collection.
pub const MAX_UI_DESCRIPTOR_BYTES: usize = MAX_UI_DOCUMENT_BYTES;
/// Maximum serialized byte length of a structured content payload.
pub const MAX_UI_STRUCTURED_CONTENT_BYTES: usize = 16 * 1024;
/// Maximum number of lines in a multi-line descriptor widget.
pub const MAX_UI_DESCRIPTOR_LINES: usize = 16;
/// Maximum byte length of a single line in a multi-line descriptor widget.
pub const MAX_UI_DESCRIPTOR_LINE_BYTES: usize = 1024;

/// Structured reason for malformed descriptors.
pub const REASON_INVALID_UI_DESCRIPTOR: &str = "invalid_ui_descriptor";
/// Structured reason when a host or client cannot accept a rich UI declaration
/// or message.
pub const REASON_UI_UNSUPPORTED: &str = "ui_unsupported";

/// Declarative presentation slot a descriptor targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSlot {
    Status,
    Widget,
    Header,
    Footer,
    Toast,
    AboveEditor,
    BelowEditor,
}

impl UiSlot {
    pub const ALL: [UiSlot; 7] = [
        UiSlot::Status,
        UiSlot::Widget,
        UiSlot::Header,
        UiSlot::Footer,
        UiSlot::Toast,
        UiSlot::AboveEditor,
        UiSlot::BelowEditor,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiSlot::Status => "status",
            UiSlot::Widget => "widget",
            UiSlot::Header => "header",
            UiSlot::Footer => "footer",
            UiSlot::Toast => "toast",
            UiSlot::AboveEditor => "above_editor",
            UiSlot::BelowEditor => "below_editor",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "status" => Some(UiSlot::Status),
            "widget" => Some(UiSlot::Widget),
            "header" => Some(UiSlot::Header),
            "footer" => Some(UiSlot::Footer),
            "toast" => Some(UiSlot::Toast),
            "above_editor" => Some(UiSlot::AboveEditor),
            "below_editor" => Some(UiSlot::BelowEditor),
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
    /// Optional auto-dismiss duration in milliseconds (for transient slots such as `toast`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Optional multi-line widget rows (primarily for `above_editor` / `below_editor` slots).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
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

/// Optional per-slot overrides for a [`UiRenderDescriptor`].
///
/// Frontends merge any populated slot over their default renderer chrome while
/// preserving defaults for omitted slots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiRenderSlots {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl UiRenderSlots {
    /// Returns `true` when none of `header`, `summary`, `body`, or `detail`
    /// contain non-whitespace text.
    pub fn is_effectively_empty(&self) -> bool {
        [
            self.header.as_deref(),
            self.summary.as_deref(),
            self.body.as_deref(),
            self.detail.as_deref(),
        ]
        .into_iter()
        .flatten()
        .all(|text| text.trim().is_empty())
    }
}

/// Advisory keybinding chord hint advertised by a command descriptor.
///
/// Clients treat this strictly as a secondary hint: user-configured bindings
/// and reserved/built-in keys always take precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeybindingHint {
    pub chord: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<UiRenderSlots>,
    /// Optional coalescing key grouping consecutive tool calls together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_key: Option<String>,
    /// Optional header label displayed for a coalesced group of tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_label: Option<String>,
}

/// Validates a descriptor identifier for removal and lookup paths.
pub fn validate_ui_descriptor_id(id: &str) -> Result<(), UiContractError> {
    check_id_syntax(id, "id", "id", REASON_INVALID_UI_DESCRIPTOR)
}

/// Validates a render descriptor custom type for removal and lookup paths.
pub fn validate_render_custom_type(custom_type: &str) -> Result<(), UiContractError> {
    check_identifier(custom_type, "custom_type", REASON_INVALID_UI_DESCRIPTOR)
}

/// Validates one descriptor against contract bounds.
pub fn validate_ui_descriptor(descriptor: &UiDescriptor) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    check_extension_id(&descriptor.extension, "extension", reason)?;
    check_id_syntax(&descriptor.id, "id", "id", reason)?;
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
            return Err(UiContractError::invalid(
                reason,
                "progress.total",
                "progress total must be positive",
            ));
        }
        if progress.current > total {
            return Err(UiContractError::invalid(
                reason,
                "progress.current",
                "progress current must not exceed total",
            ));
        }
    }
    if descriptor.lines.len() > MAX_UI_DESCRIPTOR_LINES {
        return Err(UiContractError::invalid(
            reason,
            "lines",
            format!("descriptor lines exceed {MAX_UI_DESCRIPTOR_LINES} entries"),
        ));
    }
    for (index, line) in descriptor.lines.iter().enumerate() {
        check_text(
            line,
            &format!("lines[{index}]"),
            MAX_UI_DESCRIPTOR_LINE_BYTES,
            reason,
        )?;
    }
    Ok(())
}

/// Validates a full descriptor collection: count, per-descriptor bounds,
/// unique `(extension, id)` keys, and total serialized bytes.
pub fn validate_ui_descriptors(descriptors: &[UiDescriptor]) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    if descriptors.len() > MAX_UI_DESCRIPTORS {
        return Err(UiContractError::invalid(
            reason,
            "ui_descriptors",
            format!("UI descriptor limit reached: maximum {MAX_UI_DESCRIPTORS} entries"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, descriptor) in descriptors.iter().enumerate() {
        validate_ui_descriptor(descriptor)
            .map_err(|error| error.with_prefixed_path(format!("ui_descriptors[{index}]")))?;
        if !seen.insert((descriptor.extension.as_str(), descriptor.id.as_str())) {
            return Err(UiContractError::invalid(
                reason,
                format!("ui_descriptors[{index}]"),
                format!(
                    "duplicate descriptor key: ({}, {})",
                    descriptor.extension, descriptor.id
                ),
            ));
        }
    }
    check_collection_bytes(
        descriptors,
        "ui_descriptors",
        MAX_UI_DESCRIPTOR_BYTES,
        reason,
    )
}

/// Validates one render descriptor against contract bounds.
pub fn validate_ui_render_descriptor(
    descriptor: &UiRenderDescriptor,
) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    check_extension_id(&descriptor.extension, "extension", reason)?;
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
    if let Some(slots) = &descriptor.slots {
        if let Some(header) = &slots.header {
            check_text(header, "slots.header", MAX_UI_TEXT_BYTES, reason)?;
        }
        if let Some(summary) = &slots.summary {
            check_text(summary, "slots.summary", MAX_UI_TEXT_BYTES, reason)?;
        }
        if let Some(body) = &slots.body {
            check_text(body, "slots.body", MAX_UI_TEXT_BYTES, reason)?;
        }
        if let Some(detail) = &slots.detail {
            check_text(detail, "slots.detail", MAX_UI_TEXT_BYTES, reason)?;
        }
    }
    if let Some(group_key) = &descriptor.group_key {
        check_identifier(group_key, "group_key", reason)?;
    }
    if let Some(group_label) = &descriptor.group_label {
        check_text(group_label, "group_label", MAX_UI_TEXT_BYTES, reason)?;
    }
    Ok(())
}

/// Validates a full render descriptor collection.
pub fn validate_ui_render_descriptors(
    descriptors: &[UiRenderDescriptor],
) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_DESCRIPTOR;
    if descriptors.len() > MAX_UI_RENDER_DESCRIPTORS {
        return Err(UiContractError::invalid(
            reason,
            "ui_render_descriptors",
            format!(
                "UI render descriptor limit reached: maximum {MAX_UI_RENDER_DESCRIPTORS} entries"
            ),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, descriptor) in descriptors.iter().enumerate() {
        validate_ui_render_descriptor(descriptor)
            .map_err(|error| error.with_prefixed_path(format!("ui_render_descriptors[{index}]")))?;
        if !seen.insert((
            descriptor.extension.as_str(),
            descriptor.kind.as_str(),
            descriptor.custom_type.as_str(),
        )) {
            return Err(UiContractError::invalid(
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
    check_collection_bytes(
        descriptors,
        "ui_render_descriptors",
        MAX_UI_DESCRIPTOR_BYTES,
        reason,
    )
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
    AboveEditor,
    BelowEditor,
    Render,
}

impl UiCapabilitySlot {
    pub const ALL: [UiCapabilitySlot; 8] = [
        UiCapabilitySlot::Status,
        UiCapabilitySlot::Widget,
        UiCapabilitySlot::Header,
        UiCapabilitySlot::Footer,
        UiCapabilitySlot::Toast,
        UiCapabilitySlot::AboveEditor,
        UiCapabilitySlot::BelowEditor,
        UiCapabilitySlot::Render,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiCapabilitySlot::Status => "status",
            UiCapabilitySlot::Widget => "widget",
            UiCapabilitySlot::Header => "header",
            UiCapabilitySlot::Footer => "footer",
            UiCapabilitySlot::Toast => "toast",
            UiCapabilitySlot::AboveEditor => "above_editor",
            UiCapabilitySlot::BelowEditor => "below_editor",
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
            "above_editor" => Some(UiCapabilitySlot::AboveEditor),
            "below_editor" => Some(UiCapabilitySlot::BelowEditor),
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
            UiSlot::AboveEditor => UiCapabilitySlot::AboveEditor,
            UiSlot::BelowEditor => UiCapabilitySlot::BelowEditor,
        }
    }
}

/// Parsed UI capabilities advertised by a client during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientUiCapabilities {
    pub slots: BTreeSet<UiCapabilitySlot>,
    pub modals: bool,
    pub rich_ui: bool,
    pub ui_resources: bool,
}

impl ClientUiCapabilities {
    /// Every descriptor slot, render descriptors, and interactive modals; no
    /// rich resource surface.
    pub fn all() -> Self {
        Self {
            slots: UiCapabilitySlot::ALL.into_iter().collect(),
            modals: true,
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

    /// True when the client supports interactive modal/rich UI documents.
    /// Passive descriptor-only clients return false.
    pub fn supports_interactive_modal(&self) -> bool {
        self.modals || self.rich_ui
    }

    pub fn supports_resources(&self) -> bool {
        self.rich_ui && self.ui_resources
    }

    pub fn is_enabled(&self) -> bool {
        !self.slots.is_empty() || self.modals || self.rich_ui || self.ui_resources
    }

    /// Intersects client-advertised capabilities with host-enabled surfaces.
    ///
    /// Disabling `allow_rich_ui` also clears `ui_resources` because resource
    /// surfaces require `rich_ui`; `modals` remains enabled when either
    /// `self.modals && allow_descriptors` or `rich_ui` holds.
    pub fn intersect(
        &self,
        allow_descriptors: bool,
        allow_rich_ui: bool,
        allow_ui_resources: bool,
    ) -> ClientUiCapabilities {
        let slots = if allow_descriptors {
            self.slots.clone()
        } else {
            BTreeSet::new()
        };
        let rich_ui = self.rich_ui && allow_rich_ui;
        let modals = (self.modals && allow_descriptors) || rich_ui;
        let ui_resources = rich_ui && self.ui_resources && allow_ui_resources;
        ClientUiCapabilities {
            slots,
            modals,
            rich_ui,
            ui_resources,
        }
    }
}

/// Parses the `initialize` `capabilities` value into UI capabilities.
///
/// Accepts the legacy boolean `extension_ui` flag (true means every descriptor
/// slot, render descriptors, and interactive modals), or an object under
/// `extension_ui`, `ui`, or the capabilities root with `slots`, `modals`,
/// `rich_ui`, and `ui_resources` fields. Unknown capability fields are ignored.
/// Structured objects fail closed: omitted fields mean no support rather than
/// inheriting every slot or modal support.
pub fn parse_client_ui_capabilities(
    capabilities: Option<&JsonValue>,
) -> Result<ClientUiCapabilities, UiContractError> {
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
        || capabilities.get("modals").is_some()
        || capabilities.get("rich_ui").is_some()
        || capabilities.get("ui_resources").is_some()
    {
        capabilities
    } else {
        return Ok(ClientUiCapabilities::none());
    };
    match raw {
        JsonValue::Null | JsonValue::Bool(false) => Ok(ClientUiCapabilities::none()),
        JsonValue::Bool(true) => Ok(ClientUiCapabilities::all()),
        JsonValue::Object(object) => {
            // Structured capability objects default omitted fields to absent/false;
            // only the legacy boolean form enables all descriptor slots.
            let mut caps = ClientUiCapabilities::none();
            if let Some(slots) = object.get("slots") {
                let array = slots.as_array().ok_or_else(|| {
                    UiContractError::invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.slots",
                        "slots must be an array of slot names",
                    )
                })?;
                for (index, entry) in array.iter().enumerate() {
                    let name = entry.as_str().ok_or_else(|| {
                        UiContractError::invalid(
                            REASON_INVALID_UI_DESCRIPTOR,
                            format!("capabilities.extension_ui.slots[{index}]"),
                            "slot names must be strings",
                        )
                    })?;
                    let slot = UiCapabilitySlot::parse(name).ok_or_else(|| {
                        UiContractError::invalid(
                            REASON_INVALID_UI_DESCRIPTOR,
                            format!("capabilities.extension_ui.slots[{index}]"),
                            format!("unknown UI capability slot: {name}"),
                        )
                    })?;
                    caps.slots.insert(slot);
                }
            }
            if let Some(value) = object.get("modals") {
                caps.modals = value.as_bool().ok_or_else(|| {
                    UiContractError::invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.modals",
                        "modals must be a boolean",
                    )
                })?;
            }
            if let Some(value) = object.get("rich_ui") {
                caps.rich_ui = value.as_bool().ok_or_else(|| {
                    UiContractError::invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.rich_ui",
                        "rich_ui must be a boolean",
                    )
                })?;
            }
            if let Some(value) = object.get("ui_resources") {
                caps.ui_resources = value.as_bool().ok_or_else(|| {
                    UiContractError::invalid(
                        REASON_INVALID_UI_DESCRIPTOR,
                        "capabilities.extension_ui.ui_resources",
                        "ui_resources must be a boolean",
                    )
                })?;
            }
            Ok(caps)
        }
        _ => Err(UiContractError::invalid(
            REASON_INVALID_UI_DESCRIPTOR,
            "capabilities.extension_ui",
            "extension_ui capability must be a boolean or object",
        )),
    }
}
