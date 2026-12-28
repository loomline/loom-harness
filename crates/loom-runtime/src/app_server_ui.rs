//! Protocol UI descriptor conversion helpers for [`crate::app_server`].

fn protocol_ui_slot(slot: loom_ui_contract::UiSlot) -> loom_protocol::ui_descriptors::UiSlot {
    use loom_protocol::ui_descriptors::UiSlot as Wire;
    match slot {
        loom_ui_contract::UiSlot::Status => Wire::Status,
        loom_ui_contract::UiSlot::Widget => Wire::Widget,
        loom_ui_contract::UiSlot::Header => Wire::Header,
        loom_ui_contract::UiSlot::Footer => Wire::Footer,
        loom_ui_contract::UiSlot::Toast => Wire::Toast,
        loom_ui_contract::UiSlot::AboveEditor => Wire::AboveEditor,
        loom_ui_contract::UiSlot::BelowEditor => Wire::BelowEditor,
    }
}

fn protocol_ui_descriptor(
    descriptor: loom_ui_contract::UiDescriptor,
) -> loom_protocol::ui_descriptors::UiDescriptor {
    use loom_protocol::ui_descriptors::UiDescriptorLevel as WireLevel;
    loom_protocol::ui_descriptors::UiDescriptor {
        extension: descriptor.extension,
        id: descriptor.id,
        slot: protocol_ui_slot(descriptor.slot),
        text: descriptor.text,
        title: descriptor.title,
        detail: descriptor.detail,
        level: descriptor.level.map(|level| match level {
            loom_ui_contract::UiDescriptorLevel::Info => WireLevel::Info,
            loom_ui_contract::UiDescriptorLevel::Warning => WireLevel::Warning,
            loom_ui_contract::UiDescriptorLevel::Error => WireLevel::Error,
            loom_ui_contract::UiDescriptorLevel::Success => WireLevel::Success,
        }),
        progress: descriptor.progress.map(|progress| {
            loom_protocol::ui_descriptors::UiDescriptorProgress {
                current: progress.current,
                total: progress.total,
            }
        }),
        custom_type: descriptor.custom_type,
        ephemeral: descriptor.ephemeral,
        ttl_ms: descriptor.ttl_ms,
        lines: descriptor.lines,
    }
}

fn protocol_ui_render_descriptor(
    descriptor: loom_ui_contract::UiRenderDescriptor,
) -> loom_protocol::ui_descriptors::UiRenderDescriptor {
    use loom_protocol::ui_descriptors::UiRenderKind as Wire;
    let kind = match descriptor.kind {
        loom_ui_contract::UiRenderKind::Message => Wire::Message,
        loom_ui_contract::UiRenderKind::Entry => Wire::Entry,
        loom_ui_contract::UiRenderKind::Tool => Wire::Tool,
    };
    loom_protocol::ui_descriptors::UiRenderDescriptor {
        extension: descriptor.extension,
        kind,
        custom_type: descriptor.custom_type,
        fallback_text: descriptor.fallback_text,
        title: descriptor.title,
        label: descriptor.label,
        accent: descriptor.accent,
        structured_content: descriptor.structured_content,
        slots: descriptor.slots,
        group_key: descriptor.group_key,
        group_label: descriptor.group_label,
    }
}

pub(crate) fn protocol_ui_state(
    (descriptors, render_descriptors): (
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    ),
) -> (
    Vec<loom_protocol::ui_descriptors::UiDescriptor>,
    Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
) {
    (
        descriptors
            .into_iter()
            .map(protocol_ui_descriptor)
            .collect(),
        render_descriptors
            .into_iter()
            .map(protocol_ui_render_descriptor)
            .collect(),
    )
}
