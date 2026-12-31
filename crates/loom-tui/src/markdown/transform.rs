//! Pluggable display-only Markdown transforms applied immediately before
//! rendering. Transcript messages are never mutated by transforms.

use std::fmt;
use std::sync::Arc;

use super::mermaid::{BuiltinMermaidTransform, MermaidRenderMode, contains_mermaid_fence};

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
    builtin_mermaid: Option<Arc<BuiltinMermaidTransform>>,
}

impl fmt::Debug for MarkdownTransformPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MarkdownTransformPipeline")
            .field("len", &self.transforms.len())
            .field("mermaid", &self.mermaid_mode())
            .finish()
    }
}

impl PartialEq for MarkdownTransformPipeline {
    fn eq(&self, other: &Self) -> bool {
        self.builtin_mermaid == other.builtin_mermaid
            && self.transforms.len() == other.transforms.len()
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

    /// Whether no transforms (including built-in Mermaid) are registered.
    pub fn is_empty(&self) -> bool {
        self.transforms.is_empty() && self.builtin_mermaid.is_none()
    }

    /// Number of registered transforms (including built-in Mermaid when enabled).
    pub fn len(&self) -> usize {
        self.transforms.len() + usize::from(self.builtin_mermaid.is_some())
    }

    /// Currently configured built-in Mermaid render mode.
    pub fn mermaid_mode(&self) -> MermaidRenderMode {
        self.builtin_mermaid
            .as_ref()
            .map_or(MermaidRenderMode::Off, |transform| transform.mode())
    }

    /// Enable, reconfigure, or disable the built-in pure-Rust Mermaid renderer.
    pub fn with_mermaid(mut self, mode: MermaidRenderMode) -> Self {
        self.builtin_mermaid = match mode {
            MermaidRenderMode::Off => None,
            MermaidRenderMode::On | MermaidRenderMode::Streaming => {
                Some(Arc::new(BuiltinMermaidTransform::new(mode)))
            }
        };
        self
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
    /// Custom host transforms run before the built-in Mermaid transform so
    /// hosts can intercept, replace, or rewrite Mermaid fences freely. If any
    /// transform returns an empty string or more than
    /// [`MAX_MARKDOWN_TRANSFORM_BYTES`] bytes, the original `markdown` input is
    /// returned unchanged.
    pub fn apply<'a>(&self, markdown: &'a str) -> std::borrow::Cow<'a, str> {
        let run_mermaid = self
            .builtin_mermaid
            .as_ref()
            .is_some_and(|_| contains_mermaid_fence(markdown));
        if self.transforms.is_empty() && !run_mermaid {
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
        if let Some(mermaid) = &self.builtin_mermaid
            && contains_mermaid_fence(&current)
        {
            let next = mermaid.transform(&current);
            if next.is_empty() || next.len() > MAX_MARKDOWN_TRANSFORM_BYTES {
                return std::borrow::Cow::Borrowed(markdown);
            }
            current = next;
        }
        std::borrow::Cow::Owned(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ReplaceFence;
    impl MarkdownTransform for ReplaceFence {
        fn transform(&self, markdown: &str) -> String {
            markdown.replace("mermaid", "text")
        }
    }

    #[test]
    fn pipeline_with_mermaid_enables_disables_and_compares_mode() {
        let empty = MarkdownTransformPipeline::default();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.mermaid_mode(), MermaidRenderMode::Off);

        let on = MarkdownTransformPipeline::new().with_mermaid(MermaidRenderMode::On);
        assert!(!on.is_empty());
        assert_eq!(on.len(), 1);
        assert_eq!(on.mermaid_mode(), MermaidRenderMode::On);
        assert_ne!(on, empty);

        let off = on.clone().with_mermaid(MermaidRenderMode::Off);
        assert!(off.is_empty());
        assert_eq!(off, empty);

        // Documents without Mermaid fences stay borrowed with zero allocation.
        let plain = "# Hello\n\nPlain text.";
        assert!(matches!(on.apply(plain), std::borrow::Cow::Borrowed(_)));

        let md = "```mermaid\nflowchart TD\n  A[Start] --> B[End]\n```\n";
        let rendered = on.apply(md);
        assert!(rendered.contains("mermaid-diagram"), "{rendered}");
        assert!(rendered.contains('▼'), "{rendered}");

        // Custom transforms run before built-in Mermaid and can replace it.
        let overridden = MarkdownTransformPipeline::new()
            .with_transform(Arc::new(ReplaceFence))
            .with_mermaid(MermaidRenderMode::On);
        let out = overridden.apply(md);
        assert!(!out.contains("mermaid-diagram"), "{out}");
        assert!(out.contains("```text"), "{out}");
    }
}
