//! Branch-aware session metadata helpers bound to the active session id.

use std::collections::BTreeMap;

use loom_core::LoomError;
use loom_session::SessionBookmark;
use serde_json::Value;

use super::CodingSession;

impl CodingSession {
    pub fn session_name(&self) -> Result<Option<String>, LoomError> {
        self.host.session().session_name()
    }

    pub fn set_session_name(&self, name: &str) -> Result<String, LoomError> {
        self.host.session().set_session_name(name)
    }

    pub fn clear_session_name(&self) -> Result<String, LoomError> {
        self.host.session().clear_session_name()
    }

    pub fn session_labels(&self) -> Result<Vec<String>, LoomError> {
        self.host.session().session_labels()
    }

    pub fn add_session_label(&self, label: &str) -> Result<String, LoomError> {
        self.host.session().add_session_label(label)
    }

    pub fn remove_session_label(&self, label: &str) -> Result<String, LoomError> {
        self.host.session().remove_session_label(label)
    }

    pub fn session_bookmarks(&self) -> Result<Vec<SessionBookmark>, LoomError> {
        let session = self.load_session()?;
        Ok(loom_session::session_bookmarks(&session))
    }

    pub fn set_session_bookmark(
        &self,
        entry_id: &str,
        label: Option<&str>,
    ) -> Result<String, LoomError> {
        Ok(loom_session::set_session_bookmark(
            self.host.session().store().as_ref(),
            self.session_id(),
            entry_id,
            label,
        )?
        .id)
    }

    pub fn remove_session_bookmark(&self, entry_id: &str) -> Result<String, LoomError> {
        Ok(loom_session::remove_session_bookmark(
            self.host.session().store().as_ref(),
            self.session_id(),
            entry_id,
        )?
        .id)
    }

    pub fn session_metadata(&self, namespace: &str) -> Result<BTreeMap<String, Value>, LoomError> {
        self.host.session().session_metadata(namespace)
    }

    pub fn set_session_metadata(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<String, LoomError> {
        self.host
            .session()
            .set_session_metadata(namespace, key, value)
    }

    pub fn remove_session_metadata(&self, namespace: &str, key: &str) -> Result<String, LoomError> {
        self.host.session().remove_session_metadata(namespace, key)
    }
}
