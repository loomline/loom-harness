//! Host-evaluated predicate matching for tool hook points.
//!
//! Evaluating matchers in the host prevents non-matching tool calls from
//! waking isolated Lua or out-of-process RPC extensions and ensures `once`
//! registrations are never consumed by unmatched calls.

use serde::{Deserialize, Serialize};

use super::catalog::HookEvent;
use super::decisions::ToolCallPayload;

/// Closed, host-evaluated predicate filtering tool hook dispatches.
///
/// Glob fields (`tool_name`, `namespace`) support `*` (any sequence of
/// characters) and `?` (any single character). Metadata predicates
/// (`read_only`, `destructive`) fail closed when the dispatched event does not
/// carry tool annotations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookMatcher {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
}

impl HookMatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_tool_name(mut self, pattern: impl Into<String>) -> Self {
        self.tool_name = Some(pattern.into());
        self
    }

    pub fn with_namespace(mut self, pattern: impl Into<String>) -> Self {
        self.namespace = Some(pattern.into());
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = Some(read_only);
        self
    }

    pub fn with_destructive(mut self, destructive: bool) -> Self {
        self.destructive = Some(destructive);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.tool_name.is_none()
            && self.namespace.is_none()
            && self.read_only.is_none()
            && self.destructive.is_none()
    }

    pub fn matches_tool(
        &self,
        tool_name: &str,
        namespace: Option<&str>,
        read_only: Option<bool>,
        destructive: Option<bool>,
    ) -> bool {
        if let Some(pattern) = self.tool_name.as_deref()
            && !glob_match(pattern, tool_name)
        {
            return false;
        }
        if let Some(pattern) = self.namespace.as_deref() {
            let Some(ns) = namespace else {
                return false;
            };
            if !glob_match(pattern, ns) {
                return false;
            }
        }
        if let Some(want) = self.read_only
            && read_only != Some(want)
        {
            return false;
        }
        if let Some(want) = self.destructive
            && destructive != Some(want)
        {
            return false;
        }
        true
    }

    pub fn matches_payload(&self, payload: &ToolCallPayload) -> bool {
        self.matches_tool(
            &payload.tool_name,
            payload.namespace.as_deref(),
            Some(payload.read_only),
            Some(payload.annotations.destructive_hint),
        )
    }

    pub fn matches_event(&self, event: &HookEvent) -> bool {
        match event {
            HookEvent::ToolCallStart { tool_name, .. }
            | HookEvent::ToolProgress { tool_name, .. }
            | HookEvent::ToolCallEnd { tool_name, .. } => {
                self.matches_tool(tool_name, None, None, None)
            }
            _ => true,
        }
    }
}

/// Iterative glob matcher supporting `*` and `?` over Unicode scalar values.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_handles_wildcards_and_unicode() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("fs_*", "fs_read"));
        assert!(glob_match("*_read", "fs_read"));
        assert!(glob_match("fs_?ead", "fs_read"));
        assert!(!glob_match("fs_?ead", "fs_bread"));
        assert!(!glob_match("fs_*", "net_read"));
        assert!(glob_match("a*b*c", "axxxbyyyc"));
        assert!(glob_match("α?γ", "αβγ"));
    }

    #[test]
    fn matcher_fails_closed_when_metadata_absent() {
        let ro = HookMatcher::new().with_read_only(true);
        assert!(ro.matches_tool("read", None, Some(true), Some(false)));
        assert!(!ro.matches_tool("read", None, Some(false), Some(false)));
        assert!(!ro.matches_tool("read", None, None, None));

        let ns = HookMatcher::new().with_namespace("fs*");
        assert!(ns.matches_tool("read", Some("fs_ext"), None, None));
        assert!(!ns.matches_tool("read", Some("net"), None, None));
        assert!(!ns.matches_tool("read", None, None, None));

        let ev = HookEvent::ToolCallStart {
            tool_call_id: "c1".into(),
            tool_name: "fs_read".into(),
            arguments: serde_json::json!({}),
        };
        assert!(HookMatcher::new().with_tool_name("fs_*").matches_event(&ev));
        assert!(!ro.matches_event(&ev));
    }
}
