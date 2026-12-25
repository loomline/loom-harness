//! Built-in `/skills` command (`list | show <name> | reload`).
//!
//! Displays effective skill inventory, provenance, S0 index degradation
//! status, metadata, body-source summaries (never raw skill body content), and
//! structured reload reports as display-only output.

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_protocol::results::CommandOutputAction;
use loom_resources::{
    ResourceDiagnostic, ResourceDiagnosticSeverity, ResourceKind, ResourceSnapshot, Skill,
    SkillBodySource, SkillOriginScope, SkillSourceLocation, SkillTrust,
};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, ResourceReloadReport, RuntimeCommandHandler,
};

const SKILLS_USAGE: &str = "Usage: /skills <list | show <name> | reload>";

#[derive(Debug, PartialEq, Eq)]
enum SkillsSubcommand<'a> {
    List,
    Show(&'a str),
    Reload,
}

fn parse_skills_subcommand(args: &str) -> Result<SkillsSubcommand<'_>, LoomError> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(SkillsSubcommand::List);
    }
    let mut parts = trimmed.split_whitespace();
    let sub = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();

    if sub.eq_ignore_ascii_case("list") {
        if rest.is_empty() {
            return Ok(SkillsSubcommand::List);
        }
        return Err(LoomError::new(ErrorKind::InvalidRequest, SKILLS_USAGE));
    }
    if sub.eq_ignore_ascii_case("reload") {
        if rest.is_empty() {
            return Ok(SkillsSubcommand::Reload);
        }
        return Err(LoomError::new(ErrorKind::InvalidRequest, SKILLS_USAGE));
    }
    if sub.eq_ignore_ascii_case("show") {
        if rest.len() == 1 {
            return Ok(SkillsSubcommand::Show(rest[0]));
        }
        return Err(LoomError::new(ErrorKind::InvalidRequest, SKILLS_USAGE));
    }

    Err(LoomError::new(ErrorKind::InvalidRequest, SKILLS_USAGE))
}

fn scope_label(scope: SkillOriginScope) -> &'static str {
    match scope {
        SkillOriginScope::Builtin => "builtin",
        SkillOriginScope::User => "user",
        SkillOriginScope::Project => "project",
        SkillOriginScope::UserPackage => "user_package",
        SkillOriginScope::ProjectPackage => "project_package",
        SkillOriginScope::Extension => "extension",
        SkillOriginScope::Custom => "custom",
    }
}

fn trust_label(trust: SkillTrust) -> &'static str {
    match trust {
        SkillTrust::Trusted => "trusted",
        SkillTrust::Untrusted => "untrusted",
    }
}

fn severity_label(severity: ResourceDiagnosticSeverity) -> &'static str {
    match severity {
        ResourceDiagnosticSeverity::Error => "error",
        ResourceDiagnosticSeverity::Warning => "warning",
        ResourceDiagnosticSeverity::Info => "info",
    }
}

fn format_location(location: &SkillSourceLocation) -> String {
    match location {
        SkillSourceLocation::File(path) => path.display().to_string(),
        SkillSourceLocation::Inline { label } => format!("inline:{label}"),
        SkillSourceLocation::Provider { provider_id, key } => {
            format!("provider:{provider_id}:{key}")
        }
    }
}

fn format_diagnostic_line(diag: &ResourceDiagnostic) -> String {
    format!(
        "  - [{}] {} ({})",
        severity_label(diag.severity),
        diag.message,
        diag.path.display()
    )
}

fn index_status_for_skill(
    skill: &Skill,
    rendered_body: Option<&str>,
    skills_enabled: bool,
) -> &'static str {
    if !skills_enabled || skill.disable_model_invocation {
        return "hidden";
    }
    let Some(body) = rendered_body else {
        return "omitted";
    };
    let full_prefix = format!("- {}:", skill.name);
    let name_only = format!("- {}", skill.name);
    for line in body.lines() {
        if line.starts_with(&full_prefix) {
            return "full";
        }
        if line == name_only {
            return "name-only";
        }
    }
    "omitted"
}

fn render_skills_list(snapshot: &ResourceSnapshot, skills_enabled: bool) -> String {
    let mut lines = Vec::new();
    if !skills_enabled {
        lines.push("skills disabled (skills_enabled = false)".to_string());
    }

    let mut skills: Vec<&Skill> = snapshot.resources.skills.iter().collect();
    skills.sort_by(|left, right| left.name.cmp(&right.name));

    if skills.is_empty() {
        lines.push(format!(
            "no skills loaded (generation: {})",
            snapshot.generation
        ));
        return lines.join("\n");
    }

    lines.push(format!(
        "skills (generation: {}, count: {}):",
        snapshot.generation,
        skills.len()
    ));

    let rendered_body = snapshot.rendered_model_index.body.as_deref();
    for skill in skills {
        let origin = match &skill.origin.provider_id {
            Some(provider_id) => format!("{} ({provider_id})", scope_label(skill.origin.scope)),
            None => scope_label(skill.origin.scope).to_string(),
        };
        let model_flag = if !skills_enabled || skill.disable_model_invocation {
            "disabled"
        } else {
            "enabled"
        };
        let slash_flag = if !skills_enabled || skill.disable_slash_command {
            "disabled"
        } else {
            "enabled"
        };
        let index_status = index_status_for_skill(skill, rendered_body, skills_enabled);
        lines.push(format!(
            "- {} [origin: {}, model: {}, slash: {}, index: {}]",
            skill.name, origin, model_flag, slash_flag, index_status
        ));
    }

    lines.join("\n")
}

fn diagnostic_matches_skill(diag: &ResourceDiagnostic, skill: &Skill) -> bool {
    if !matches!(diag.kind, Some(ResourceKind::Skill) | None) {
        return false;
    }
    if diag
        .name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(&skill.name))
    {
        return true;
    }
    let skill_path = skill.diagnostic_path();
    if !skill_path.as_os_str().is_empty() {
        if diag.kind == Some(ResourceKind::Skill) && diag.path == skill_path {
            return true;
        }
        if diag
            .replaced_path
            .as_deref()
            .is_some_and(|replaced| replaced == skill_path)
        {
            return true;
        }
    }
    false
}

fn render_skill_show(skill: &Skill, diagnostics: &[ResourceDiagnostic]) -> String {
    let mut lines = vec![
        format!("name: {}", skill.name),
        format!("description: {}", skill.description),
        format!("license: {}", skill.license.as_deref().unwrap_or("none")),
        format!(
            "compatibility: {}",
            skill.compatibility.as_deref().unwrap_or("none")
        ),
        format!(
            "allowed-tools: {}",
            skill
                .allowed_tools
                .as_ref()
                .map(|tools| {
                    if tools.is_empty() {
                        "none".to_string()
                    } else {
                        tools.join(", ")
                    }
                })
                .unwrap_or_else(|| "none".to_string())
        ),
    ];

    if skill.metadata.is_empty() {
        lines.push("metadata: none".to_string());
    } else {
        lines.push("metadata:".to_string());
        for (key, value) in &skill.metadata {
            lines.push(format!("  {key}: {value}"));
        }
    }

    if skill.extra.is_empty() {
        lines.push("extra: none".to_string());
    } else {
        lines.push("extra:".to_string());
        for (key, value) in &skill.extra {
            lines.push(format!("  {key}: {value}"));
        }
    }

    lines.push(format!(
        "disable-model-invocation: {}",
        skill.disable_model_invocation
    ));
    lines.push(format!(
        "disable-slash-command: {}",
        skill.disable_slash_command
    ));

    lines.push("origin:".to_string());
    lines.push(format!("  scope: {}", scope_label(skill.origin.scope)));
    lines.push(format!(
        "  provider_id: {}",
        skill.origin.provider_id.as_deref().unwrap_or("none")
    ));
    lines.push(format!("  trust: {}", trust_label(skill.origin.trust)));
    lines.push(format!(
        "  location: {}",
        format_location(&skill.origin.location)
    ));

    // Summarize body source metadata only; never read or print raw skill body content.
    lines.push("body_source:".to_string());
    match &skill.body_source {
        SkillBodySource::File {
            skill_md,
            bundle_root,
            frontmatter_digest,
            integrity,
        } => {
            lines.push("  kind: file".to_string());
            lines.push(format!("  path: {}", skill_md.display()));
            lines.push(format!(
                "  bundle_root: {}",
                bundle_root
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            ));
            lines.push(format!("  frontmatter_digest: {frontmatter_digest}"));
            lines.push(format!(
                "  integrity_verified: {}",
                if integrity.is_some() { "yes" } else { "no" }
            ));
        }
        SkillBodySource::Inline {
            body: _,
            virtual_resources,
        } => {
            lines.push("  kind: inline".to_string());
            lines.push(format!("  virtual_resources: {}", virtual_resources.len()));
        }
        SkillBodySource::Custom(_) => {
            lines.push("  kind: custom_provider".to_string());
        }
    }

    let matching: Vec<&ResourceDiagnostic> = diagnostics
        .iter()
        .filter(|diag| diagnostic_matches_skill(diag, skill))
        .collect();
    if matching.is_empty() {
        lines.push("diagnostics: none".to_string());
    } else {
        lines.push(format!("diagnostics ({}):", matching.len()));
        for diag in matching {
            lines.push(format_diagnostic_line(diag));
        }
    }

    lines.join("\n")
}

fn format_name_list(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

fn render_reload_report(report: &ResourceReloadReport) -> String {
    let mut lines = vec![
        format!("generation: {}", report.generation),
        format!("added: {}", format_name_list(&report.added)),
        format!("updated: {}", format_name_list(&report.updated)),
        format!("removed: {}", format_name_list(&report.removed)),
        format!("invalid: {}", format_name_list(&report.invalid)),
        format!("model_index_changed: {}", report.model_index_changed),
        format!("commands_changed: {}", report.commands_changed),
    ];

    if report.diagnostics.is_empty() {
        lines.push("diagnostics: none".to_string());
    } else {
        lines.push(format!("diagnostics ({}):", report.diagnostics.len()));
        for diag in &report.diagnostics {
            lines.push(format_diagnostic_line(diag));
        }
    }

    lines.join("\n")
}

/// Runtime command handler for `/skills <list | show <name> | reload>`.
pub(crate) struct SkillsCommandHandler;

#[async_trait]
impl RuntimeCommandHandler for SkillsCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let output = match parse_skills_subcommand(args)? {
            SkillsSubcommand::List => {
                let snapshot = ctx.resource_snapshot();
                let skills_enabled = ctx.skills_config().enabled;
                render_skills_list(&snapshot, skills_enabled)
            }
            SkillsSubcommand::Show(name) => {
                let snapshot = ctx.resource_snapshot();
                let Some(skill) = snapshot
                    .resources
                    .skills
                    .iter()
                    .find(|skill| skill.name == name || skill.name.eq_ignore_ascii_case(name))
                else {
                    return Err(LoomError::new(
                        ErrorKind::NotFound,
                        format!("unknown skill: {name}"),
                    ));
                };
                let diagnostics = ctx.session().resource_diagnostics();
                render_skill_show(skill, &diagnostics)
            }
            SkillsSubcommand::Reload => {
                let report = ctx.reload_resources()?;
                render_reload_report(&report)
            }
        };
        Ok(CommandExecutionOutcome::new(output).with_output_action(CommandOutputAction::Display))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use loom_resources::{SkillBodySource, SkillOrigin};

    use super::*;

    #[test]
    fn parse_subcommand_accepts_list_show_reload_and_rejects_unknown() {
        assert_eq!(parse_skills_subcommand("").unwrap(), SkillsSubcommand::List);
        assert_eq!(
            parse_skills_subcommand("  LIST  ").unwrap(),
            SkillsSubcommand::List
        );
        assert_eq!(
            parse_skills_subcommand("show alpha").unwrap(),
            SkillsSubcommand::Show("alpha")
        );
        assert_eq!(
            parse_skills_subcommand("RELOAD").unwrap(),
            SkillsSubcommand::Reload
        );

        for invalid in ["show", "show a b", "list extra", "reload now", "unknown"] {
            let err = parse_skills_subcommand(invalid).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidRequest);
            assert_eq!(err.message, SKILLS_USAGE);
        }
    }

    #[test]
    fn render_skill_show_never_leaks_inline_body_content() {
        let mut virtual_resources = BTreeMap::new();
        virtual_resources.insert("references/guide.md".to_string(), "ref content".to_string());
        let skill = Skill {
            name: "secret-inline".to_string(),
            description: "Inline summary".to_string(),
            license: Some("MIT".to_string()),
            compatibility: Some("loom >= 0.1".to_string()),
            metadata: BTreeMap::from([("version".to_string(), "1.2.3".to_string())]),
            allowed_tools: Some(vec!["read".to_string()]),
            extra: BTreeMap::from([("custom_key".to_string(), serde_json::json!("custom_val"))]),
            disable_model_invocation: false,
            disable_slash_command: true,
            origin: SkillOrigin::inline(SkillOriginScope::Extension, "demo-ext")
                .with_provider_id("demo-ext"),
            body_source: SkillBodySource::Inline {
                body: "TOP_SECRET_RAW_SKILL_BODY_SHOULD_NEVER_APPEAR".to_string(),
                virtual_resources,
            },
        };

        let output = render_skill_show(&skill, &[]);
        assert!(output.contains("name: secret-inline"), "{output}");
        assert!(output.contains("license: MIT"), "{output}");
        assert!(output.contains("compatibility: loom >= 0.1"), "{output}");
        assert!(output.contains("allowed-tools: read"), "{output}");
        assert!(output.contains("version: 1.2.3"), "{output}");
        assert!(output.contains("custom_key: \"custom_val\""), "{output}");
        assert!(output.contains("virtual_resources: 1"), "{output}");
        assert!(
            !output.contains("TOP_SECRET_RAW_SKILL_BODY_SHOULD_NEVER_APPEAR"),
            "show output must never leak raw skill body: {output}"
        );
    }

    #[test]
    fn render_skill_show_excludes_prompt_and_theme_diagnostics_with_same_name() {
        let skill = Skill::inline(
            "shared",
            "Skill named shared",
            "BODY",
            SkillOrigin::inline(SkillOriginScope::User, "user-inline"),
        );
        let diagnostics = vec![
            ResourceDiagnostic::error(
                Some(ResourceKind::Skill),
                Some("shared".to_string()),
                "/skills/shared/SKILL.md",
                "skill collision warning",
            ),
            ResourceDiagnostic::error(
                Some(ResourceKind::Prompt),
                Some("shared".to_string()),
                "/prompts/shared.md",
                "prompt parse failure",
            ),
            ResourceDiagnostic::error(
                Some(ResourceKind::Theme),
                Some("shared".to_string()),
                "/themes/shared.json",
                "theme invalid color",
            ),
            ResourceDiagnostic::error(
                None,
                Some("shared".to_string()),
                "/generic/shared",
                "untyped diagnostic for shared",
            ),
        ];

        let output = render_skill_show(&skill, &diagnostics);
        assert!(output.contains("skill collision warning"), "{output}");
        assert!(output.contains("untyped diagnostic for shared"), "{output}");
        assert!(
            !output.contains("prompt parse failure"),
            "prompt diagnostics must not appear under /skills show: {output}"
        );
        assert!(
            !output.contains("theme invalid color"),
            "theme diagnostics must not appear under /skills show: {output}"
        );
    }
}
