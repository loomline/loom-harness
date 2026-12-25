//! Pluggable display-only Markdown transforms applied immediately before
//! rendering. Transcript messages are never mutated by transforms.

use std::fmt;
use std::sync::Arc;

/// Hard upper bound on the byte length produced by any single transform step.
///
/// If a transform returns an empty string or exceeds this limit, the pipeline
/// falls back to the original untransformed Markdown input.
pub const MAX_MARKDOWN_TRANSFORM_BYTES: usize = 64 * 1024;

/// Display-only transform applied to Markdown text prior to terminal layout.
pub trait MarkdownTransform: Send + Sync {
    /// Rewrite `markdown` for display purposes only.
    fn transform(&self, markdown: &str) -> String;
}

/// Ordered list of display-only [`MarkdownTransform`] hooks.
#[derive(Clone, Default)]
pub struct MarkdownTransformPipeline {
    transforms: Vec<Arc<dyn MarkdownTransform>>,
}

impl fmt::Debug for MarkdownTransformPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MarkdownTransformPipeline")
            .field("len", &self.transforms.len())
            .finish()
    }
}

impl PartialEq for MarkdownTransformPipeline {
    fn eq(&self, other: &Self) -> bool {
        self.transforms.len() == other.transforms.len()
            && self
                .transforms
                .iter()
                .zip(other.transforms.iter())
                .all(|(left, right)| Arc::ptr_eq(left, right))
    }
}

impl Eq for MarkdownTransformPipeline {}

impl MarkdownTransformPipeline {
    /// Create an empty pipeline.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no transforms are registered.
    pub fn is_empty(&self) -> bool {
        self.transforms.is_empty()
    }

    /// Number of registered transforms.
    pub fn len(&self) -> usize {
        self.transforms.len()
    }

    /// Append a transform to run after all previously registered transforms.
    pub fn push(&mut self, transform: Arc<dyn MarkdownTransform>) {
        self.transforms.push(transform);
    }

    /// Builder form of [`Self::push`].
    pub fn with_transform(mut self, transform: Arc<dyn MarkdownTransform>) -> Self {
        self.push(transform);
        self
    }

    /// Run all registered transforms in order with bounded output checks.
    ///
    /// If any transform returns an empty string or more than
    /// [`MAX_MARKDOWN_TRANSFORM_BYTES`] bytes, the original `markdown` input is
    /// returned unchanged.
    pub fn apply<'a>(&self, markdown: &'a str) -> std::borrow::Cow<'a, str> {
        if self.transforms.is_empty() {
            return std::borrow::Cow::Borrowed(markdown);
        }
        let mut current = markdown.to_string();
        for transform in &self.transforms {
            let next = transform.transform(&current);
            if next.is_empty() || next.len() > MAX_MARKDOWN_TRANSFORM_BYTES {
                return std::borrow::Cow::Borrowed(markdown);
            }
            current = next;
        }
        std::borrow::Cow::Owned(current)
    }
}
