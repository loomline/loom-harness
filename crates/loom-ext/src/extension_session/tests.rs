//! Unit tests for the shared extension runtime, admission, jobs, and sinks.

mod admission;
mod control;
mod jobs;
mod nested;
mod sink;
mod ui_descriptors;

use std::sync::{Arc, Mutex};

use crate::{
    ExtensionHost, ExtensionManifest, ExtensionSnapshot, Generation, HostCapabilities,
    InputDelivery, RuntimeInputRequest,
};
use loom_core::{AgentInput, ContentBlock, Message, Role};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::Value;
use tempfile::TempDir;

use super::ExtensionRuntimeSettings;

use super::ExtensionRuntime;

struct TestRuntime {
    runtime: ExtensionRuntime,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    session: String,
    _snapshot: Arc<ExtensionSnapshot>,
    generation: Generation,
    _dir: TempDir,
}

fn manifest(name: &str, requires: &[&str]) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        api_version: None,
        entry: "main.lua".to_string(),
        runtime: None,
        requires: requires.iter().map(|token| (*token).to_string()).collect(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

fn build_snapshot(extensions: &[(&str, &[&str])]) -> (Arc<ExtensionSnapshot>, Generation) {
    let host = ExtensionHost::new(HostCapabilities::standard());
    let mut builder = host.begin_generation();
    for (id, requires) in extensions {
        let api = builder
            .begin_extension(*id, manifest(id, requires))
            .unwrap();
        drop(api);
    }
    let snapshot = builder.finish();
    let generation = snapshot.generation();
    (Arc::new(snapshot), generation)
}

/// Builds and publishes each generation up to `generation` on one host so the
/// resulting snapshot carries the requested generation number.
fn published_snapshot_at_generation(
    generation: u64,
    extensions: &[(&str, &[&str])],
) -> Arc<ExtensionSnapshot> {
    let host = ExtensionHost::new(HostCapabilities::standard());
    let mut snapshot = None;
    for _ in 0..generation {
        let mut builder = host.begin_generation();
        for (id, requires) in extensions {
            drop(
                builder
                    .begin_extension(*id, manifest(id, requires))
                    .unwrap(),
            );
        }
        snapshot = Some(builder.publish().unwrap());
    }
    snapshot.expect("generation must be greater than zero")
}

fn fixture(settings: ExtensionRuntimeSettings) -> TestRuntime {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let created = store.create().unwrap();
    let session = created.id.clone();
    let session_id = Arc::new(Mutex::new(session.clone()));
    let runtime = ExtensionRuntime::new(store.clone(), session_id.clone(), settings);
    let (snapshot, generation) = build_snapshot(&[("ext", &[])]);
    runtime.set_snapshot(Some(snapshot.clone()));
    TestRuntime {
        runtime,
        store,
        session_id,
        session,
        _snapshot: snapshot,
        generation,
        _dir: dir,
    }
}

fn default_fixture() -> TestRuntime {
    fixture(ExtensionRuntimeSettings::default())
}

fn request(delivery: InputDelivery, key: &str, text: &str) -> RuntimeInputRequest {
    RuntimeInputRequest::new("reason", delivery, key, AgentInput::text(text))
}

fn user_message(text: &str) -> Message {
    Message::new(Role::User, vec![ContentBlock::text(text)])
}

fn session_entry_kinds(fixture: &TestRuntime) -> Vec<EntryKind> {
    fixture
        .store
        .load(&fixture.session)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

fn append_custom(store: &dyn SessionStore, session: &str, namespace: &str, data: Value) {
    store
        .append(
            session,
            EntryKind::Custom {
                namespace: Some(namespace.to_string()),
                data,
            },
        )
        .unwrap();
}

fn job_records(fixture: &TestRuntime) -> Vec<Value> {
    fixture
        .store
        .load(&fixture.session)
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == super::extension_jobs::JOB_RECORD_NAMESPACE => Some(data),
            _ => None,
        })
        .collect()
}
