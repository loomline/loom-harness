//! Session lifecycle: extension reload, command dispatch, model switching, and
//! session identities delegated to the runtime host wrapper.

use loom_core::LoomError;

use super::CodingSession;

impl CodingSession {
    /// Reload extensions when watched files or installed packages changed,
    /// rebuilding resources, the tool list, hooks, and agent. Invalid
    /// extension definitions are rejected before the live host is mutated and
    /// the error is swallowed for compatibility; use
    /// [`Self::try_reload_extensions`] when the caller must surface it.
    pub fn reload_extensions(&mut self) -> bool {
        self.try_reload_extensions().unwrap_or(false)
    }

    /// Reload extensions, returning a validation error for invalid extension
    /// subagent definitions while keeping the previous extension generation
    /// and subagent registry active.
    pub fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        let result = self.host.session_mut().try_reload_extensions();
        self.sync_config();
        result
    }

    /// Reload workspace/user resources (skills, prompts, themes) and return a
    /// structured change report.
    pub fn reload_resources(
        &mut self,
    ) -> Result<loom_runtime::session::resources::ResourceReloadReport, LoomError> {
        let result = self.host.session_mut().reload_resources();
        self.sync_config();
        result
    }

    /// Protocol command listing for extension commands, coding built-ins,
    /// skills, and templates.
    pub fn command_infos(&self) -> Vec<loom_protocol::results::CommandInfo> {
        self.host.command_infos()
    }

    /// Look up a command descriptor by canonical name or registered alias.
    pub fn resolve_command_info(&self, name: &str) -> Option<loom_protocol::results::CommandInfo> {
        self.host.resolve_command_info(name)
    }

    /// Active runtime skills configuration for this session.
    pub fn skills_config(&self) -> &loom_runtime::SkillsRuntimeConfig {
        self.host.session().skills_config()
    }

    /// Expand a skill for slash-command invocation using the session's
    /// configured [`loom_resources::SkillBodyReader`] and file-size cap.
    pub async fn expand_skill_for_command(
        &self,
        skill: &loom_resources::Skill,
        args: &str,
    ) -> Result<String, LoomError> {
        self.host
            .session()
            .expand_skill_for_command(skill, args)
            .await
    }

    /// Loaded extension metadata and generation for `extension/list`.
    pub fn extension_infos(&self) -> (u64, Vec<loom_protocol::results::ExtensionInfo>) {
        self.host.extension_infos()
    }

    /// Run a command through the unified command registry and return its full
    /// [`loom_protocol::results::CommandRunResult`].
    pub async fn run_command_outcome(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        let result = self.host.run_command_outcome(name, args).await;
        self.sync_config();
        result
    }

    /// Run a command like [`Self::run_command_outcome`], propagating `cancel`
    /// into the command context.
    pub async fn run_command_outcome_with_cancel(
        &mut self,
        name: &str,
        args: &str,
        cancel: loom_core::CancellationToken,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        let result = self
            .host
            .run_command_outcome_with_cancel(name, args, cancel)
            .await;
        self.sync_config();
        result
    }

    /// Run a command through the unified command registry, mapping unknown
    /// names to `ErrorKind::NotFound`.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        self.run_command_outcome(name, args)
            .await
            .map(|result| result.output)
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        let result = self.host.session_mut().switch_model(model);
        self.sync_config();
        result
    }

    /// Switch this session handle to an existing stored session. Extension
    /// `session_before_switch` hooks may veto the switch; on any error the
    /// current session identity and state remain unchanged.
    pub fn switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        let result = self.host.session_mut().switch_session_sync(session_id);
        self.sync_config();
        result
    }

    pub fn new_session(&mut self) -> Result<String, LoomError> {
        let result = self.host.session_mut().reset_to_new_session();
        self.sync_config();
        result
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use loom_core::LoomError;
    use loom_session::{
        EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    };
    use loom_testing::ScriptedProvider;

    use crate::config::Config;
    use crate::session::{CodingSession, SessionOptions, sessions_dir};

    struct FailAfterStore {
        inner: FileSessionStore,
        appends: AtomicUsize,
        fail_after: Mutex<Option<usize>>,
    }

    impl FailAfterStore {
        fn new(root: impl Into<PathBuf>) -> Self {
            Self {
                inner: FileSessionStore::new(root),
                appends: AtomicUsize::new(0),
                fail_after: Mutex::new(None),
            }
        }

        fn arm(&self, after: usize) {
            self.appends.store(0, Ordering::SeqCst);
            *self.fail_after.lock().unwrap() = Some(after);
        }

        fn should_fail(&self) -> bool {
            let mut guard = self.fail_after.lock().unwrap();
            let Some(remaining) = guard.as_mut() else {
                return false;
            };
            if *remaining == 0 {
                true
            } else {
                *remaining -= 1;
                false
            }
        }
    }

    impl SessionStore for FailAfterStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }

        fn load(&self, id: &str) -> Result<Session, LoomError> {
            self.inner.load(id)
        }

        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }

        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            if self.should_fail() {
                return Err(LoomError::session("injected append failure"));
            }
            self.inner.append(id, kind)
        }

        fn append_from(
            &self,
            id: &str,
            parent_id: &EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }

        fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }

        fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }

        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    #[tokio::test]
    async fn new_session_failure_restores_previous_identity_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = Arc::new(FailAfterStore::new(sessions_dir(&workspace)));
        let options = SessionOptions::new().with_session_store(store.clone());
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut session = CodingSession::builder(&workspace)
            .config(Config::default())
            .provider(provider)
            .options(options)
            .build()
            .unwrap();
        let old_id = session.session_id().to_string();
        let old_plan_path = session.plan_path().to_path_buf();
        session.set_plan_mode(true);

        store.arm(0);
        let error = session.new_session().unwrap_err();
        assert!(error.message.contains("injected append failure"), "{error}");
        assert_eq!(session.session_id(), old_id);
        assert_eq!(session.plan_path(), old_plan_path);
        assert!(session.is_plan_mode());
        assert_eq!(
            session
                .host
                .state()
                .subagent()
                .snapshot()
                .unwrap()
                .session_id,
            old_id,
            "subagent context must still point at the surviving session"
        );
        let remaining = store.list().unwrap();
        assert_eq!(remaining.len(), 1, "failed new session must be cleaned up");
        assert_eq!(remaining[0].id, old_id);
    }
}
