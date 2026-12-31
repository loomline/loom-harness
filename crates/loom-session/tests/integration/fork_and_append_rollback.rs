use std::sync::Mutex;

use loom_core::{LoomError, Message};
use loom_session::entry::{EntryId, EntryKind, SessionEntry};
use loom_session::{Session, SessionStore, SessionSummary};

struct NoneLeafStore {
    session: Mutex<Session>,
}

impl SessionStore for NoneLeafStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.load("s1")
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        let session = self.session.lock().unwrap();
        if session.id == id {
            Ok(session.clone())
        } else {
            Err(LoomError::session(format!("session not found: {id}")))
        }
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        Ok(Vec::new())
    }

    fn append(&self, _id: &str, _kind: EntryKind) -> Result<SessionEntry, LoomError> {
        Err(LoomError::session("injected append failure"))
    }

    fn append_from(
        &self,
        _id: &str,
        _parent_id: &EntryId,
        _kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        Err(LoomError::session("injected append failure"))
    }

    fn set_leaf(&self, _id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.session.lock().unwrap().leaf = Some(leaf.clone());
        Ok(())
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        let mut session = self.session.lock().unwrap();
        if session.id != id {
            return Err(LoomError::session(format!("session not found: {id}")));
        }
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        session.leaf = Some(entry_id.clone());
        Ok(session.clone())
    }
}

#[test]
fn fork_and_append_rolls_back_to_none_leaf_when_append_fails() {
    let root = SessionEntry::new(
        "e1".to_string(),
        None,
        EntryKind::Message {
            message: Message::user("one"),
        },
    );
    let store = NoneLeafStore {
        session: Mutex::new(Session::from_entries("s1", vec![root], None)),
    };

    let result = store.fork_and_append(
        "s1",
        &"e1".to_string(),
        EntryKind::ModelChange {
            model: "m".to_string(),
            provider: None,
        },
    );

    assert!(result.is_err(), "append failure must surface: {result:?}");
    let reloaded = store.load("s1").unwrap();
    assert_eq!(
        reloaded.leaf, None,
        "a failed fork_and_append must restore the previous None leaf"
    );
}
