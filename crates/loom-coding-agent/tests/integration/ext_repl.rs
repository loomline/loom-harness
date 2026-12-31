use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use loom_app_server::{ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest};
use loom_coding_agent::config::{Config, ModelOverride, PackagesSettings};
use loom_coding_agent::repl::{CommandAction, handle_command, run_repl_with_lines_mode};
use loom_coding_agent::session::CodingSession;
use loom_core::{ErrorKind, LoomError, Message, ModelEvent};
use loom_packages::{InstallOptions, PackageConfig, PackageManager, PackageScope};
use loom_testing::ScriptedProvider;
use loom_ui_contract::{ExtensionUiAction, ExtensionUiResponse, UiDocument, UiNode};
use serde_json::json;
use tempfile::tempdir;

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).into_owned()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn toml_list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

fn write_package_source(
    dir: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    skills: &[&str],
    main_lua: &str,
) {
    let mut manifest = format!("name = \"{name}\"\nversion = \"{version}\"\n");
    if !requires.is_empty() {
        manifest.push_str(&format!("requires = {}\n", toml_list(requires)));
    }
    if !skills.is_empty() {
        manifest.push_str(&format!("skills = {}\n", toml_list(skills)));
    }
    write_file(&dir.join("manifest.toml"), &manifest);
    write_file(&dir.join("main.lua"), main_lua);
}

fn test_config(trust_project: bool, registry: Option<String>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project,
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config.packages = PackagesSettings { registry };
    config
}

fn session_with(
    workspace: &Path,
    config: Config,
    responses: Vec<Vec<ModelEvent>>,
) -> (CodingSession, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(responses));
    let session = CodingSession::builder(workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    (session, provider)
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

async fn run_repl(session: CodingSession, inputs: &[&str]) -> String {
    let out = SharedBuf::new();
    let lines: Vec<String> = inputs.iter().map(|line| (*line).to_string()).collect();
    run_repl_with_lines_mode(session, stream::iter(lines), out.clone(), false)
        .await
        .unwrap();
    out.contents()
}

fn project_manager(workspace: &Path) -> PackageManager {
    let layout = loom_layout::WorkspaceLayout::new(workspace, ".loom")
        .with_config_dir(workspace.join("config"));
    let config = PackageConfig::from_layout(&layout)
        .unwrap()
        .with_project_trusted(true);
    PackageManager::new(config)
}

#[tokio::test]
async fn repl_ext_installs_lists_runs_bundled_skill_and_removes() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/repl-pkg");
    write_package_source(
        &source,
        "repl-pkg",
        "1.0.0",
        &[],
        &["skills/repl-skill.md"],
        "",
    );
    write_file(
        &source.join("skills/repl-skill.md"),
        "---\nname: repl-skill\ndescription: Repl skill\n---\nREPL skill body.\n",
    );

    let (session, provider) = session_with(
        &workspace,
        test_config(true, None),
        vec![text_response("after-skill")],
    );
    let install = format!("/ext install local:{} --project", source.display());
    let output = run_repl(
        session,
        &[
            install.as_str(),
            "/ext list --project",
            "/repl-skill",
            "/ext remove repl-pkg --project",
            "/ext list --project",
            "/quit",
        ],
    )
    .await;
    assert!(
        output.contains("installed repl-pkg 1.0.0 (project) at"),
        "{output}"
    );
    assert!(
        output.contains("project repl-pkg 1.0.0 capabilities=none path="),
        "{output}"
    );
    assert!(
        output.contains("after-skill"),
        "bundled skill must be runnable right after install: {output}"
    );
    assert_eq!(provider.requests().len(), 1);
    let request_text = format!("{:?}", provider.requests()[0].messages);
    assert!(
        request_text.contains("REPL skill body."),
        "skill body should be sent to the model: {request_text}"
    );
    assert!(output.contains("removed repl-pkg (project)"), "{output}");
    assert!(output.contains("no packages installed"), "{output}");
    assert!(!workspace.join(".loom/packages/repl-pkg").exists());
}

#[tokio::test]
async fn repl_ext_consent_decline_and_accept_on_install() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let v1 = dir.path().join("source/consent-v1");
    write_package_source(&v1, "consent-pkg", "1.0.0", &["tool:register"], &[], "");
    let v2 = dir.path().join("source/consent-v2");
    write_package_source(
        &v2,
        "consent-pkg",
        "1.1.0",
        &["tool:register", "session:write"],
        &[],
        "",
    );
    let v1_arg = format!("/ext install local:{} --project", v1.display());
    let v2_arg = format!("/ext install local:{} --project", v2.display());

    let (session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    let output = run_repl(
        session,
        &[
            v1_arg.as_str(),
            v2_arg.as_str(),
            "n",
            v2_arg.as_str(),
            "yes",
            "/ext list --project",
            "/quit",
        ],
    )
    .await;

    assert!(
        output.contains("installed consent-pkg 1.0.0 (project) at"),
        "{output}"
    );
    assert!(
        output.contains("new capabilities require consent: session:write"),
        "{output}"
    );
    assert!(
        output.contains("aborted: capability consent declined; nothing changed"),
        "{output}"
    );
    assert!(
        output.contains("installed consent-pkg 1.1.0 (project) at"),
        "{output}"
    );
    assert!(
        output.contains("session:write") && output.contains("tool:register"),
        "{output}"
    );
    let lock = fs::read_to_string(workspace.join(".loom/packages.lock")).unwrap();
    assert!(lock.contains("\"1.1.0\""), "{lock}");
    assert!(lock.contains("session:write"), "{lock}");
    let installed = workspace.join(".loom/packages/consent-pkg");
    assert!(installed.join("1.1.0").is_dir());
    assert!(
        installed.join("1.0.0").is_dir(),
        "previous generation is retained for rollback"
    );
}

#[tokio::test]
async fn direct_ext_command_fails_closed_on_added_capabilities() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/direct-pkg");
    write_package_source(&source, "direct-pkg", "1.0.0", &["tool:register"], &[], "");
    project_manager(&workspace)
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    // Publish a new version that adds a capability and update from the same
    // locked local source directory.
    write_package_source(
        &source,
        "direct-pkg",
        "1.1.0",
        &["tool:register", "command:register"],
        &[],
        "",
    );
    let (mut session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    let error = handle_command(&mut session, "/ext update direct-pkg --project")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(
        error
            .message
            .contains("new capabilities require consent: command:register"),
        "{error}"
    );
    let installed = workspace.join(".loom/packages/direct-pkg");
    assert!(installed.join("1.0.0").is_dir());
    assert!(!installed.join("1.1.0").exists());
    let lock = fs::read_to_string(workspace.join(".loom/packages.lock")).unwrap();
    assert!(lock.contains("\"1.0.0\""), "{lock}");
    assert!(!lock.contains("command:register"), "{lock}");

    let output = handle_command(&mut session, "/ext").await.unwrap();
    match output {
        CommandAction::Output(text) => {
            assert!(text.contains("/ext install"), "{text}");
            assert!(text.contains("/ext update"), "{text}");
        }
        other => panic!("expected usage output, got {other:?}"),
    }
    let error = handle_command(&mut session, "/ext bogus")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn repl_ext_search_install_update_remove_with_local_registry() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let v1 = dir.path().join("source/reg-v1");
    write_package_source(&v1, "regpkg", "1.0.0", &["tool:register"], &[], "");
    let v2 = dir.path().join("source/reg-v2");
    write_package_source(&v2, "regpkg", "1.1.0", &["tool:register"], &[], "");
    let index_path = dir.path().join("index.json");
    let index = json!({
        "packages": [{
            "name": "regpkg",
            "description": "Registry package",
            "versions": [
                {"version": "1.0.0", "source": format!("local:{}", v1.display()), "description": "first"},
                {"version": "1.1.0", "source": format!("local:{}", v2.display())}
            ]
        }]
    });
    write_file(&index_path, &index.to_string());
    let registry = format!("file://{}", index_path.display());

    let (session, _provider) = session_with(&workspace, test_config(true, Some(registry)), vec![]);
    let output = run_repl(
        session,
        &[
            "/ext search regpkg --project",
            "/ext search absent --project",
            "/ext install regpkg@1.0.0 --project",
            "/ext list --project",
            "/ext update --project",
            "/ext list --project",
            "/ext remove regpkg --project",
            "/ext list --project",
            "/quit",
        ],
    )
    .await;
    assert!(
        output.contains("regpkg (1.0.0, 1.1.0) - Registry package"),
        "{output}"
    );
    assert!(output.contains("no packages match `absent`"), "{output}");
    assert!(
        output.contains("installed regpkg 1.0.0 (project) at"),
        "{output}"
    );
    assert!(
        output.contains("updated regpkg 1.1.0 (project) at"),
        "{output}"
    );
    assert!(output.contains("removed regpkg (project)"), "{output}");
    assert!(output.contains("project regpkg 1.1.0"), "{output}");
    assert!(!workspace.join(".loom/packages/regpkg").exists());
}

#[tokio::test]
async fn project_scope_requires_trust_in_repl_commands() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let (mut session, _provider) = session_with(&workspace, test_config(false, None), vec![]);

    for line in [
        "/ext list --project",
        "/ext search anything --project",
        "/ext install local:/tmp/whatever --project",
        "/ext remove somebody --project",
        "/ext update --project",
    ] {
        let error = handle_command(&mut session, line).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission, "{line}: {error}");
        assert!(error.message.contains("trusted project"), "{line}: {error}");
    }
}

#[tokio::test]
async fn repl_ext_authoring_inspect_link_unlink_and_rollback() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let scaffold = dir.path().join("scaffold/repl-dev");
    let scaffold_arg = scaffold.display().to_string();

    let (session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    let create = format!("/ext create repl-dev --dir {scaffold_arg}");
    let test = format!("/ext test {scaffold_arg}");
    let inspect = format!("/ext inspect {scaffold_arg}");
    let link = format!("/ext link {scaffold_arg} --developer-mode --project");
    let output = run_repl(
        session,
        &[
            create.as_str(),
            test.as_str(),
            inspect.as_str(),
            link.as_str(),
            "/ext list --project",
            "/ext inspect repl-dev --project",
            "/ext rollback repl-dev --project",
            "/ext unlink repl-dev --project",
            "/ext list --project",
            "/quit",
        ],
    )
    .await;
    assert!(
        output.contains(&format!("created repl-dev at {}", scaffold.display())),
        "{output}"
    );
    assert!(output.contains("valid package repl-dev 0.1.0"), "{output}");
    assert!(output.contains("package: repl-dev 0.1.0"), "{output}");
    assert!(
        output.contains("linked repl-dev 0.1.0 (project) from"),
        "{output}"
    );
    assert!(
        output.contains("project repl-dev 0.1.0 capabilities=none path="),
        "{output}"
    );
    assert!(output.contains("linked: true"), "{output}");
    assert!(output.contains("unlinked repl-dev (project)"), "{output}");
    assert!(output.contains("no packages installed"), "{output}");
    assert!(scaffold.join("manifest.toml").is_file());

    // Install, update, and rollback through slash commands on one session.
    let source = dir.path().join("source/rollpkg");
    write_package_source(&source, "rollpkg", "1.0.0", &[], &[], "-- v1\n");
    let (mut session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    let install = format!("/ext install local:{} --project", source.display());
    let CommandAction::Output(text) = handle_command(&mut session, &install).await.unwrap() else {
        panic!("expected install output");
    };
    assert!(text.contains("installed rollpkg 1.0.0 (project)"), "{text}");
    write_package_source(&source, "rollpkg", "1.1.0", &[], &[], "-- v2\n");
    let CommandAction::Output(text) = handle_command(&mut session, "/ext update rollpkg --project")
        .await
        .unwrap()
    else {
        panic!("expected update output");
    };
    assert!(text.contains("updated rollpkg 1.1.0 (project)"), "{text}");
    let CommandAction::Output(text) =
        handle_command(&mut session, "/ext rollback rollpkg --project")
            .await
            .unwrap()
    else {
        panic!("expected rollback output");
    };
    assert!(
        text.contains("rolled back rollpkg to 1.0.0 (project) at"),
        "{text}"
    );
    let lock = fs::read_to_string(workspace.join(".loom/packages.lock")).unwrap();
    assert!(lock.contains("\"1.0.0\""), "{lock}");
}

struct ScriptedExtUiBroker {
    responses: Mutex<VecDeque<ExtensionUiResponse>>,
    shown: Mutex<Vec<ExtensionUiRequest>>,
}

impl ScriptedExtUiBroker {
    fn new(responses: Vec<ExtensionUiResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            shown: Mutex::new(Vec::new()),
        }
    }

    fn shown_requests(&self) -> Vec<ExtensionUiRequest> {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl ExtensionUiBroker for ScriptedExtUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("ext-ui-req-{}", shown.len() + 1);
        let handle = ExtensionUiHandle {
            request_id: id,
            session_id: request.session_id.clone(),
            extension: request.extension.clone(),
            generation: request.generation,
        };
        shown.push(request);
        Ok(handle)
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| LoomError::config("no scripted UI response remaining"))
    }
}

fn confirm_response(action: ExtensionUiAction, approve: Option<bool>) -> ExtensionUiResponse {
    let mut values = BTreeMap::new();
    if let Some(value) = approve {
        values.insert("approve".to_string(), json!(value));
    }
    ExtensionUiResponse {
        action,
        values,
        action_id: None,
    }
}

#[tokio::test]
async fn ext_command_prompts_ui_broker_and_retries_on_approval() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/ui-approve-pkg");
    write_package_source(
        &source,
        "ui-approve-pkg",
        "1.0.0",
        &["tool:register"],
        &[],
        "",
    );
    project_manager(&workspace)
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package_source(
        &source,
        "ui-approve-pkg",
        "1.1.0",
        &["tool:register", "command:register", "session:write"],
        &[],
        "",
    );

    let broker = Arc::new(ScriptedExtUiBroker::new(vec![confirm_response(
        ExtensionUiAction::Submitted,
        Some(true),
    )]));
    let (mut session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    session.set_extension_ui_broker(Some(broker.clone()));

    let outcome = handle_command(&mut session, "/ext update ui-approve-pkg --project")
        .await
        .unwrap();
    match outcome {
        CommandAction::Output(text) => {
            assert!(
                text.contains("updated ui-approve-pkg 1.1.0 (project)"),
                "{text}"
            );
        }
        other => panic!("expected Output, got {other:?}"),
    }

    let shown = broker.shown_requests();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].extension, "loom.ext");
    assert_eq!(shown[0].session_id, session.session_id());
    let listed: Vec<String> = shown[0]
        .document
        .body
        .iter()
        .find_map(|node| match node {
            UiNode::List { items } => Some(items.iter().map(|i| i.label.clone()).collect()),
            _ => None,
        })
        .expect("consent prompt should list added capabilities");
    assert_eq!(listed, vec!["command:register", "session:write"]);
    assert!(shown[0].document.body.iter().any(|node| matches!(
        node,
        UiNode::Confirm {
            id,
            default: Some(false),
            ..
        } if id == "approve"
    )));

    let installed = workspace.join(".loom/packages/ui-approve-pkg");
    assert!(installed.join("1.1.0").is_dir());
    let lock = fs::read_to_string(workspace.join(".loom/packages.lock")).unwrap();
    assert!(lock.contains("\"1.1.0\""), "{lock}");
    assert!(lock.contains("command:register"), "{lock}");
    assert!(lock.contains("session:write"), "{lock}");
}

#[tokio::test]
async fn ext_command_ui_broker_decline_and_cancel_fail_closed_without_mutation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/ui-deny-pkg");
    write_package_source(&source, "ui-deny-pkg", "1.0.0", &["tool:register"], &[], "");
    project_manager(&workspace)
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package_source(
        &source,
        "ui-deny-pkg",
        "1.1.0",
        &["tool:register", "command:register"],
        &[],
        "",
    );

    let broker = Arc::new(ScriptedExtUiBroker::new(vec![
        confirm_response(ExtensionUiAction::Submitted, Some(false)),
        confirm_response(ExtensionUiAction::Cancelled, None),
        confirm_response(ExtensionUiAction::Submitted, None),
    ]));
    let (mut session, _provider) = session_with(&workspace, test_config(true, None), vec![]);
    session.set_extension_ui_broker(Some(broker.clone()));

    for case in ["decline", "cancel", "missing-confirm-value"] {
        let error = handle_command(&mut session, "/ext update ui-deny-pkg --project")
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission, "{case}: {error}");
        assert!(
            error.message.contains("command:register"),
            "{case}: {error}"
        );
    }

    assert_eq!(broker.shown_requests().len(), 3);
    let installed = workspace.join(".loom/packages/ui-deny-pkg");
    assert!(installed.join("1.0.0").is_dir());
    assert!(!installed.join("1.1.0").exists());
    let lock = fs::read_to_string(workspace.join(".loom/packages.lock")).unwrap();
    assert!(lock.contains("\"1.0.0\""), "{lock}");
    assert!(!lock.contains("command:register"), "{lock}");
}
