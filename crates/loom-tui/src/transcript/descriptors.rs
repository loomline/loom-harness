//! Render-descriptor preference for extension-originated transcript cells.

use std::collections::BTreeMap;

use loom_app_client::{ContentBlock, Message, Role};
use loom_protocol::ui_descriptors::{UiRenderDescriptor, UiRenderKind};

use super::{CellKind, Transcript};

pub(super) type RenderDescriptorMap = BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>;

/// Build a rendered cell when an extension message matches a render descriptor.
///
/// Extension provenance uses `extension:<extension>` or
/// `extension:<extension>:<detail>`. The custom type is the first
/// `ContentBlock::Custom` kind, falling back to the provenance kind. A
/// provenance detail or kind of `entry` selects [`UiRenderKind::Entry`];
/// otherwise the descriptor is looked up as [`UiRenderKind::Message`].
pub(super) fn message_cell_kind(
    message: &Message,
    descriptors: &RenderDescriptorMap,
) -> Option<CellKind> {
    if message.role == Role::System {
        return None;
    }
    let source = message.provenance_source()?;
    let rest = source.strip_prefix("extension:")?;
    let extension = rest
        .split(':')
        .next()
        .filter(|extension| !extension.is_empty())?;
    let detail = rest.split(':').nth(1).unwrap_or_default();
    let provenance_kind = message
        .provenance
        .as_ref()
        .map(|provenance| provenance.kind.as_str())
        .unwrap_or_default();
    let kind = if detail == "entry" || provenance_kind == "entry" {
        UiRenderKind::Entry
    } else {
        UiRenderKind::Message
    };
    let custom_type = message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Custom { kind, .. } if !kind.is_empty() => Some(kind.as_str()),
            _ => None,
        })
        .or_else(|| (!provenance_kind.is_empty()).then_some(provenance_kind))?;
    let descriptor = descriptors.get(&(extension.to_string(), kind, custom_type.to_string()))?;
    Some(rendered_cell(descriptor))
}

/// Prefer the first tool render descriptor whose custom type matches the tool name.
pub(super) fn tool_render_descriptor<'a>(
    name: &str,
    descriptors: &'a RenderDescriptorMap,
) -> Option<&'a UiRenderDescriptor> {
    descriptors
        .iter()
        .find(|((_, kind, custom_type), _)| *kind == UiRenderKind::Tool && custom_type == name)
        .map(|(_, descriptor)| descriptor)
}

/// Prefer the first tool render descriptor's fallback text matching the tool name.
pub(super) fn tool_render_text(name: &str, descriptors: &RenderDescriptorMap) -> Option<String> {
    tool_render_descriptor(name, descriptors).map(|descriptor| descriptor.fallback_text.clone())
}

/// Build the plain-text fallback cell for a render descriptor.
pub(super) fn rendered_cell(descriptor: &UiRenderDescriptor) -> CellKind {
    CellKind::Rendered {
        extension: descriptor.extension.clone(),
        kind: descriptor.kind,
        custom_type: descriptor.custom_type.clone(),
        title: descriptor.title.clone(),
        label: descriptor.label.clone(),
        accent: descriptor.accent.clone(),
        text: descriptor.fallback_text.clone(),
        structured_content: descriptor.structured_content.clone(),
        slots: descriptor.slots.clone(),
    }
}

/// Replace the transcript's render descriptors and refresh matching cells.
pub(super) fn set_render_descriptors(
    transcript: &mut Transcript,
    descriptors: RenderDescriptorMap,
) {
    let previous = std::mem::replace(&mut transcript.render_descriptors, descriptors);
    let descriptors = std::mem::take(&mut transcript.render_descriptors);
    for cell in &mut transcript.cells {
        match &mut cell.kind {
            CellKind::Rendered {
                extension,
                kind,
                custom_type,
                title,
                label,
                accent,
                text,
                structured_content,
                slots,
            } => {
                let key = (extension.clone(), *kind, custom_type.clone());
                let Some(descriptor) = descriptors.get(&key) else {
                    continue;
                };
                let changed = *title != descriptor.title
                    || *label != descriptor.label
                    || *accent != descriptor.accent
                    || *text != descriptor.fallback_text
                    || *structured_content != descriptor.structured_content
                    || *slots != descriptor.slots;
                if changed {
                    *title = descriptor.title.clone();
                    *label = descriptor.label.clone();
                    *accent = descriptor.accent.clone();
                    *text = descriptor.fallback_text.clone();
                    *structured_content = descriptor.structured_content.clone();
                    *slots = descriptor.slots.clone();
                    cell.invalidate();
                }
            }
            CellKind::Tool {
                name, render_text, ..
            } => {
                let prev_desc = tool_render_descriptor(name, &previous);
                let next_desc = tool_render_descriptor(name, &descriptors);
                let next = next_desc.map(|descriptor| descriptor.fallback_text.clone());
                let meta_changed = prev_desc != next_desc;
                if *render_text != next || meta_changed {
                    *render_text = next;
                    cell.invalidate();
                }
            }
            CellKind::ActivityGroup { entries, .. } => {
                let mut changed = false;
                for entry in entries {
                    if let super::ActivityEntry::Tool { tool, .. } = entry {
                        let prev_desc = tool_render_descriptor(&tool.name, &previous);
                        let next_desc = tool_render_descriptor(&tool.name, &descriptors);
                        let next = next_desc.map(|descriptor| descriptor.fallback_text.clone());
                        if tool.render_text != next || prev_desc != next_desc {
                            tool.render_text = next;
                            changed = true;
                        }
                    }
                }
                if changed {
                    cell.invalidate();
                }
            }
            _ => {}
        }
    }
    transcript.render_descriptors = descriptors;
}
