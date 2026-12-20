//! Session-backed entry sink shared by extension contexts: attributes custom
//! entries and state to their owning extension and forwards state updates to
//! the runtime's session queue.

use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_session::SessionStore;

pub struct SessionEntrySink {
    pub store: Arc<dyn SessionStore>,
    pub session_id: Arc<Mutex<String>>,
    pub runtime: super::ExtensionRuntime,
}

impl SessionEntrySink {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        runtime: super::ExtensionRuntime,
    ) -> Self {
        Self {
            store,
            session_id,
            runtime,
        }
    }

    fn session_id(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl crate::EntrySink for SessionEntrySink {
    fn append_entry(&self, namespace: &str, data: serde_json::Value) -> Result<String, LoomError> {
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::Custom {
                    namespace: Some(format!("extension:{namespace}")),
                    data,
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension entry: {e}")))?;
        Ok(entry.id)
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: serde_json::Value,
    ) -> Result<String, LoomError> {
        if extension.trim().is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        if namespace.is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "entry namespace must not be empty",
            ));
        }
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::Custom {
                    namespace: Some(loom_session::extension_namespace(extension, namespace)),
                    data,
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension entry: {e}")))?;
        Ok(entry.id)
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: serde_json::Value,
        status: Option<crate::ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        if extension.trim().is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        if key.is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "state key must not be empty",
            ));
        }
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::ExtensionState {
                    extension: extension.to_string(),
                    key: key.to_string(),
                    value,
                    status: super::to_session_status(status),
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension state: {e}")))?;
        if let Ok(session) = self.store.load(&session_id)
            && let Ok(states) = loom_session::extension_states(&session)
            && let Some(snapshot) = states
                .into_iter()
                .find(|snapshot| snapshot.extension == extension && snapshot.key == key)
        {
            self.runtime.push_state_update(snapshot);
            self.runtime.wake();
        }
        Ok(entry.id)
    }

    fn read_entries(
        &self,
        extension: &str,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<crate::ExtensionReadEntry>, LoomError> {
        let session_id = self.session_id();
        let session = self.store.load(&session_id)?;
        let entries = loom_session::read_extension_entries(&session, extension, namespace, after)?;
        Ok(entries
            .into_iter()
            .map(|entry| match entry {
                loom_session::ExtensionReadEntry::Custom {
                    entry_id,
                    namespace,
                    data,
                } => crate::ExtensionReadEntry::Custom {
                    entry_id,
                    namespace,
                    data,
                },
                loom_session::ExtensionReadEntry::State {
                    entry_id,
                    key,
                    revision,
                    value,
                    status,
                } => crate::ExtensionReadEntry::State {
                    entry_id,
                    key,
                    revision,
                    value,
                    status: super::to_extension_status(status),
                },
                loom_session::ExtensionReadEntry::Content {
                    entry_id,
                    custom_type,
                    visibility,
                    provenance,
                    content,
                } => crate::ExtensionReadEntry::Content {
                    entry_id,
                    custom_type,
                    visibility: ext_content_visibility(visibility),
                    provenance,
                    content,
                },
            })
            .collect())
    }

    fn session_messages(&self, _extension: &str) -> Result<Vec<loom_core::Message>, LoomError> {
        let session_id = self.session_id();
        let session = self.store.load(&session_id)?;
        session.project()
    }

    fn append_extension_content(
        &self,
        extension: &str,
        custom_type: &str,
        visibility: crate::ExtensionContentVisibility,
        provenance: loom_core::MessageProvenance,
        content: Vec<loom_core::ContentBlock>,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        let entry = loom_session::append_extension_content(
            self.store.as_ref(),
            &session_id,
            extension,
            custom_type,
            session_content_visibility(visibility),
            provenance,
            content,
        )?;
        Ok(entry.id)
    }

    fn set_session_name(&self, _extension: &str, name: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::set_session_name(self.store.as_ref(), &session_id, name)?.id)
    }

    fn clear_session_name(&self, _extension: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::clear_session_name(self.store.as_ref(), &session_id)?.id)
    }

    fn add_session_label(&self, _extension: &str, label: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::add_session_label(self.store.as_ref(), &session_id, label)?.id)
    }

    fn remove_session_label(&self, _extension: &str, label: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::remove_session_label(self.store.as_ref(), &session_id, label)?.id)
    }

    fn set_session_bookmark(
        &self,
        _extension: &str,
        entry_id: &str,
        label: Option<&str>,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(
            loom_session::set_session_bookmark(self.store.as_ref(), &session_id, entry_id, label)?
                .id,
        )
    }

    fn remove_session_bookmark(
        &self,
        _extension: &str,
        entry_id: &str,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::remove_session_bookmark(self.store.as_ref(), &session_id, entry_id)?.id)
    }

    fn append_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::set_session_metadata(
            self.store.as_ref(),
            &session_id,
            namespace,
            key,
            value,
        )?
        .id)
    }

    fn remove_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
        key: &str,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(
            loom_session::remove_session_metadata(
                self.store.as_ref(),
                &session_id,
                namespace,
                key,
            )?
            .id,
        )
    }

    fn read_session_name(&self, _extension: &str) -> Result<Option<String>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_name(&session))
    }

    fn read_session_labels(&self, _extension: &str) -> Result<Vec<String>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_labels(&session))
    }

    fn read_session_bookmarks(
        &self,
        _extension: &str,
    ) -> Result<Vec<crate::SessionBookmarkInfo>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_bookmarks(&session)
            .into_iter()
            .map(|bookmark| crate::SessionBookmarkInfo {
                entry_id: bookmark.entry_id,
                label: bookmark.label,
            })
            .collect())
    }

    fn read_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_metadata(&session, namespace))
    }
}

impl SessionEntrySink {
    fn load(&self) -> Result<loom_session::Session, LoomError> {
        self.store.load(&self.session_id())
    }
}

fn ext_content_visibility(
    visibility: loom_session::ExtensionContentVisibility,
) -> crate::ExtensionContentVisibility {
    match visibility {
        loom_session::ExtensionContentVisibility::ModelOnly => {
            crate::ExtensionContentVisibility::ModelOnly
        }
        loom_session::ExtensionContentVisibility::UserOnly => {
            crate::ExtensionContentVisibility::UserOnly
        }
        loom_session::ExtensionContentVisibility::Both => crate::ExtensionContentVisibility::Both,
    }
}

fn session_content_visibility(
    visibility: crate::ExtensionContentVisibility,
) -> loom_session::ExtensionContentVisibility {
    match visibility {
        crate::ExtensionContentVisibility::ModelOnly => {
            loom_session::ExtensionContentVisibility::ModelOnly
        }
        crate::ExtensionContentVisibility::UserOnly => {
            loom_session::ExtensionContentVisibility::UserOnly
        }
        crate::ExtensionContentVisibility::Both => loom_session::ExtensionContentVisibility::Both,
    }
}
