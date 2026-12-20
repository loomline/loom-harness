//! Deterministic middleware ordering by composition slot.
//!
//! Middlewares are outermost-first. The fixed slot order encodes the
//! composition rules hosts must preserve: media resolution runs before retry
//! so media errors are never retried; retry wraps compaction so a
//! compacted-and-retried call stays inside the retry budget; budget and output
//! budget sit inside retry after compaction; extension middlewares are
//! innermost in registration order.

use std::sync::Arc;

use loom_core::Middleware;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MiddlewareSlot {
    Media,
    Retry,
    Compaction,
    Budget,
    OutputBudget,
    Extension,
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

    pub fn into_middlewares(self, is_disabled: &dyn Fn(&str) -> bool) -> Vec<Arc<dyn Middleware>> {
        order_middlewares(self.layers, is_disabled)
    }
}
