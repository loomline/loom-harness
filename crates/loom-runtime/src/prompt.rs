//! Deterministic system-prompt assembly from host-supplied sections.
//!
//! The runtime owns only the ordering and structured representation; all text
//! (role, guidelines, workspace/environment description, tool and resource
//! summaries, instruction files) comes from the host. Sections stay
//! addressable so prompt snapshots can report per-section changes.

use loom_core::{PromptSection, SystemPrompt};

/// Host-supplied prompt sections. Assembly order is fixed independent of the
/// order in which builders were called: role, environment, instructions,
/// context, guidelines, then extra sections in insertion order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptParts {
    /// Primary role/persona section (`role` by convention).
    pub role: Option<PromptSection>,
    /// Workspace or runtime environment description.
    pub environment: Option<PromptSection>,
    /// Tool, skill, or capability instructions.
    pub instructions: Vec<PromptSection>,
    /// Loaded context/instruction-file sections.
    pub context: Vec<PromptSection>,
    /// Behavioral guidelines.
    pub guidelines: Option<PromptSection>,
    /// Additional host sections appended last in insertion order.
    pub extra: Vec<PromptSection>,
}

impl PromptParts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_role(mut self, section: PromptSection) -> Self {
        self.role = Some(section);
        self
    }

    pub fn with_environment(mut self, section: PromptSection) -> Self {
        self.environment = Some(section);
        self
    }

    pub fn with_guidelines(mut self, section: PromptSection) -> Self {
        self.guidelines = Some(section);
        self
    }

    pub fn with_instruction(mut self, section: PromptSection) -> Self {
        self.instructions.push(section);
        self
    }

    pub fn with_context(mut self, section: PromptSection) -> Self {
        self.context.push(section);
        self
    }

    pub fn with_extra(mut self, section: PromptSection) -> Self {
        self.extra.push(section);
        self
    }

    pub fn push_instruction(&mut self, section: PromptSection) {
        self.instructions.push(section);
    }

    pub fn push_context(&mut self, section: PromptSection) {
        self.context.push(section);
    }

    pub fn push_extra(&mut self, section: PromptSection) {
        self.extra.push(section);
    }

    pub fn build(&self) -> SystemPrompt {
        let mut prompt = SystemPrompt::new();
        if let Some(section) = &self.role {
            prompt.push(section.clone());
        }
        if let Some(section) = &self.environment {
            prompt.push(section.clone());
        }
        for section in &self.instructions {
            prompt.push(section.clone());
        }
        for section in &self.context {
            prompt.push(section.clone());
        }
        if let Some(section) = &self.guidelines {
            prompt.push(section.clone());
        }
        for section in &self.extra {
            prompt.push(section.clone());
        }
        prompt
    }
}

/// Build a structured system prompt from host-supplied parts.
pub fn build_prompt(parts: &PromptParts) -> SystemPrompt {
    parts.build()
}
