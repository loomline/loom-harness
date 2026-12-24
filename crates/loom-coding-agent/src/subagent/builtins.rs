//! Built-in subagent definitions shipped by `loom-coding-agent`.

use loom_subagent::SubagentDefinition;

pub const GENERAL_PURPOSE_SUBAGENT_NAME: &str = "general-purpose";
pub const RESEARCH_SUBAGENT_NAME: &str = "research";
pub const SELF_SUBAGENT_NAME: &str = "self";

/// Built-in definitions registered by `loom-coding-agent`.
///
/// There is no implicit `"default"` definition; callers must name a specific
/// subagent definition such as `general-purpose`, `research`, or `self`.
pub fn builtin_subagent_definitions() -> Vec<SubagentDefinition> {
    vec![
        SubagentDefinition::named(GENERAL_PURPOSE_SUBAGENT_NAME)
            .with_description(
                "General-purpose delegated agent for bounded implementation, analysis, or verification tasks.",
            )
            .with_prompt(
                "Complete the delegated task thoroughly within scope. Report concrete changes, evidence, and a concise final answer.",
            )
            .with_color("accent")
            .with_enabled(true)
            .with_subagent(true)
            .with_main_agent(false),
        SubagentDefinition::named(RESEARCH_SUBAGENT_NAME)
            .with_description(
                "Read-only research agent for inspecting files, searching code, and answering questions without modifying state.",
            )
            .with_prompt(
                "Investigate the delegated question using read-only tools only. Cite exact file paths and evidence in a concise final answer.",
            )
            .with_color("info")
            .with_read_only(true)
            .with_inject_context_files(false)
            .with_enabled(true)
            .with_subagent(true)
            .with_main_agent(false),
        SubagentDefinition::named(SELF_SUBAGENT_NAME)
            .with_description(
                "Caller-clone agent inheriting the immediate parent's narrowed prompt, model, thinking level, and tools with a fresh transcript.",
            )
            .with_color("tool")
            .with_enabled(true)
            .with_subagent(true)
            .with_main_agent(false),
    ]
}
