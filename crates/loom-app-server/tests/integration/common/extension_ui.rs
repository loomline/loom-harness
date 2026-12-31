use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use loom_app_server::{ExtensionUiBroker, ExtensionUiRequest};
use loom_core::{ErrorKind, LoomError};
use loom_protocol::ui::{ExtensionUiResponse, UiDocument};
use loom_protocol::ui_descriptors::UiResourceDeclaration;
use serde_json::Value;

use super::{SharedHooks, TestEnv};

/// Scripted extension UI operation executed by the test backend inside
/// `run_command` while the command handler holds the backend lock.
pub enum ExtensionUiCommand {
    Submit {
        document: UiDocument,
        update: Option<UiDocument>,
    },
    ShowOnly {
        document: UiDocument,
    },
    ShowCloseWait {
        document: UiDocument,
        reason: Option<String>,
    },
    DeclareResource {
        declaration: UiResourceDeclaration,
    },
    WithdrawResource {
        uri: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExtensionUiOutcome {
    Response(ExtensionUiResponse),
    Error {
        kind: ErrorKind,
        message: String,
        details: Option<Value>,
    },
}

#[derive(Default)]
pub struct ExtensionUiHooks {
    pub commands: Mutex<VecDeque<ExtensionUiCommand>>,
    pub outcomes: Mutex<Vec<ExtensionUiOutcome>>,
}

impl TestEnv {
    pub fn push_extension_ui(&self, command: ExtensionUiCommand) {
        self.hooks
            .extension_ui
            .commands
            .lock()
            .unwrap()
            .push_back(command);
    }

    pub fn extension_ui_outcomes(&self) -> Vec<ExtensionUiOutcome> {
        self.hooks.extension_ui.outcomes.lock().unwrap().clone()
    }
}

fn error_outcome(error: &LoomError) -> ExtensionUiOutcome {
    ExtensionUiOutcome::Error {
        kind: error.kind,
        message: error.message.clone(),
        details: error.details.clone(),
    }
}

fn record_outcome(hooks: &SharedHooks, result: &Result<ExtensionUiResponse, LoomError>) {
    let outcome = match result {
        Ok(response) => ExtensionUiOutcome::Response(response.clone()),
        Err(error) => error_outcome(error),
    };
    hooks.extension_ui.outcomes.lock().unwrap().push(outcome);
}

pub async fn maybe_run_command(
    broker: Option<&Arc<dyn ExtensionUiBroker>>,
    session_id: &str,
    hooks: &SharedHooks,
) -> Option<Result<String, LoomError>> {
    let command = hooks.extension_ui.commands.lock().unwrap().pop_front()?;
    let Some(broker) = broker else {
        return Some(Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "extension UI broker is not installed",
        )
        .with_details(serde_json::json!({
            "reason": loom_app_server::REASON_EXTENSION_UI_UNSUPPORTED,
        }))));
    };
    Some(run_command(broker, session_id, command, hooks).await)
}

fn show_request(session_id: &str, document: UiDocument) -> ExtensionUiRequest {
    ExtensionUiRequest {
        session_id: session_id.to_string(),
        extension: "test-ext".to_string(),
        generation: 1,
        document,
    }
}

async fn run_command(
    broker: &Arc<dyn ExtensionUiBroker>,
    session_id: &str,
    command: ExtensionUiCommand,
    hooks: &SharedHooks,
) -> Result<String, LoomError> {
    match command {
        ExtensionUiCommand::Submit { document, update } => {
            let handle = match broker.show(show_request(session_id, document)).await {
                Ok(handle) => handle,
                Err(error) => {
                    hooks
                        .extension_ui
                        .outcomes
                        .lock()
                        .unwrap()
                        .push(error_outcome(&error));
                    return Err(error);
                }
            };
            if let Some(document) = update
                && let Err(error) = broker.update(&handle, document).await
            {
                hooks
                    .extension_ui
                    .outcomes
                    .lock()
                    .unwrap()
                    .push(error_outcome(&error));
                return Err(error);
            }
            let result = broker.wait(&handle).await;
            record_outcome(hooks, &result);
            result.map(|_| "ui command complete".to_string())
        }
        ExtensionUiCommand::ShowOnly { document } => {
            let handle = broker.show(show_request(session_id, document)).await?;
            Ok(format!("ui shown {}", handle.request_id))
        }
        ExtensionUiCommand::ShowCloseWait { document, reason } => {
            let handle = broker.show(show_request(session_id, document)).await?;
            broker.close(&handle, reason).await?;
            let result = broker.wait(&handle).await;
            record_outcome(hooks, &result);
            result.map(|_| "ui command complete".to_string())
        }
        ExtensionUiCommand::DeclareResource { declaration } => {
            let uri = declaration.uri.clone();
            match broker.declare_ui_resource(declaration).await {
                Ok(()) => Ok(format!("resource declared {uri}")),
                Err(error) => {
                    hooks
                        .extension_ui
                        .outcomes
                        .lock()
                        .unwrap()
                        .push(error_outcome(&error));
                    Err(error)
                }
            }
        }
        ExtensionUiCommand::WithdrawResource { uri } => {
            match broker.withdraw_ui_resource(&uri).await {
                Ok(()) => Ok(format!("resource withdrawn {uri}")),
                Err(error) => {
                    hooks
                        .extension_ui
                        .outcomes
                        .lock()
                        .unwrap()
                        .push(error_outcome(&error));
                    Err(error)
                }
            }
        }
    }
}
