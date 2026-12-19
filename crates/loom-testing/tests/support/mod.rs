use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use loom_core::{LoomError, Message};
use loom_ext::{EntrySink, ExtensionReadEntry, ExtensionStateLevel, ExtensionStateStatus};
use loom_session::entry::{
    EntryKind, ExtensionStateLevel as SessionStateLevel, ExtensionStateStatus as SessionStateStatus,
};
use loom_session::store::SessionStore;
use loom_testing::MemorySessionStore;
use serde_json::Value;

#[derive(Clone)]
pub struct SessionEntrySink {
    store: MemorySessionStore,
    session_id: String,
    owners: Arc<Mutex<HashMap<String, String>>>,
}

impl SessionEntrySink {
    pub fn new(store: MemorySessionStore, session_id: &str) -> Self {
        Self {
            store,
            session_id: session_id.to_string(),
            owners: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

fn session_level(level: ExtensionStateLevel) -> SessionStateLevel {
    match level {
        ExtensionStateLevel::Info => SessionStateLevel::Info,
        ExtensionStateLevel::Warning => SessionStateLevel::Warning,
        ExtensionStateLevel::Error => SessionStateLevel::Error,
        ExtensionStateLevel::Success => SessionStateLevel::Success,
    }
}

fn ext_level(level: &SessionStateLevel) -> ExtensionStateLevel {
    match level {
        SessionStateLevel::Info => ExtensionStateLevel::Info,
        SessionStateLevel::Warning => ExtensionStateLevel::Warning,
        SessionStateLevel::Error => ExtensionStateLevel::Error,
        SessionStateLevel::Success => ExtensionStateLevel::Success,
    }
}

impl EntrySink for SessionEntrySink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.append_extension_entry("legacy", namespace, data)
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: Value,
    ) -> Result<String, LoomError> {
        let entry = self.store.append(
            &self.session_id,
            EntryKind::Custom {
                data,
                namespace: Some(namespace.to_string()),
            },
        )?;
        self.owners
            .lock()
            .unwrap()
            .insert(entry.id.clone(), extension.to_string());
        Ok(entry.id)
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        let status = status.map(|status| SessionStateStatus {
            text: status.text,
            level: session_level(status.level),
        });
        let entry = self.store.append(
            &self.session_id,
            EntryKind::ExtensionState {
                extension: extension.to_string(),
                key: key.to_string(),
                value,
                status,
            },
        )?;
        Ok(entry.id)
    }

    fn read_entries(
        &self,
        extension: &str,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        let entries = self.store.entries(&self.session_id)?;
        let start = match after {
            Some(id) => entries
                .iter()
                .position(|entry| entry.id == id)
                .map(|index| index + 1)
                .unwrap_or(entries.len()),
            None => 0,
        };
        let owners = self.owners.lock().unwrap();
        let mut revisions: HashMap<String, u64> = HashMap::new();
        let mut out = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            match entry.kind {
                EntryKind::ExtensionState {
                    extension: entry_extension,
                    key,
                    value,
                    status,
                } if entry_extension == extension => {
                    let revision = revisions.entry(key.clone()).or_insert(0);
                    *revision += 1;
                    if index >= start && namespace.is_none() {
                        let status = status.map(|status| ExtensionStateStatus {
                            text: status.text,
                            level: ext_level(&status.level),
                        });
                        out.push(ExtensionReadEntry::State {
                            entry_id: entry.id,
                            key,
                            revision: *revision,
                            value,
                            status,
                        });
                    }
                }
                EntryKind::Custom {
                    data,
                    namespace: entry_namespace,
                } if owners.get(&entry.id).map(String::as_str) == Some(extension) => {
                    if index >= start
                        && let Some(entry_namespace) = entry_namespace
                        && namespace.is_none_or(|filter| filter == entry_namespace)
                    {
                        out.push(ExtensionReadEntry::Custom {
                            entry_id: entry.id,
                            namespace: entry_namespace,
                            data,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn session_messages(&self, _extension: &str) -> Result<Vec<Message>, LoomError> {
        Ok(self
            .store
            .entries(&self.session_id)?
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::Message { message } => Some(message),
                _ => None,
            })
            .collect())
    }
}
