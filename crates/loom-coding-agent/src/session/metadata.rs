//! Branch-aware session metadata helpers bound to the active session id.

use std::collections::BTreeMap;

use loom_core::LoomError;
use loom_session::SessionBookmark;
use serde_json::Value;

use super::CodingSession;

impl CodingSession {
    pub fn session_name(&self) -> Result<Option<String>, LoomError> {
        let session = self.load_session()?;
        Ok(loom_session::session_name(&session))
    }

    pub fn set_session_name(&self, name: &str) -> Result<String, LoomError> {
        Ok(loom_session::set_session_name(self.store.as_ref(), &self.session_id, name)?.id)
    }

    pub fn clear_session_name(&self) -> Result<String, LoomError> {
        Ok(loom_session::clear_session_name(self.store.as_ref(), &self.session_id)?.id)
    }

    pub fn session_labels(&self) -> Result<Vec<String>, LoomError> {
        let session = self.load_session()?;
        Ok(loom_session::session_labels(&session))
    }

    pub fn add_session_label(&self, label: &str) -> Result<String, LoomError> {
        Ok(loom_session::add_session_label(self.store.as_ref(), &self.session_id, label)?.id)
    }

    pub fn remove_session_label(&self, label: &str) -> Result<String, LoomError> {
        Ok(loom_session::remove_session_label(self.store.as_ref(), &self.session_id, label)?.id)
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
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            label,
        )?
        .id)
    }

    pub fn remove_session_bookmark(&self, entry_id: &str) -> Result<String, LoomError> {
        Ok(
            loom_session::remove_session_bookmark(self.store.as_ref(), &self.session_id, entry_id)?
                .id,
        )
    }

    pub fn session_metadata(&self, namespace: &str) -> Result<BTreeMap<String, Value>, LoomError> {
        let session = self.load_session()?;
        Ok(loom_session::session_metadata(&session, namespace))
    }

    pub fn set_session_metadata(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<String, LoomError> {
        Ok(loom_session::set_session_metadata(
            self.store.as_ref(),
            &self.session_id,
            namespace,
            key,
            value,
        )?
        .id)
    }

    pub fn remove_session_metadata(&self, namespace: &str, key: &str) -> Result<String, LoomError> {
        Ok(loom_session::remove_session_metadata(
            self.store.as_ref(),
            &self.session_id,
            namespace,
            key,
        )?
        .id)
    }
}
