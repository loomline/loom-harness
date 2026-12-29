use super::*;
use loom_protocol::ui::UiListItem;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

struct Harness {
    broker: ReplUiBroker,
    rx: mpsc::UnboundedReceiver<UiCommand>,
    pump: ReplUiPump,
    out: Rc<RefCell<String>>,
}

impl Harness {
    fn new() -> Self {
        let (broker, rx) = channel();
        let pump = ReplUiPump::new(broker.clone());
        Self {
            broker,
            rx,
            pump,
            out: Rc::new(RefCell::new(String::new())),
        }
    }

    fn output(&self) -> String {
        self.out.borrow().clone()
    }

    fn drain(&mut self) {
        let out = Rc::clone(&self.out);
        let write = move |text: &str| out.borrow_mut().push_str(text);
        while let Ok(command) = self.rx.try_recv() {
            self.pump.handle_command(command, &write);
        }
    }

    fn line(&mut self, line: &str) {
        self.drain();
        let out = Rc::clone(&self.out);
        let write = move |text: &str| out.borrow_mut().push_str(text);
        self.pump.handle_line(line, &write);
    }

    fn eof(&mut self) {
        self.drain();
        let out = Rc::clone(&self.out);
        let write = move |text: &str| out.borrow_mut().push_str(text);
        self.pump.handle_eof(&write);
    }

    async fn show(&mut self, document: UiDocument) -> HostHandle {
        let handle = self
            .broker
            .show(request("s-1", "ext", document))
            .await
            .unwrap();
        self.drain();
        handle
    }

    async fn update(&mut self, handle: &HostHandle, document: UiDocument) {
        self.broker.update(handle, document).await.unwrap();
        self.drain();
    }
}

fn request(session_id: &str, extension: &str, document: UiDocument) -> HostRequest {
    HostRequest {
        session_id: session_id.to_string(),
        extension: extension.to_string(),
        generation: 1,
        document,
    }
}

fn doc(title: &str, body: Vec<UiNode>) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body,
        actions: Vec::new(),
    }
}

fn confirm(id: &str, label: &str, default: Option<bool>) -> UiNode {
    UiNode::Confirm {
        id: id.to_string(),
        label: label.to_string(),
        default,
    }
}

fn select(id: &str, label: &str, options: &[&str], default: Option<&str>) -> UiNode {
    UiNode::Select {
        id: id.to_string(),
        label: label.to_string(),
        options: options.iter().map(|option| option.to_string()).collect(),
        default: default.map(|default| default.to_string()),
    }
}

fn input(id: &str, label: &str, default: Option<&str>) -> UiNode {
    UiNode::Input {
        id: id.to_string(),
        label: label.to_string(),
        placeholder: None,
        default: default.map(|default| default.to_string()),
        secret: false,
        multiline: false,
    }
}

async fn wait(harness: &Harness, handle: &HostHandle) -> Result<ExtensionUiResponse, LoomError> {
    tokio::time::timeout(Duration::from_secs(1), harness.broker.wait(handle))
        .await
        .expect("wait must not hang")
}

fn submitted_value(response: &ExtensionUiResponse, key: &str) -> JsonValue {
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    response.values.get(key).cloned().unwrap_or(JsonValue::Null)
}

#[tokio::test]
async fn confirm_defaults_and_answers() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Confirm", vec![confirm("ok", "Proceed?", Some(true))]))
        .await;
    assert!(harness.output().contains("Proceed? [Y/n]"));
    harness.line("");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(submitted_value(&response, "ok"), json!(true));

    let handle = harness
        .show(doc("Confirm", vec![confirm("ok", "Proceed?", None)]))
        .await;
    assert!(harness.output().contains("Proceed? [y/N]"));
    harness.line("yes");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "ok"),
        json!(true)
    );

    let handle = harness
        .show(doc("Confirm", vec![confirm("ok", "Proceed?", Some(true))]))
        .await;
    harness.line("n");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "ok"),
        json!(false)
    );

    let handle = harness
        .show(doc("Confirm", vec![confirm("ok", "Proceed?", Some(true))]))
        .await;
    harness.line("");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "ok"),
        json!(true)
    );
}

#[tokio::test]
async fn confirm_reprompts_on_invalid_input() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Confirm", vec![confirm("ok", "Proceed?", Some(true))]))
        .await;
    let before = harness.output().len();
    harness.line("maybe");
    let after_invalid = harness.output();
    assert!(after_invalid[before..].contains("invalid input: expected y or n"));
    assert!(after_invalid[before..].contains("Proceed? [Y/n]"));
    assert!(harness.pump.wants_line());
    harness.line("no");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(submitted_value(&response, "ok"), json!(false));
}

#[tokio::test]
async fn select_accepts_number_text_blank_and_reprompts() {
    let mut harness = Harness::new();
    let fields = vec![select(
        "target",
        "Target",
        &["staging", "prod"],
        Some("staging"),
    )];
    let handle = harness.show(doc("Deploy", fields.clone())).await;
    let output = harness.output();
    assert!(output.contains("1) staging (default)"), "{output}");
    assert!(output.contains("2) prod"), "{output}");
    assert!(
        output.contains("Target [1-2, default: staging]"),
        "{output}"
    );
    harness.line("9");
    assert!(harness.output().contains("invalid input: expected 1-2"));
    harness.line("prod");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "target"),
        json!("prod")
    );

    let handle = harness.show(doc("Deploy", fields.clone())).await;
    harness.line("2");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "target"),
        json!("prod")
    );

    let handle = harness.show(doc("Deploy", fields)).await;
    harness.line("");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "target"),
        json!("staging")
    );

    let handle = harness
        .show(doc(
            "Deploy",
            vec![select("target", "Target", &["staging", "prod"], None)],
        ))
        .await;
    assert!(harness.output().contains("Target [1-2]"));
    harness.line("nope");
    assert!(
        harness
            .output()
            .contains("invalid input: expected 1-2 or an option")
    );
    harness.line("1");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "target"),
        json!("staging")
    );
}

#[tokio::test]
async fn input_uses_default_keeps_text_and_ignores_mask_flags() {
    let mut harness = Harness::new();
    let field = UiNode::Input {
        id: "name".to_string(),
        label: "Name".to_string(),
        placeholder: Some("your name".to_string()),
        default: Some("anon".to_string()),
        secret: false,
        multiline: false,
    };
    let handle = harness.show(doc("Profile", vec![field.clone()])).await;
    let output = harness.output();
    assert!(output.contains("hint: your name"), "{output}");
    assert!(output.contains("Name [default: anon]"), "{output}");
    harness.line("");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "name"),
        json!("anon")
    );

    let handle = harness.show(doc("Profile", vec![field])).await;
    harness.line("  Ada  ");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "name"),
        json!("  Ada  ")
    );

    let secret = UiNode::Input {
        id: "token".to_string(),
        label: "Token".to_string(),
        placeholder: Some("not echoed".to_string()),
        default: None,
        secret: true,
        multiline: true,
    };
    let handle = harness.show(doc("Profile", vec![secret])).await;
    let output = harness.output();
    assert!(!output.contains("masked"), "{output}");
    harness.line("s3cret");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "token"),
        json!("s3cret")
    );

    let handle = harness
        .show(doc("Profile", vec![input("empty", "Empty", None)]))
        .await;
    harness.line("");
    assert_eq!(
        submitted_value(&wait(&harness, &handle).await.unwrap(), "empty"),
        json!("")
    );
}

#[tokio::test]
async fn form_collects_nested_fields_in_traversal_order() {
    let mut harness = Harness::new();
    let form = UiNode::Form {
        fields: vec![
            UiNode::Row {
                children: vec![
                    confirm("a", "Accept?", Some(false)),
                    input("b", "Note", None),
                ],
            },
            select("c", "Color", &["red", "blue"], Some("red")),
        ],
        submit_label: Some("Submit".to_string()),
    };
    let document = UiDocument {
        title: Some("Form".to_string()),
        body: vec![
            UiNode::Text {
                text: "Intro".to_string(),
                link: None,
            },
            form,
            UiNode::List {
                items: vec![UiListItem {
                    label: "Item one".to_string(),
                    detail: Some("detail".to_string()),
                    link: Some("https://example.com".to_string()),
                }],
            },
            UiNode::Progress {
                label: Some("Build".to_string()),
                current: 2,
                total: Some(5),
            },
            UiNode::Progress {
                label: None,
                current: 3,
                total: None,
            },
        ],
        actions: Vec::new(),
    };
    let handle = harness.show(document).await;
    let first = harness.output();
    assert!(first.contains("── Form ──"), "{first}");
    assert!(first.contains("Intro"), "{first}");
    assert!(first.contains("Accept? [y/N]"), "{first}");
    assert!(!first.contains("Item one"), "{first}");

    harness.line("y");
    assert!(harness.output().contains("Note"));
    harness.line("hello");
    assert!(harness.output().contains("Color [1-2, default: red]"));
    harness.line("2");
    let output = harness.output();
    assert!(
        output.contains("- Item one: detail (https://example.com)"),
        "{output}"
    );
    assert!(output.contains("Build: 2/5"), "{output}");
    assert!(output.contains("progress: 3"), "{output}");
    assert!(output.find("Accept? [y/N]").unwrap() < output.find("Note").unwrap());
    assert!(output.find("Note").unwrap() < output.find("Color [1-2").unwrap());

    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert_eq!(response.values.get("a"), Some(&json!(true)));
    assert_eq!(response.values.get("b"), Some(&json!("hello")));
    assert_eq!(response.values.get("c"), Some(&json!("blue")));
    assert_eq!(response.values.len(), 3);
}

#[tokio::test]
async fn static_document_renders_without_waiting_for_input() {
    let mut harness = Harness::new();
    let document = doc(
        "Status",
        vec![
            UiNode::Text {
                text: "line one\nline two".to_string(),
                link: Some("https://example.com".to_string()),
            },
            UiNode::List { items: vec![] },
            UiNode::Progress {
                label: Some("Load".to_string()),
                current: 1,
                total: None,
            },
        ],
    );
    let handle = harness.show(document).await;
    assert!(!harness.pump.wants_line());
    let output = harness.output();
    assert!(output.contains("── Status ──"), "{output}");
    assert!(output.contains("line one\nline two"), "{output}");
    assert!(output.contains("link: https://example.com"), "{output}");
    assert!(output.contains("(empty list)"), "{output}");
    assert!(output.contains("Load: 1"), "{output}");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert!(response.values.is_empty());
    harness.drain();
    assert!(harness.pump.active.is_none());
}

#[tokio::test]
async fn rendering_strips_controls_and_bounds_text() {
    let mut harness = Harness::new();
    let long = "x".repeat(MAX_RENDER_CHARS + 50);
    let document = doc(
        "T\u{1b}[31mTitle",
        vec![UiNode::Text {
            text: format!("\u{1b}[31mred\u{1b}[0m\u{07}\r\nlong {long}"),
            link: None,
        }],
    );
    let handle = harness.show(document).await;
    let output = harness.output();
    assert!(!output.contains('\u{1b}'), "{output:?}");
    assert!(!output.contains('\u{07}'), "{output:?}");
    assert!(output.contains("[31mred[0m"), "{output}");
    assert!(output.contains('…'), "{output:?}");
    let _ = wait(&harness, &handle).await.unwrap();
}

#[tokio::test]
async fn cancel_token_returns_cancelled_with_empty_values() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc(
            "Form",
            vec![confirm("ok", "Proceed?", None), input("name", "Name", None)],
        ))
        .await;
    harness.line("y");
    assert!(harness.pump.wants_line());
    harness.line("  :cancel  ");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Cancelled);
    assert!(response.values.is_empty());
    assert!(harness.output().contains("(extension UI cancelled)"));
    assert!(!harness.pump.wants_line());
}

#[tokio::test]
async fn eof_cancels_pending_and_later_requests_without_hanging() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Ask", vec![input("name", "Name", None)]))
        .await;
    assert!(harness.pump.wants_line());
    harness.eof();
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Cancelled);
    assert!(response.values.is_empty());
    assert!(
        harness
            .output()
            .contains("(extension UI cancelled: end of input)")
    );
    assert!(!harness.pump.wants_line());

    let later = harness
        .show(doc("Ask", vec![confirm("ok", "Proceed?", None)]))
        .await;
    let response = wait(&harness, &later).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Cancelled);
    assert!(!harness.pump.wants_line());
}

#[tokio::test]
async fn update_rerenders_pending_document_and_resets_values() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc(
            "Deploy",
            vec![
                confirm("ok", "Proceed?", Some(false)),
                input("name", "Name", None),
            ],
        ))
        .await;
    harness.line("y");
    assert!(harness.output().contains("Name"));
    harness
        .update(
            &handle,
            doc(
                "Updated",
                vec![
                    UiNode::Text {
                        text: "step".to_string(),
                        link: None,
                    },
                    input("name", "Name", Some("default")),
                ],
            ),
        )
        .await;
    let output = harness.output();
    assert!(output.contains("extension UI updated"), "{output}");
    assert!(output.contains("── Updated ──"), "{output}");
    assert!(output.contains("step"), "{output}");
    assert!(output.contains("Name [default: default]"), "{output}");
    assert!(harness.pump.wants_line());
    harness.line("");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert_eq!(response.values.len(), 1);
    assert_eq!(response.values.get("name"), Some(&json!("default")));
}

#[tokio::test]
async fn update_to_static_document_resolves_a_waiter() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Ask", vec![confirm("ok", "Proceed?", None)]))
        .await;
    let broker = harness.broker.clone();
    let wait_handle = handle.clone();
    let waiter = tokio::spawn(async move { broker.wait(&wait_handle).await });
    tokio::task::yield_now().await;
    harness
        .update(
            &handle,
            doc(
                "Done",
                vec![UiNode::Text {
                    text: "finished".to_string(),
                    link: None,
                }],
            ),
        )
        .await;
    let response = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("static update must wake waiter")
        .unwrap()
        .unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert!(!harness.pump.wants_line());
    assert!(harness.output().contains("finished"));
}

#[tokio::test]
async fn close_fails_waiter_and_clears_display() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Ask", vec![input("name", "Name", None)]))
        .await;
    harness
        .broker
        .close(&handle, Some("done".to_string()))
        .await
        .unwrap();
    harness.drain();
    let output = harness.output();
    assert!(output.contains("(extension UI closed: done)"), "{output}");
    assert!(!harness.pump.wants_line());
    let error = wait(&harness, &handle).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(error.message, "extension UI closed: done");
    assert!(harness.broker.close(&handle, None).await.is_ok());
}

#[tokio::test]
async fn close_session_fails_active_and_queued_requests() {
    let mut harness = Harness::new();
    let first = harness
        .show(doc("First", vec![input("name", "Name", None)]))
        .await;
    let second_handle = harness
        .broker
        .show(request(
            "s-1",
            "ext",
            doc("Second", vec![confirm("ok", "Proceed?", None)]),
        ))
        .await
        .unwrap();
    harness.drain();
    harness.broker.close_session("s-1", "session closed").await;
    harness.drain();
    assert!(!harness.pump.wants_line());
    for handle in [first, second_handle] {
        let error = wait(&harness, &handle).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert!(
            error.message.contains("session closed"),
            "{}",
            error.message
        );
    }
}

#[tokio::test]
async fn invalid_documents_and_unknown_handles_fail_closed() {
    let mut harness = Harness::new();
    let invalid = doc("Bad", vec![select("target", "Target", &[], None)]);
    let error = harness
        .broker
        .show(request("s-1", "ext", invalid))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(!harness.pump.wants_line());

    let handle = harness
        .show(doc("Ask", vec![confirm("ok", "Proceed?", None)]))
        .await;
    let foreign = HostHandle {
        session_id: "other".to_string(),
        ..handle.clone()
    };
    let error = harness
        .broker
        .update(&foreign, doc("Other", vec![]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    let unknown = HostHandle {
        request_id: "missing".to_string(),
        ..handle.clone()
    };
    let error = wait(&harness, &unknown).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn shutdown_fails_pending_waiters_and_rejects_new_shows() {
    let mut harness = Harness::new();
    let handle = harness
        .show(doc("Ask", vec![confirm("ok", "Proceed?", None)]))
        .await;
    harness.broker.shutdown("line REPL closed");
    let error = wait(&harness, &handle).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(
        error.message.contains("line REPL closed"),
        "{}",
        error.message
    );
    let error = harness
        .broker
        .show(request("s-1", "ext", doc("Later", vec![])))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn update_of_queued_request_to_static_resolves_waiter() {
    let mut harness = Harness::new();
    let _first = harness
        .show(doc("First", vec![input("name", "Name", None)]))
        .await;
    let second = harness
        .broker
        .show(request(
            "s-1",
            "ext",
            doc("Second", vec![confirm("ok", "Proceed?", None)]),
        ))
        .await
        .unwrap();
    harness.drain();
    assert!(!harness.output().contains("── Second ──"));
    let waiter = {
        let broker = harness.broker.clone();
        let handle = second.clone();
        tokio::spawn(async move { broker.wait(&handle).await })
    };
    tokio::task::yield_now().await;
    harness.update(&second, doc("Second", vec![])).await;
    let response = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("queued static update must wake waiter")
        .unwrap()
        .unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert!(response.values.is_empty());
    // The resolved queued request is never shown when the active one ends.
    harness.line(":cancel");
    assert!(!harness.output().contains("── Second ──"));
}

#[tokio::test]
async fn document_actions_prompt_and_emit_selected_action_id() {
    use loom_protocol::ui::{UiAction, UiActionStyle};

    let mut harness = Harness::new();
    let document = UiDocument {
        title: Some("Review".to_string()),
        body: vec![input("note", "Note", Some("lgtm"))],
        actions: vec![
            UiAction {
                id: "approve".to_string(),
                label: "Approve".to_string(),
                style: UiActionStyle::Primary,
            },
            UiAction {
                id: "reject".to_string(),
                label: "Reject".to_string(),
                style: UiActionStyle::Danger,
            },
        ],
    };
    let handle = harness.show(document).await;
    assert!(harness.pump.wants_line());
    harness.line("");
    let output = harness.output();
    assert!(output.contains("1) Approve (approve)"), "{output}");
    assert!(output.contains("2) Reject (reject)"), "{output}");
    assert!(output.contains("Action [1-2]"), "{output}");
    harness.line("bad");
    assert!(
        harness
            .output()
            .contains("invalid input: expected 1-2 or an action id")
    );
    harness.line("2");
    let response = wait(&harness, &handle).await.unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert_eq!(response.values.get("note"), Some(&json!("lgtm")));
    assert_eq!(response.action_id.as_deref(), Some("reject"));

    // Action-only document (no body inputs) must still prompt and emit action_id.
    let action_only = UiDocument {
        title: Some("Choose".to_string()),
        body: Vec::new(),
        actions: vec![
            UiAction {
                id: "retry".to_string(),
                label: "Retry".to_string(),
                style: UiActionStyle::Default,
            },
            UiAction {
                id: "abort".to_string(),
                label: "Abort".to_string(),
                style: UiActionStyle::Danger,
            },
        ],
    };
    let handle2 = harness.show(action_only).await;
    assert!(harness.pump.wants_line());
    harness.line("retry");
    let response2 = wait(&harness, &handle2).await.unwrap();
    assert_eq!(response2.action, ExtensionUiAction::Submitted);
    assert!(response2.values.is_empty());
    assert_eq!(response2.action_id.as_deref(), Some("retry"));
}
