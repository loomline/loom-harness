//! Deterministic middleware ordering by composition slot.
//!
//! Middlewares are outermost-first. Per-point slot ordering (C1):
//! - `model_call`: `Media -> Retry -> Compaction -> Budget -> Extension`
//!   (`OutputBudget` belongs strictly to `tool_call` and is excluded here).
//! - `tool_call`: `OutputBudget -> Retry -> Extension`
//! - `compaction`: `Retry -> Extension`
//!
//! Flat [`order_middlewares`] preserves insertion order within each slot for
//! unified `Agent` registration where every middleware implements only the
//! points it wraps.

use std::sync::Arc;

use loom_core::{Middleware, MiddlewarePoint};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MiddlewareSlot {
    Media,
    Retry,
    Compaction,
    Budget,
    OutputBudget,
    Extension,
}

impl MiddlewareSlot {
    /// Returns the C1 sort key for `point`, or `None` if this slot does not
    /// participate in `point`.
    pub fn order_for_point(self, point: MiddlewarePoint) -> Option<u8> {
        match point {
            MiddlewarePoint::ModelCall => match self {
                Self::Media => Some(0),
                Self::Retry => Some(1),
                Self::Compaction => Some(2),
                Self::Budget => Some(3),
                Self::OutputBudget => None,
                Self::Extension => Some(4),
            },
            MiddlewarePoint::ToolCall => match self {
                Self::OutputBudget => Some(0),
                Self::Retry => Some(1),
                Self::Extension => Some(2),
                Self::Media | Self::Compaction | Self::Budget => None,
            },
            MiddlewarePoint::Compaction => match self {
                Self::Retry => Some(0),
                Self::Extension => Some(1),
                Self::Media | Self::Compaction | Self::Budget | Self::OutputBudget => None,
            },
            MiddlewarePoint::SystemPrompt => match self {
                Self::Extension => Some(0),
                Self::Media
                | Self::Retry
                | Self::Compaction
                | Self::Budget
                | Self::OutputBudget => None,
            },
        }
    }
}

#[derive(Clone)]
pub struct MiddlewareLayer {
    pub slot: MiddlewareSlot,
    pub name: String,
    pub middleware: Arc<dyn Middleware>,
}

impl MiddlewareLayer {
    pub fn new(
        slot: MiddlewareSlot,
        name: impl Into<String>,
        middleware: Arc<dyn Middleware>,
    ) -> Self {
        Self {
            slot,
            name: name.into(),
            middleware,
        }
    }
}

/// Filter disabled names and sort layers by slot, preserving insertion order
/// within a slot. Returns middlewares first-added outermost (the core agent's
/// onion composition expects the first element outermost).
pub fn order_middlewares(
    layers: Vec<MiddlewareLayer>,
    is_disabled: &dyn Fn(&str) -> bool,
) -> Vec<Arc<dyn Middleware>> {
    let mut ordered: Vec<MiddlewareLayer> = layers
        .into_iter()
        .filter(|layer| !is_disabled(&layer.name))
        .collect();
    ordered.sort_by_key(|layer| layer.slot);
    ordered.into_iter().map(|layer| layer.middleware).collect()
}

/// Filter disabled names and order layers for a specific [`MiddlewarePoint`]
/// using the authoritative C1 slot order, preserving each layer's numeric slot
/// rank for [`loom_core::MiddlewareRegistry`] ordering.
pub fn order_middlewares_for_point_with_rank(
    layers: Vec<MiddlewareLayer>,
    point: MiddlewarePoint,
    is_disabled: &dyn Fn(&str) -> bool,
) -> Vec<(u8, MiddlewareLayer)> {
    let mut ordered: Vec<(u8, MiddlewareLayer)> = layers
        .into_iter()
        .filter(|layer| !is_disabled(&layer.name))
        .filter_map(|layer| layer.slot.order_for_point(point).map(|rank| (rank, layer)))
        .collect();
    ordered.sort_by_key(|(rank, _)| *rank);
    ordered
}

/// Filter disabled names and order layers for a specific [`MiddlewarePoint`]
/// using the authoritative C1 slot order. Slots excluded from `point` (for
/// example `OutputBudget` on `model_call`) are omitted.
pub fn order_middlewares_for_point(
    layers: Vec<MiddlewareLayer>,
    point: MiddlewarePoint,
    is_disabled: &dyn Fn(&str) -> bool,
) -> Vec<Arc<dyn Middleware>> {
    order_middlewares_for_point_with_rank(layers, point, is_disabled)
        .into_iter()
        .map(|(_, layer)| layer.middleware)
        .collect()
}

/// Builder collecting middleware layers before ordering.
#[derive(Default, Clone)]
pub struct MiddlewareStack {
    layers: Vec<MiddlewareLayer>,
}

impl MiddlewareStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(
        &mut self,
        slot: MiddlewareSlot,
        name: impl Into<String>,
        middleware: Arc<dyn Middleware>,
    ) {
        self.layers
            .push(MiddlewareLayer::new(slot, name, middleware));
    }

    pub fn with(
        mut self,
        slot: MiddlewareSlot,
        name: impl Into<String>,
        middleware: Arc<dyn Middleware>,
    ) -> Self {
        self.push(slot, name, middleware);
        self
    }

    pub fn extend(&mut self, layers: impl IntoIterator<Item = MiddlewareLayer>) {
        self.layers.extend(layers);
    }

    pub fn layers(&self) -> &[MiddlewareLayer] {
        &self.layers
    }

    pub fn order(&self, is_disabled: &dyn Fn(&str) -> bool) -> Vec<Arc<dyn Middleware>> {
        order_middlewares(self.layers.clone(), is_disabled)
    }

    pub fn order_for_point(
        &self,
        point: MiddlewarePoint,
        is_disabled: &dyn Fn(&str) -> bool,
    ) -> Vec<Arc<dyn Middleware>> {
        order_middlewares_for_point(self.layers.clone(), point, is_disabled)
    }

    pub fn into_middlewares(self, is_disabled: &dyn Fn(&str) -> bool) -> Vec<Arc<dyn Middleware>> {
        order_middlewares(self.layers, is_disabled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Marker;
    impl Middleware for Marker {}

    #[test]
    fn per_point_slot_order_matches_c1() {
        let media: Arc<dyn Middleware> = Arc::new(Marker);
        let retry: Arc<dyn Middleware> = Arc::new(Marker);
        let compaction: Arc<dyn Middleware> = Arc::new(Marker);
        let budget: Arc<dyn Middleware> = Arc::new(Marker);
        let output: Arc<dyn Middleware> = Arc::new(Marker);
        let ext: Arc<dyn Middleware> = Arc::new(Marker);

        let stack = MiddlewareStack::new()
            .with(MiddlewareSlot::Extension, "ext", Arc::clone(&ext))
            .with(MiddlewareSlot::OutputBudget, "output", Arc::clone(&output))
            .with(MiddlewareSlot::Budget, "budget", Arc::clone(&budget))
            .with(
                MiddlewareSlot::Compaction,
                "compaction",
                Arc::clone(&compaction),
            )
            .with(MiddlewareSlot::Retry, "retry", Arc::clone(&retry))
            .with(MiddlewareSlot::Media, "media", Arc::clone(&media));

        let model_call = stack.order_for_point(MiddlewarePoint::ModelCall, &|_| false);
        assert_eq!(model_call.len(), 5);
        assert!(Arc::ptr_eq(&model_call[0], &media));
        assert!(Arc::ptr_eq(&model_call[1], &retry));
        assert!(Arc::ptr_eq(&model_call[2], &compaction));
        assert!(Arc::ptr_eq(&model_call[3], &budget));
        assert!(Arc::ptr_eq(&model_call[4], &ext));

        let tool_call = stack.order_for_point(MiddlewarePoint::ToolCall, &|_| false);
        assert_eq!(tool_call.len(), 3);
        assert!(Arc::ptr_eq(&tool_call[0], &output));
        assert!(Arc::ptr_eq(&tool_call[1], &retry));
        assert!(Arc::ptr_eq(&tool_call[2], &ext));

        let compact = stack.order_for_point(MiddlewarePoint::Compaction, &|_| false);
        assert_eq!(compact.len(), 2);
        assert!(Arc::ptr_eq(&compact[0], &retry));
        assert!(Arc::ptr_eq(&compact[1], &ext));

        let sys = stack.order_for_point(MiddlewarePoint::SystemPrompt, &|_| false);
        assert_eq!(sys.len(), 1);
        assert!(Arc::ptr_eq(&sys[0], &ext));
    }
}
