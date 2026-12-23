//! Environment variable reference resolution (`${VAR}` only) for MCP server
//! credentials.
//!
//! Only braced `${NAME}` references where `NAME` matches
//! `[A-Za-z_][A-Za-z0-9_]*` are expanded. Bare `$VAR` and malformed/unclosed
//! `${` sequences are left literal. Missing variables fail closed with an error
//! that names the variable but never includes resolved secret values.

use std::collections::BTreeMap;

use crate::config::McpServerConfig;

/// Resolved secret-bearing fields for one [`McpServerConfig`].
///
/// Hosts keep these values in memory only and never persist them back to
/// `mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedServerCredentials {
    pub env: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
}

fn is_var_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_var_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_valid_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_var_start(first) && chars.all(is_var_continue)
}

/// Expand braced `${VAR}` references in `raw` using `lookup`.
///
/// - `${NAME}` with `NAME` matching `[A-Za-z_][A-Za-z0-9_]*` calls `lookup`.
/// - Missing variables return `Err("missing environment variable `{NAME}`")`
///   without echoing resolved values or surrounding secret text.
/// - Bare `$foo`, empty `${}`, invalid names like `${1bad}`, and unclosed
///   `${FOO` sequences are left literal.
pub fn resolve_env_refs(
    raw: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    if !raw.contains("${") {
        return Ok(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(close) = after_open.find('}') else {
            // Unclosed `${`: leave the remainder literal.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let name = &after_open[..close];
        if !is_valid_var_name(name) {
            // Malformed `${...}`: leave literal and advance past the opening `${`.
            out.push_str("${");
            rest = after_open;
            continue;
        }
        let value = lookup(name).ok_or_else(|| format!("missing environment variable `{name}`"))?;
        out.push_str(&value);
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Resolve `${VAR}` references in `config.env` and `config.headers` values
/// without mutating `config`.
pub fn resolve_server_credentials(
    config: &McpServerConfig,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedServerCredentials, String> {
    let mut env = BTreeMap::new();
    for (key, value) in &config.env {
        let resolved =
            resolve_env_refs(value, lookup).map_err(|err| format!("env `{key}`: {err}"))?;
        env.insert(key.clone(), resolved);
    }
    let mut headers = BTreeMap::new();
    for (key, value) in &config.headers {
        let resolved =
            resolve_env_refs(value, lookup).map_err(|err| format!("header `{key}`: {err}"))?;
        headers.insert(key.clone(), resolved);
    }
    Ok(ResolvedServerCredentials { env, headers })
}
