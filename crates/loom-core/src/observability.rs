//! Pure, zero-I/O unified observability contracts and metadata redaction.
//!
//! This module defines the canonical tracing span hierarchy constants,
//! metadata-only [`ObservabilityRecord`] payloads, the object-safe
//! [`ObservabilitySink`] trait, and deterministic secret/lease redaction
//! helpers. Concrete collectors, exporters, and snapshot aggregation live in
//! `loom-runtime`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LoomError;
use crate::hooks::HookAuditRecord;
use crate::middleware::MiddlewareReport;
use crate::permission::ApprovalAuditEvent;

/// Canonical span covering one full input-to-settlement invocation.
pub const SPAN_AGENT_INVOCATION: &str = "agent.invocation";
/// Canonical span covering one loop step / turn inside an invocation.
pub const SPAN_AGENT_STEP: &str = "agent.step";
/// Canonical span covering one logical model call (including retries).
pub const SPAN_MODEL_CALL: &str = "model.call";
/// Canonical span covering one physical provider attempt.
pub const SPAN_MODEL_ATTEMPT: &str = "model.attempt";
/// Canonical span covering one tool call execution.
pub const SPAN_TOOL_CALL: &str = "tool.call";
/// Canonical span covering one middleware layer execution.
pub const SPAN_MIDDLEWARE_CALL: &str = "middleware.call";
/// Canonical span covering one hook dispatch.
pub const SPAN_HOOK_DISPATCH: &str = "hook.dispatch";
/// Canonical span covering one extension ABI/RPC callback.
pub const SPAN_EXTENSION_CALLBACK: &str = "extension.callback";
/// Canonical span covering one child subagent invocation.
pub const SPAN_SUBAGENT_INVOCATION: &str = "subagent.invocation";
/// Canonical span covering one detached background task run.
pub const SPAN_TASK_RUN: &str = "task.run";
/// Canonical span covering one canonical session-log commit.
pub const SPAN_SESSION_COMMIT: &str = "session.commit";

/// Replacement marker emitted whenever a sensitive value is scrubbed.
pub const REDACTED_VALUE: &str = "[REDACTED]";

/// Metadata-only observability event forwarded to an [`ObservabilitySink`].
///
/// Raw secrets, credentials, call leases, and full sensitive payloads must
/// never be exported; sinks and [`ObservabilityRecord::redacted`] scrub
/// sensitive keys and inline credential patterns before persistence or export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ObservabilityRecord {
    HookAudit(HookAuditRecord),
    ApprovalAudit(ApprovalAuditEvent),
    Middleware(MiddlewareReport),
    ContextSummary {
        context_epoch: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch_switch_reason: Option<String>,
        s0_tokens: usize,
        s1_tokens: usize,
        s2_tokens: usize,
        s3_tokens: usize,
        #[serde(default)]
        total_tokens: usize,
        lcp_bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix_lcp_ratio: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_hit_ratio: Option<f64>,
    },
}

impl ObservabilityRecord {
    /// Return a redacted copy of this record suitable for external export.
    pub fn redacted(&self) -> Self {
        match self {
            Self::HookAudit(record) => {
                let mut clean = record.clone();
                clean.reason = clean.reason.map(|reason| redact_text(&reason));
                Self::HookAudit(clean)
            }
            Self::ApprovalAudit(event) => {
                let mut clean = event.clone();
                clean.outcome = clean.outcome.map(|outcome| redact_text(&outcome));
                if let Some(reason) = clean.reason {
                    clean.reason = Some(redact_approval_reason(reason));
                }
                clean.decision = match clean.decision {
                    crate::permission::PermissionDecision::Allow => {
                        crate::permission::PermissionDecision::Allow
                    }
                    crate::permission::PermissionDecision::Ask {
                        reason,
                        approval_mode,
                        execution_scope,
                        execution_scope_label,
                    } => crate::permission::PermissionDecision::Ask {
                        reason: redact_text(&reason),
                        approval_mode,
                        execution_scope,
                        execution_scope_label: execution_scope_label.map(|s| redact_text(&s)),
                    },
                    crate::permission::PermissionDecision::Deny { reason } => {
                        crate::permission::PermissionDecision::Deny {
                            reason: redact_text(&reason),
                        }
                    }
                    crate::permission::PermissionDecision::UserRejected { reason } => {
                        crate::permission::PermissionDecision::UserRejected {
                            reason: redact_text(&reason),
                        }
                    }
                    crate::permission::PermissionDecision::TimedOut { reason } => {
                        crate::permission::PermissionDecision::TimedOut {
                            reason: redact_text(&reason),
                        }
                    }
                };
                clean.scope = clean.scope.map(redact_grant_scope);
                Self::ApprovalAudit(clean)
            }
            Self::Middleware(report) => {
                let mut clean = report.clone();
                clean.error = clean.error.map(redact_error);
                Self::Middleware(clean)
            }
            Self::ContextSummary { .. } => self.clone(),
        }
    }
}

/// Object-safe sink receiving metadata-only [`ObservabilityRecord`] events.
pub trait ObservabilitySink: Send + Sync {
    fn record(&self, record: ObservabilityRecord);
}

/// Returns `true` when `key` names a secret, credential, lease, or auth token
/// that must never be exported raw.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    let normalized = lower.replace('-', "_");
    if matches!(
        normalized.as_str(),
        "token"
            | "secret"
            | "password"
            | "passwd"
            | "authorization"
            | "proxy_authorization"
            | "cookie"
            | "set_cookie"
            | "api_key"
            | "apikey"
            | "x_api_key"
            | "credential"
            | "credentials"
            | "call_lease"
            | "lease"
            | "lease_token"
            | "access_token"
            | "refresh_token"
            | "auth_token"
            | "id_token"
            | "client_secret"
            | "private_key"
            | "bearer"
            | "session_token"
    ) {
        return true;
    }
    normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("api_key")
        || normalized.contains("apikey")
        || normalized.contains("credential")
        || normalized.contains("call_lease")
        || normalized.contains("private_key")
        || normalized.contains("access_token")
        || normalized.contains("refresh_token")
        || normalized.contains("auth_token")
        || normalized.contains("bearer_token")
        || normalized.contains("api_token")
        || normalized.contains("security_token")
        || normalized.contains("github_token")
        || normalized.contains("session_token")
        || normalized.contains("id_token")
        || normalized.contains("cookie")
        || normalized.ends_with("_lease")
}

/// Recursively redact sensitive keys and inline secrets inside a JSON value.
pub fn redact_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, val) in map {
                if is_sensitive_key(key) {
                    out.insert(key.clone(), Value::String(REDACTED_VALUE.to_string()));
                } else {
                    out.insert(key.clone(), redact_json(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        other => other.clone(),
    }
}

/// Scrub inline bearer tokens, API-key prefixes, lease tokens, and
/// `key=value` / `key: value` pairs for sensitive keys without pulling in a
/// regex engine dependency.
pub fn redact_text(input: &str) -> String {
    let mut text = redact_url_userinfo(input);
    text = redact_scheme_prefix(&text, "Bearer ");
    text = redact_scheme_prefix(&text, "Basic ");
    text = redact_token_prefix(&text, "sk-");
    text = redact_token_prefix(&text, "ghp_");
    text = redact_token_prefix(&text, "gho_");
    text = redact_token_prefix(&text, "ghs_");
    text = redact_token_prefix(&text, "glpat-");
    text = redact_token_prefix(&text, "AKIA");
    text = redact_token_prefix(&text, "AIza");
    text = redact_token_prefix(&text, "xoxb-");
    text = redact_token_prefix(&text, "xoxp-");
    text = redact_token_prefix(&text, "xoxs-");
    text = redact_token_prefix(&text, "lease-");
    text = redact_token_prefix(&text, "lease_");
    redact_kv_pairs(&text)
}

/// Scrub `userinfo@` segments inside URLs (`scheme://user:pass@host`) without
/// touching `@` characters that appear after the authority delimiter (`/`, `?`,
/// `#`, whitespace, or punctuation).
fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        let authority_start = idx + 3;
        out.push_str(&rest[..authority_start]);
        let after = &rest[authority_start..];
        let authority_end = after
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | '"' | '\'' | ',' | ';' | ')' | '}' | ']'
                    )
            })
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let Some(at_idx) = authority.rfind('@') {
            let userinfo = &authority[..at_idx];
            if !userinfo.is_empty() && userinfo != REDACTED_VALUE {
                out.push_str(REDACTED_VALUE);
                out.push_str(&authority[at_idx..]);
            } else {
                out.push_str(authority);
            }
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

fn is_secret_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '+' | '=' | ':')
}

fn is_token_boundary(ch: Option<char>) -> bool {
    ch.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let pat = needle.as_bytes();
    if pat.is_empty() || pat.len() > hay.len() {
        return None;
    }
    hay.windows(pat.len())
        .position(|window| window.eq_ignore_ascii_case(pat))
}

fn redact_scheme_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_ascii_ignore_case(rest, prefix) {
        let before = rest[..idx].chars().next_back();
        if !is_token_boundary(before) {
            out.push_str(&rest[..idx + prefix.len()]);
            rest = &rest[idx + prefix.len()..];
            continue;
        }
        out.push_str(&rest[..idx + prefix.len()]);
        let after = &rest[idx + prefix.len()..];
        let val_end = after
            .find(|c: char| !is_secret_char(c))
            .unwrap_or(after.len());
        if val_end > 0 {
            out.push_str(REDACTED_VALUE);
            rest = &after[val_end..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_token_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        let before = rest[..idx].chars().next_back();
        if !is_token_boundary(before) {
            out.push_str(&rest[..idx + prefix.len()]);
            rest = &rest[idx + prefix.len()..];
            continue;
        }
        let after = &rest[idx + prefix.len()..];
        let val_end = after
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .unwrap_or(after.len());
        if val_end >= 6 {
            out.push_str(&rest[..idx]);
            out.push_str(REDACTED_VALUE);
            rest = &after[val_end..];
        } else {
            out.push_str(&rest[..idx + prefix.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_kv_pairs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            let start = i;
            while i < bytes.len() {
                let c = bytes[i] as char;
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    i += 1;
                } else {
                    break;
                }
            }
            let key = &input[start..i];
            if is_sensitive_key(key) {
                let mut sep = i;
                // Optional closing quote (plain or backslash-escaped) around JSON key before ':'
                if sep + 1 < bytes.len()
                    && bytes[sep] == b'\\'
                    && (bytes[sep + 1] == b'"' || bytes[sep + 1] == b'\'')
                {
                    sep += 2;
                } else if sep < bytes.len() && (bytes[sep] == b'"' || bytes[sep] == b'\'') {
                    sep += 1;
                }
                while sep < bytes.len() && bytes[sep] == b' ' {
                    sep += 1;
                }
                if sep < bytes.len() && (bytes[sep] == b'=' || bytes[sep] == b':') {
                    sep += 1;
                    while sep < bytes.len() && bytes[sep] == b' ' {
                        sep += 1;
                    }
                    let escaped_quote = sep + 1 < bytes.len()
                        && bytes[sep] == b'\\'
                        && (bytes[sep + 1] == b'"' || bytes[sep + 1] == b'\'');
                    let plain_quote = !escaped_quote
                        && sep < bytes.len()
                        && (bytes[sep] == b'"' || bytes[sep] == b'\'');
                    if escaped_quote {
                        let quote = bytes[sep + 1];
                        out.push_str(&input[start..sep + 2]);
                        let mut pos = sep + 2;
                        let mut close = None;
                        while pos < bytes.len() {
                            if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
                                if bytes[pos + 1] == quote {
                                    close = Some((pos, 2));
                                    break;
                                }
                                pos += 2;
                                continue;
                            }
                            if bytes[pos] == quote {
                                close = Some((pos, 1));
                                break;
                            }
                            pos += 1;
                        }
                        out.push_str(REDACTED_VALUE);
                        if let Some((end, len)) = close {
                            out.push_str(&input[end..end + len]);
                            i = end + len;
                        } else {
                            i = input.len();
                        }
                        continue;
                    }
                    out.push_str(&input[start..sep]);
                    if plain_quote {
                        let quote = bytes[sep];
                        out.push(quote as char);
                        let mut pos = sep + 1;
                        let mut close = None;
                        while pos < bytes.len() {
                            if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
                                pos += 2;
                                continue;
                            }
                            if bytes[pos] == quote {
                                close = Some(pos);
                                break;
                            }
                            pos += 1;
                        }
                        out.push_str(REDACTED_VALUE);
                        if let Some(end) = close {
                            out.push(quote as char);
                            i = end + 1;
                        } else {
                            i = input.len();
                        }
                        continue;
                    }
                    let val_end = input[sep..]
                        .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | '}'))
                        .map(|off| sep + off)
                        .unwrap_or(input.len());
                    if val_end > sep {
                        out.push_str(REDACTED_VALUE);
                        i = val_end;
                        continue;
                    }
                }
            }
            out.push_str(key);
        } else {
            let next_char = input[i..].chars().next().unwrap();
            out.push(next_char);
            i += next_char.len_utf8();
        }
    }
    out
}

fn redact_approval_reason(
    reason: crate::permission::ApprovalReason,
) -> crate::permission::ApprovalReason {
    use crate::permission::ApprovalReason;
    match reason {
        ApprovalReason::DangerousCommand { detail } => ApprovalReason::DangerousCommand {
            detail: redact_text(&detail),
        },
        ApprovalReason::PolicyRule { rule_id, source } => ApprovalReason::PolicyRule {
            rule_id,
            source: redact_text(&source),
        },
        ApprovalReason::PolicyMessage { detail } => ApprovalReason::PolicyMessage {
            detail: redact_text(&detail),
        },
        ApprovalReason::HookAsk { source } => ApprovalReason::HookAsk {
            source: redact_text(&source),
        },
        other => other,
    }
}

fn redact_grant_scope(scope: crate::permission::GrantScope) -> crate::permission::GrantScope {
    use crate::permission::GrantScope;
    match scope {
        GrantScope::Session { key } => GrantScope::Session {
            key: redact_text(&key),
        },
        GrantScope::RuleAmendment { rule } => GrantScope::RuleAmendment {
            rule: redact_text(&rule),
        },
        GrantScope::Persistent { rule, destination } => GrantScope::Persistent {
            rule: redact_text(&rule),
            destination,
        },
        GrantScope::Deny { rule } => GrantScope::Deny {
            rule: rule.map(|r| redact_text(&r)),
        },
        GrantScope::Once => GrantScope::Once,
    }
}

fn redact_error(mut error: LoomError) -> LoomError {
    error.message = redact_text(&error.message);
    error.details = error.details.as_ref().map(redact_json);
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{ExecutionFrame, ExecutionRef};
    use crate::hooks::HookPoint;
    use crate::permission::{ApprovalReason, DecisionSource, PermissionDecision};
    use serde_json::json;

    #[test]
    fn canonical_span_constants_match_contract() {
        assert_eq!(SPAN_AGENT_INVOCATION, "agent.invocation");
        assert_eq!(SPAN_AGENT_STEP, "agent.step");
        assert_eq!(SPAN_MODEL_CALL, "model.call");
        assert_eq!(SPAN_MODEL_ATTEMPT, "model.attempt");
        assert_eq!(SPAN_TOOL_CALL, "tool.call");
        assert_eq!(SPAN_MIDDLEWARE_CALL, "middleware.call");
        assert_eq!(SPAN_HOOK_DISPATCH, "hook.dispatch");
        assert_eq!(SPAN_EXTENSION_CALLBACK, "extension.callback");
        assert_eq!(SPAN_SUBAGENT_INVOCATION, "subagent.invocation");
        assert_eq!(SPAN_TASK_RUN, "task.run");
        assert_eq!(SPAN_SESSION_COMMIT, "session.commit");
    }

    #[test]
    fn sensitive_keys_and_inline_secrets_are_redacted() {
        assert!(is_sensitive_key("api_key"));
        assert!(is_sensitive_key("X-API-Key"));
        assert!(is_sensitive_key("call_lease"));
        assert!(is_sensitive_key("Authorization"));
        assert!(is_sensitive_key("client_secret"));
        assert!(!is_sensitive_key("argument_digest"));
        assert!(!is_sensitive_key("s0_tokens"));

        let text = "auth failed: Bearer eyJhbGciOiJIUzI1NiJ9 api_key=supersecret123 sk-1234567890abcdef call_lease=\"lease-opaque-xyz\"";
        let clean = redact_text(text);
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"), "{clean}");
        assert!(!clean.contains("supersecret123"), "{clean}");
        assert!(!clean.contains("sk-1234567890abcdef"), "{clean}");
        assert!(!clean.contains("lease-opaque-xyz"), "{clean}");
        assert!(clean.contains(REDACTED_VALUE), "{clean}");

        let json_val = json!({
            "api_key": "raw-secret",
            "call_lease": "lease-123",
            "nested": { "password": "pw", "safe": "ok" }
        });
        let redacted = redact_json(&json_val);
        assert_eq!(redacted["api_key"], REDACTED_VALUE);
        assert_eq!(redacted["call_lease"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["password"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["safe"], "ok");
    }

    #[test]
    fn observability_record_redaction_preserves_metadata() {
        let audit = ObservabilityRecord::ApprovalAudit(ApprovalAuditEvent {
            execution: ExecutionRef::new("sess-1", "runtime", "inv-1"),
            frame: ExecutionFrame::Invocation,
            tool_name: "fetch".into(),
            origin: None,
            argument_digest: "sha256:abc123".into(),
            reason: Some(ApprovalReason::DangerousCommand {
                detail: "curl -H 'Authorization: Bearer tok_secret_99999'".into(),
            }),
            decision: PermissionDecision::deny("bad api_key=verysecret"),
            decision_source: DecisionSource::Policy,
            scope: None,
            expires_at_ms: None,
            outcome: Some("denied call_lease=secretlease1".into()),
        });
        let redacted = audit.redacted();
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(serialized.contains("sha256:abc123"));
        assert!(!serialized.contains("tok_secret_99999"));
        assert!(!serialized.contains("verysecret"));
        assert!(!serialized.contains("secretlease1"));

        let hook_rec = ObservabilityRecord::HookAudit(HookAuditRecord {
            sequence: 7,
            point: HookPoint::ToolBefore,
            dispatch_kind: Some(crate::hooks::HookDispatchKind::Gate),
            event: None,
            registration: "guard".into(),
            decision: "deny".into(),
            reason: Some("secret=topsecret".into()),
            content_hash: Some("sha256:def456".into()),
        });
        let hook_json = serde_json::to_string(&hook_rec.redacted()).unwrap();
        assert!(hook_json.contains("sha256:def456"));
        assert!(!hook_json.contains("topsecret"));
    }
}
