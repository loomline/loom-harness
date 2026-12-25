//! Validation helpers for skill, prompt, and theme frontmatter fields.

use std::path::Path;

use crate::frontmatter::ParsedFrontmatter;
use crate::model::ResourceSource;
use crate::resources::Theme;

/// Maximum character length permitted for a `SKILL.md` `name` field.
pub const MAX_SKILL_NAME_LEN: usize = 64;

/// Maximum character length permitted for a `SKILL.md` `description` field.
pub const MAX_SKILL_DESCRIPTION_LEN: usize = 1024;

pub(crate) fn required_field(fields: &ParsedFrontmatter, key: &str) -> Result<String, String> {
    match fields.get_str(key)? {
        Some(value) if !value.trim().is_empty() => Ok(value),
        Some(_) => Err(format!("frontmatter field `{key}` must not be empty")),
        None => Err(format!("missing required frontmatter field `{key}`")),
    }
}

pub(crate) fn validate_resource_token_name(kind: &str, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{kind} name must not be empty"));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c == '/' || c == '\\')
    {
        return Err(format!(
            "invalid {kind} name `{name}`: must be a single token without whitespace, `/`, or `\\`"
        ));
    }
    Ok(())
}

/// Validate a skill name per the Agent Skills convention: non-empty, at most
/// 64 characters, `[a-z0-9-]` only, no leading or trailing `-`, and no
/// consecutive `--`.
pub(crate) fn validate_skill_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name must not be empty".to_string());
    }
    if name.chars().count() > MAX_SKILL_NAME_LEN {
        return Err(format!(
            "invalid skill name `{name}`: must be at most {MAX_SKILL_NAME_LEN} characters"
        ));
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err(format!(
            "invalid skill name `{name}`: must not start or end with `-`"
        ));
    }
    if name.contains("--") {
        return Err(format!(
            "invalid skill name `{name}`: must not contain consecutive `--`"
        ));
    }
    if name.contains(':') {
        return Err(format!(
            "invalid skill name `{name}`: must not contain `:` (reserved for `skill:` prefix)"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "invalid skill name `{name}`: only lowercase ASCII letters, digits, and `-` are allowed"
        ));
    }
    Ok(())
}

/// Trim leading/trailing whitespace and collapse consecutive whitespace
/// (including `\n`, `\r`, `\t`, and Unicode whitespace) into a single ASCII
/// space so skill metadata renders strictly on a single line.
pub fn normalize_skill_description(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for part in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// Validate a skill description: free of control characters (other than `\n`,
/// `\r`, `\t`) and Unicode line/paragraph separators (`U+2028`, `U+2029`),
/// non-empty after trimming, and at most 1024 characters after trimming.
pub(crate) fn validate_skill_description(description: &str) -> Result<(), String> {
    for ch in description.chars() {
        if matches!(ch, '\u{2028}' | '\u{2029}')
            || (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        {
            return Err(format!(
                "frontmatter field `description` must not contain control character U+{:04X}",
                u32::from(ch)
            ));
        }
    }
    let trimmed = description.trim();
    if trimmed.is_empty() {
        return Err("frontmatter field `description` must not be empty".to_string());
    }
    if trimmed.chars().count() > MAX_SKILL_DESCRIPTION_LEN {
        return Err(format!(
            "frontmatter field `description` must be at most {MAX_SKILL_DESCRIPTION_LEN} characters"
        ));
    }
    Ok(())
}

/// Parse optional `allowed-tools` metadata from frontmatter. This field is
/// strictly informational metadata and never grants permissions.
pub(crate) fn parse_allowed_tools(
    fields: &ParsedFrontmatter,
) -> Result<Option<Vec<String>>, String> {
    fields.get_string_list("allowed-tools")
}

/// Validates a theme identifier (non-empty, ASCII alphanumeric, `-`, or `_`).
pub fn validate_theme_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("theme name must not be empty".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "invalid theme name `{name}`: allowed characters are ASCII letters, digits, `-`, and `_`"
        ));
    }
    Ok(())
}

pub(crate) fn parse_theme_content(
    path: &Path,
    source: ResourceSource,
    content: &str,
    is_toml: bool,
) -> Result<Theme, String> {
    let value = if is_toml {
        let parsed: toml::Value =
            toml::from_str(content).map_err(|err| format!("failed to parse theme TOML: {err}"))?;
        serde_json::to_value(parsed)
            .map_err(|err| format!("failed to convert theme TOML: {err}"))?
    } else {
        serde_json::from_str::<serde_json::Value>(content)
            .map_err(|err| format!("failed to parse theme JSON: {err}"))?
    };
    let serde_json::Value::Object(map) = &value else {
        return Err("theme must be a JSON/TOML object".to_string());
    };
    if map.is_empty() {
        return Err("theme object must not be empty".to_string());
    }
    let name = match map.get("name") {
        Some(serde_json::Value::String(name)) => name.clone(),
        Some(_) => return Err("theme `name` must be a string".to_string()),
        None => path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
            .ok_or_else(|| "theme file name is not valid UTF-8".to_string())?,
    };
    validate_theme_name(&name)?;
    let description = match map.get("description") {
        Some(serde_json::Value::String(description)) => Some(description.clone()),
        Some(_) => return Err("theme `description` must be a string".to_string()),
        None => None,
    };
    Ok(Theme {
        name,
        description,
        data: value,
        source,
        path: path.to_path_buf(),
        filter_scope: None,
    })
}
