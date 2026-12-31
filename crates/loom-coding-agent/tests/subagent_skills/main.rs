#[path = "../subagent_support/mod.rs"]
mod subagent_support;

mod core;
mod hardening;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use loom_coding_agent::config::{Config, SubagentDefinitionConfig};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{ContentBlock, Message, ModelProvider, Role};
use loom_session::SessionStore;
use loom_subagent::{ChildRunSpec, SubagentDefinition, SubagentDependencies};
use serde_json::json;
use tempfile::tempdir;

pub(crate) use subagent_support::{
    RoutingProvider, add_model, child_metadata, child_session_id, load_entries, run, test_config,
    tool_names, tool_result_text, user_texts, workspace,
};

pub(crate) fn write_skill(
    dir: &Path,
    name: &str,
    description: &str,
    extra_frontmatter: &str,
    body: &str,
) {
    let skill_dir = dir.join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    let mut fm = format!("---\nname: {name}\ndescription: {description}\n");
    if !extra_frontmatter.is_empty() {
        fm.push_str(extra_frontmatter);
        if !extra_frontmatter.ends_with('\n') {
            fm.push('\n');
        }
    }
    fm.push_str("---\n");
    fm.push_str(body);
    std::fs::write(skill_dir.join("SKILL.md"), fm).unwrap();
}

pub(crate) fn git(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub(crate) fn git_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test User"]);
    std::fs::write(repo.join("README.txt"), "seed").unwrap();
    git(&repo, &["add", "README.txt"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    (dir, repo)
}

pub(crate) fn extract_tool_results(messages: &[Message], tool_name: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for message in messages.iter().filter(|m| m.role == Role::Tool) {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name: name,
                content,
                is_error,
                ..
            } = block
                && name.as_deref() == Some(tool_name)
            {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push((text, *is_error));
            }
        }
    }
    out
}

pub(crate) fn child_tool_results(
    store: &Arc<dyn SessionStore>,
    child_id: &str,
    tool_name: &str,
) -> Vec<(String, bool)> {
    let projected = store.load(child_id).unwrap().project().unwrap();
    extract_tool_results(&projected, tool_name)
}

pub(crate) fn session_tool_results(
    session: &CodingSession,
    tool_name: &str,
) -> Vec<(String, bool)> {
    let projected = session.project().unwrap();
    extract_tool_results(&projected, tool_name)
}

pub(crate) fn make_session(
    ws: &Path,
    config_dir: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
) -> CodingSession {
    CodingSession::builder(ws)
        .config(config)
        .provider(provider)
        .options(
            SessionOptions::new()
                .with_config_dir(config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap()
}

pub(crate) fn resume_spec(
    child_id: &str,
    prompt: &str,
    definition: SubagentDefinition,
) -> ChildRunSpec {
    ChildRunSpec {
        child_session_id: child_id.to_string(),
        prompt: prompt.to_string(),
        definition,
        depth: 1,
        max_turns: 4,
        timeout_ms: None,
        context_manifest: None,
        extra_content: Vec::new(),
    }
}

pub(crate) fn add_worker(config: &mut Config, name: &str, model: &str) {
    add_dep_worker(config, name, model, Vec::new());
}

pub(crate) fn add_dep_worker(config: &mut Config, name: &str, model: &str, skills: Vec<String>) {
    add_model(config, model);
    config.subagents.insert(
        name.to_string(),
        SubagentDefinitionConfig {
            description: format!("{name} subagent"),
            model: Some(model.to_string()),
            dependencies: SubagentDependencies {
                skills,
                ..Default::default()
            },
            ..SubagentDefinitionConfig::default()
        },
    );
}

pub(crate) fn delegate_call(
    id: &'static str,
    subagent: &str,
    prompt: &str,
    worktree: bool,
) -> (&'static str, &'static str, serde_json::Value) {
    let args = if worktree {
        json!({"subagent": subagent, "prompt": prompt, "worktree": true})
    } else {
        json!({"subagent": subagent, "prompt": prompt})
    };
    (id, "delegate", args)
}
