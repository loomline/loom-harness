//! Markdown + YAML frontmatter parser for [`SubagentDefinition`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_yaml_ng::{Mapping, Value as YamlValue};

use loom_core::PermissionMode;

use crate::definition::{SubagentDefinition, SubagentDependencies};

/// Severity of a diagnostic emitted while parsing, discovering, or overriding
/// subagent definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
    Ignored,
}

/// Non-fatal diagnostic attached to definition parsing, discovery, dependency
/// checks, or override application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionDiagnostic {
    pub severity: DiagnosticSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl DefinitionDiagnostic {
    pub fn new(
        severity: DiagnosticSeverity,
        definition: Option<String>,
        path: Option<PathBuf>,
        field: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            definition,
            path,
            field,
            message: message.into(),
        }
    }

    pub fn error(
        definition: Option<&str>,
        path: Option<&Path>,
        field: Option<&str>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            DiagnosticSeverity::Error,
            definition.map(str::to_string),
            path.map(Path::to_path_buf),
            field.map(str::to_string),
            message,
        )
    }

    pub fn warning(
        definition: Option<&str>,
        path: Option<&Path>,
        field: Option<&str>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            DiagnosticSeverity::Warning,
            definition.map(str::to_string),
            path.map(Path::to_path_buf),
            field.map(str::to_string),
            message,
        )
    }

    pub fn ignored(
        definition: Option<&str>,
        path: Option<&Path>,
        field: Option<&str>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            DiagnosticSeverity::Ignored,
            definition.map(str::to_string),
            path.map(Path::to_path_buf),
            field.map(str::to_string),
            message,
        )
    }
}

/// Host-supplied options for parsing Markdown + YAML subagent definitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseOptions {
    /// Mapping from host-specific frontmatter field names to canonical names
    /// (for example mapping a host's context-file flag to `injectContextFiles`).
    pub field_aliases: BTreeMap<String, String>,
}

impl ParseOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_alias(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.field_aliases.insert(from.into(), to.into());
        self
    }
}

/// Result of parsing a single Markdown + YAML frontmatter definition file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSubagentFile {
    pub definition: Option<SubagentDefinition>,
    pub token_estimate: usize,
    pub diagnostics: Vec<DefinitionDiagnostic>,
}

/// Approximate token count for a definition's prompt body.
pub fn estimate_prompt_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    trimmed.chars().count().div_ceil(4)
}

/// Parse a Markdown + YAML frontmatter subagent definition.
///
/// Unknown frontmatter fields are ignored with [`DiagnosticSeverity::Warning`].
/// Invalid known fields fail closed for this definition alone, returning
/// `definition: None` with [`DiagnosticSeverity::Error`] diagnostics.
pub fn parse_subagent_markdown(
    input: &str,
    path: Option<&Path>,
    fallback_name: Option<&str>,
    options: &ParseOptions,
) -> ParsedSubagentFile {
    let mut diagnostics = Vec::new();
    let (frontmatter, body) = match split_frontmatter(input) {
        Ok(parts) => parts,
        Err(message) => {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                path,
                None,
                message,
            ));
            return ParsedSubagentFile {
                definition: None,
                token_estimate: 0,
                diagnostics,
            };
        }
    };

    let mut canonical: BTreeMap<String, YamlValue> = BTreeMap::new();
    let mut seen_sources: BTreeMap<String, String> = BTreeMap::new();
    let mut had_error = false;

    for (raw_key, value) in frontmatter {
        let Some(key_str) = raw_key.as_str() else {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                path,
                None,
                "frontmatter keys must be strings",
            ));
            had_error = true;
            continue;
        };
        let mapped_key = options
            .field_aliases
            .get(key_str)
            .map(String::as_str)
            .unwrap_or(key_str);
        let Some(canon_key) = canonical_field_name(mapped_key) else {
            diagnostics.push(DefinitionDiagnostic::warning(
                fallback_name,
                path,
                Some(key_str),
                format!("unknown frontmatter field `{key_str}` ignored"),
            ));
            continue;
        };
        if let Some(prev) = seen_sources.insert(canon_key.to_string(), key_str.to_string()) {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                path,
                Some(key_str),
                format!("duplicate frontmatter field `{key_str}` conflicts with `{prev}`"),
            ));
            had_error = true;
            continue;
        }
        canonical.insert(canon_key.to_string(), value);
    }

    let name = match extract_optional_string(&canonical, "name") {
        Ok(Some(n)) => n,
        Ok(None) => match fallback_name {
            Some(fallback) if !fallback.trim().is_empty() => fallback.to_string(),
            _ => {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    path,
                    Some("name"),
                    "subagent definition is missing required field `name`",
                ));
                had_error = true;
                String::new()
            }
        },
        Err(msg) => {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                path,
                Some("name"),
                msg,
            ));
            had_error = true;
            fallback_name.unwrap_or_default().to_string()
        }
    };
    let diag_name = (!name.is_empty())
        .then_some(name.as_str())
        .or(fallback_name);

    let mut def = SubagentDefinition::named(name.clone());
    if !body.trim().is_empty() {
        def.prompt = Some(body);
    }

    if let Some(value) = extract_field(
        &canonical,
        "description",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_or_null,
    ) {
        def.description = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "model",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_or_null,
    ) {
        def.model = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "thought_level",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_or_null,
    ) {
        def.thought_level = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "tools",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_list_or_null,
    ) {
        def.tools = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "disallowed_tools",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_list_or_null,
    ) {
        def.disallowed_tools = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "read_only",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_strict_bool,
    ) {
        def.read_only = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "permission_mode",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_or_null,
    ) {
        def.permission_mode = Some(PermissionMode::new(value));
    }
    if let Some(value) = extract_field(
        &canonical,
        "max_turns",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_usize_or_null,
    ) {
        if value == 0 {
            diagnostics.push(DefinitionDiagnostic::error(
                diag_name,
                path,
                Some("max_turns"),
                "frontmatter field `max_turns` must be at least 1",
            ));
            had_error = true;
        } else {
            def.max_turns = Some(value);
        }
    }
    if let Some(value) = extract_field(
        &canonical,
        "timeout_ms",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_u64_or_null,
    ) {
        def.timeout_ms = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "background",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_bool_or_null,
    ) {
        def.background = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "inject_context_files",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_bool_or_null,
    ) {
        def.inject_context_files = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "mcp_servers",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_mcp_servers_or_null,
    ) {
        def.mcp_servers = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "return_budget",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_usize_or_null,
    ) {
        if value == 0 {
            diagnostics.push(DefinitionDiagnostic::error(
                diag_name,
                path,
                Some("return_budget"),
                "frontmatter field `return_budget` must be at least 1",
            ));
            had_error = true;
        } else {
            def.return_budget = Some(value);
        }
    }
    if let Some(value) = extract_field(
        &canonical,
        "enabled",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_strict_bool,
    ) {
        def.enabled = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "color",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_string_or_null,
    ) {
        def.color = Some(value);
    }
    if let Some(value) = extract_field(
        &canonical,
        "exclude_default_components",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_strict_bool,
    ) {
        def.exclude_default_components = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "main_agent",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_strict_bool,
    ) {
        def.main_agent = value;
    }
    if let Some(value) = extract_field(
        &canonical,
        "subagent",
        diag_name,
        path,
        &mut diagnostics,
        &mut had_error,
        parse_strict_bool,
    ) {
        def.subagent = value;
    }
    if let Some(raw_deps) = canonical.get("dependencies") {
        match parse_dependencies(raw_deps, diag_name, path, &mut diagnostics) {
            Ok(Some(deps)) => def.dependencies = deps,
            Ok(None) => {}
            Err(msg) => {
                diagnostics.push(DefinitionDiagnostic::error(
                    diag_name,
                    path,
                    Some("dependencies"),
                    msg,
                ));
                had_error = true;
            }
        }
    }

    if let Err(err) = def.validate() {
        diagnostics.push(DefinitionDiagnostic::error(
            diag_name,
            path,
            None,
            err.message,
        ));
        had_error = true;
    }

    if had_error {
        return ParsedSubagentFile {
            definition: None,
            token_estimate: 0,
            diagnostics,
        };
    }

    let token_estimate = def.prompt.as_deref().map_or(0, estimate_prompt_tokens);
    ParsedSubagentFile {
        definition: Some(def),
        token_estimate,
        diagnostics,
    }
}

fn canonical_field_name(key: &str) -> Option<&'static str> {
    match key {
        "name" => Some("name"),
        "description" => Some("description"),
        "model" => Some("model"),
        "thoughtLevel" | "thought_level" => Some("thought_level"),
        "tools" => Some("tools"),
        "disallowedTools" | "disallowed_tools" => Some("disallowed_tools"),
        "readOnly" | "read_only" => Some("read_only"),
        "permissionMode" | "permission_mode" => Some("permission_mode"),
        "maxTurns" | "max_turns" => Some("max_turns"),
        "timeoutMs" | "timeout_ms" => Some("timeout_ms"),
        "background" => Some("background"),
        "injectContextFiles" | "inject_context_files" => Some("inject_context_files"),
        "mcpServers" | "mcp_servers" => Some("mcp_servers"),
        "returnBudget" | "return_budget" => Some("return_budget"),
        "enabled" => Some("enabled"),
        "color" => Some("color"),
        "excludeDefaultComponents" | "exclude_default_components" => {
            Some("exclude_default_components")
        }
        "mainAgent" | "main_agent" => Some("main_agent"),
        "subagent" => Some("subagent"),
        "dependencies" => Some("dependencies"),
        _ => None,
    }
}

fn extract_field<T, F>(
    canonical: &BTreeMap<String, YamlValue>,
    field: &str,
    def_name: Option<&str>,
    path: Option<&Path>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
    had_error: &mut bool,
    parser: F,
) -> Option<T>
where
    F: FnOnce(&YamlValue, &str) -> Result<Option<T>, String>,
{
    let value = canonical.get(field)?;
    match parser(value, field) {
        Ok(parsed) => parsed,
        Err(msg) => {
            diagnostics.push(DefinitionDiagnostic::error(
                def_name,
                path,
                Some(field),
                msg,
            ));
            *had_error = true;
            None
        }
    }
}

fn extract_optional_string(
    canonical: &BTreeMap<String, YamlValue>,
    field: &str,
) -> Result<Option<String>, String> {
    match canonical.get(field) {
        None => Ok(None),
        Some(value) => parse_string_or_null(value, field),
    }
}

fn parse_string_or_null(value: &YamlValue, field: &str) -> Result<Option<String>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("frontmatter field `{field}` must be a string")),
    }
}

fn parse_strict_bool(value: &YamlValue, field: &str) -> Result<Option<bool>, String> {
    match value {
        YamlValue::Bool(b) => Ok(Some(*b)),
        _ => Err(format!("frontmatter field `{field}` must be a boolean")),
    }
}

fn parse_bool_or_null(value: &YamlValue, field: &str) -> Result<Option<bool>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::Bool(b) => Ok(Some(*b)),
        _ => Err(format!(
            "frontmatter field `{field}` must be a boolean or null"
        )),
    }
}

fn parse_u64_or_null(value: &YamlValue, field: &str) -> Result<Option<u64>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::Number(n) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("frontmatter field `{field}` must be a non-negative integer")),
        _ => Err(format!(
            "frontmatter field `{field}` must be a non-negative integer"
        )),
    }
}

fn parse_usize_or_null(value: &YamlValue, field: &str) -> Result<Option<usize>, String> {
    match parse_u64_or_null(value, field)? {
        None => Ok(None),
        Some(v) => usize::try_from(v)
            .map(Some)
            .map_err(|_| format!("frontmatter field `{field}` is out of range")),
    }
}

fn parse_string_list_or_null(
    value: &YamlValue,
    field: &str,
) -> Result<Option<Vec<String>>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::String(text) => {
            let items: Vec<String> = text
                .split(',')
                .flat_map(str::split_whitespace)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect();
            Ok(Some(items))
        }
        YamlValue::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let YamlValue::String(s) = item else {
                    return Err(format!(
                        "frontmatter field `{field}` must be a string or list of strings"
                    ));
                };
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            Ok(Some(out))
        }
        _ => Err(format!(
            "frontmatter field `{field}` must be a string or list of strings"
        )),
    }
}

fn parse_mcp_servers_or_null(
    value: &YamlValue,
    field: &str,
) -> Result<Option<BTreeMap<String, JsonValue>>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::Mapping(mapping) => {
            let mut servers = BTreeMap::new();
            for (k, v) in mapping {
                let Some(name) = k.as_str() else {
                    return Err(format!("frontmatter field `{field}` keys must be strings"));
                };
                if name.trim().is_empty() {
                    return Err(format!(
                        "frontmatter field `{field}` contains an empty server name"
                    ));
                }
                let json = serde_json::to_value(v).map_err(|err| {
                    format!("frontmatter field `{field}.{name}` is not JSON-compatible: {err}")
                })?;
                servers.insert(name.to_string(), json);
            }
            Ok(Some(servers))
        }
        _ => Err(format!("frontmatter field `{field}` must be a mapping")),
    }
}

fn parse_dependencies(
    value: &YamlValue,
    def_name: Option<&str>,
    path: Option<&Path>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) -> Result<Option<SubagentDependencies>, String> {
    match value {
        YamlValue::Null => Ok(None),
        YamlValue::Mapping(mapping) => {
            let mut deps = SubagentDependencies::default();
            let mut seen = BTreeSet::new();
            for (k, v) in mapping {
                let Some(key) = k.as_str() else {
                    return Err("frontmatter field `dependencies` keys must be strings".to_string());
                };
                let list = match parse_string_list_or_null(v, &format!("dependencies.{key}")) {
                    Ok(Some(items)) => items,
                    Ok(None) => Vec::new(),
                    Err(err) => {
                        if matches!(key, "skills" | "plugins" | "rules" | "agents" | "hooks") {
                            return Err(err);
                        }
                        Vec::new()
                    }
                };
                match key {
                    "skills" => {
                        check_dup_dep(&mut seen, key)?;
                        deps.skills = list;
                    }
                    "plugins" => {
                        check_dup_dep(&mut seen, key)?;
                        deps.plugins = list;
                    }
                    "rules" => {
                        check_dup_dep(&mut seen, key)?;
                        deps.rules = list;
                    }
                    "agents" => {
                        check_dup_dep(&mut seen, key)?;
                        deps.agents = list;
                    }
                    "hooks" => {
                        check_dup_dep(&mut seen, key)?;
                        deps.hooks = list;
                    }
                    other => {
                        diagnostics.push(DefinitionDiagnostic::warning(
                            def_name,
                            path,
                            Some(&format!("dependencies.{other}")),
                            format!("unknown dependencies field `{other}` ignored"),
                        ));
                    }
                }
            }
            Ok(Some(deps))
        }
        _ => Err("frontmatter field `dependencies` must be a mapping".to_string()),
    }
}

fn check_dup_dep(seen: &mut BTreeSet<String>, key: &str) -> Result<(), String> {
    if !seen.insert(key.to_string()) {
        return Err(format!("duplicate dependencies field `{key}`"));
    }
    Ok(())
}

fn split_frontmatter(input: &str) -> Result<(Mapping, String), String> {
    let mut lines = input.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err("subagent definition is empty and missing YAML frontmatter".to_string());
    };
    if strip_line_ending(first) != "---" {
        return Err(
            "subagent definition must start with a `---` YAML frontmatter block".to_string(),
        );
    }

    let frontmatter_start = first.len();
    let mut consumed = frontmatter_start;
    for line in lines {
        let line_start = consumed;
        consumed += line.len();
        let stripped = strip_line_ending(line);
        if stripped == "---" {
            let yaml_source = &input[frontmatter_start..line_start];
            let content_end = line_start + stripped.len();
            let mapping = parse_yaml_mapping(yaml_source)?;
            return Ok((mapping, normalize_body(&input[content_end..])));
        }
    }
    Err("frontmatter is missing a closing `---` delimiter".to_string())
}

fn parse_yaml_mapping(source: &str) -> Result<Mapping, String> {
    if source
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Ok(Mapping::new());
    }
    let value: YamlValue =
        serde_yaml_ng::from_str(source).map_err(|err| format!("malformed frontmatter: {err}"))?;
    match value {
        YamlValue::Null => Ok(Mapping::new()),
        YamlValue::Mapping(mapping) => Ok(mapping),
        _ => Err("malformed frontmatter: expected a YAML mapping".to_string()),
    }
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn normalize_body(raw: &str) -> String {
    let raw = if let Some(rest) = raw.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = raw.strip_prefix('\n') {
        rest
    } else {
        raw
    };
    raw.trim_end().to_string()
}
