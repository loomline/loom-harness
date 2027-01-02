//! Background task inspector tab state, key handling, and `AppState` wiring.

use loom_app_client::{
    ClientError, TaskDescriptor, TaskListResult, TaskReadOutputResult, TaskSendInputResult,
    TaskStopResult,
};

use crate::action::ModalAction;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::modals::{MODAL_SCROLL_PAGE, Modal};
use super::state::AppState;
use super::subsession_modal::SubsessionsModalState;

/// Active tab inside the unified `Agents | Tasks` inspector modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    /// Subsession / agent lifecycle view.
    #[default]
    Agents,
    /// Detached background task lifecycle view.
    Tasks,
}

/// State owned by the `Tasks` tab inside `Modal::Subsessions`.
#[derive(Debug, Clone, Default)]
pub struct TasksTabState {
    /// Tracked background tasks sorted with running tasks first.
    pub tasks: Vec<TaskDescriptor>,
    /// Selected row index inside [`Self::tasks`].
    pub selected: usize,
    /// Task id matching the current output buffer.
    pub output_task_id: Option<String>,
    /// Buffered output tail for the selected task.
    pub output: String,
    /// Byte offset returned by the latest `task/read_output` response.
    pub output_next_offset: u64,
    /// Whether the task output reached EOF.
    pub output_eof: bool,
    /// Whether the server truncated the returned chunk.
    pub output_truncated: bool,
    /// Whether a `task/read_output` request is currently in flight.
    pub output_loading: bool,
    /// Scroll offset (visual line index) into the output detail pane.
    pub output_scroll: usize,
    /// Inline stdin editor active for an interactive running task.
    pub stdin_input: Option<Composer>,
    /// Whether `task/list` is currently in flight.
    pub loading: bool,
    /// Last RPC error shown inline inside the `Tasks` tab.
    pub error: Option<String>,
}

impl TasksTabState {
    /// Construct a `Tasks` tab seeded from the session's live task list.
    pub fn from_tasks(tasks: &[TaskDescriptor], loading: bool) -> Self {
        let mut sorted = tasks.to_vec();
        sort_tasks(&mut sorted);
        Self {
            tasks: sorted,
            loading,
            ..Self::default()
        }
    }

    /// Currently selected task descriptor, if any.
    pub fn selected_task(&self) -> Option<&TaskDescriptor> {
        self.tasks.get(self.selected)
    }

    /// Replace the task list while preserving selection by task id.
    pub fn replace_tasks(&mut self, mut tasks: Vec<TaskDescriptor>) {
        let prev_id = self.selected_task().map(|task| task.id.clone());
        sort_tasks(&mut tasks);
        self.tasks = tasks;
        self.loading = false;
        self.error = None;
        self.selected = prev_id
            .and_then(|id| self.tasks.iter().position(|task| task.id == id))
            .unwrap_or(0)
            .min(self.tasks.len().saturating_sub(1));
    }

    /// Insert or update one live task descriptor while preserving selection.
    pub fn upsert_task(&mut self, task: TaskDescriptor) {
        let prev_id = self.selected_task().map(|item| item.id.clone());
        upsert_task(&mut self.tasks, task);
        self.selected = prev_id
            .and_then(|id| self.tasks.iter().position(|item| item.id == id))
            .unwrap_or(0)
            .min(self.tasks.len().saturating_sub(1));
    }

    /// Reset output preview state for a newly selected task id and mark it loading.
    pub fn begin_output_load(&mut self, task_id: &str) {
        self.output_task_id = Some(task_id.to_string());
        self.output.clear();
        self.output_next_offset = 0;
        self.output_eof = false;
        self.output_truncated = false;
        self.output_loading = true;
        self.output_scroll = 0;
        self.error = None;
    }

    /// Apply a `task/read_output` response if it matches the selected task.
    pub fn apply_output(&mut self, task_id: &str, result: TaskReadOutputResult) {
        if self.output_task_id.as_deref() != Some(task_id) {
            return;
        }
        self.output_loading = false;
        self.output = result.chunk;
        self.output_next_offset = result.next_offset;
        self.output_eof = result.eof;
        self.output_truncated = result.truncated;
        self.error = None;
        let max_scroll = self.output.lines().count().saturating_sub(1);
        self.output_scroll = self.output_scroll.min(max_scroll);
    }
}

/// True when `task` is currently executing.
pub fn task_is_running(task: &TaskDescriptor) -> bool {
    task.state.eq_ignore_ascii_case("running")
}

/// True when `task` accepts `task/stop` (running or queued).
pub fn task_can_stop(task: &TaskDescriptor) -> bool {
    task.state.eq_ignore_ascii_case("running") || task.state.eq_ignore_ascii_case("queued")
}

/// True when `task` accepts inline stdin via `task/send_input`.
pub fn task_can_send_input(task: &TaskDescriptor) -> bool {
    task.interactive && task_is_running(task)
}

fn task_sort_rank(task: &TaskDescriptor) -> u8 {
    if task.state.eq_ignore_ascii_case("running") {
        0
    } else if task.state.eq_ignore_ascii_case("queued") {
        1
    } else {
        2
    }
}

/// Sort tasks with running tasks first, then queued, then finished.
pub fn sort_tasks(tasks: &mut [TaskDescriptor]) {
    tasks.sort_by(|a, b| {
        task_sort_rank(a)
            .cmp(&task_sort_rank(b))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Insert or replace a task descriptor by id, keeping sorted order.
pub fn upsert_task(tasks: &mut Vec<TaskDescriptor>, task: TaskDescriptor) {
    if let Some(existing) = tasks.iter_mut().find(|item| item.id == task.id) {
        *existing = task;
    } else {
        tasks.push(task);
    }
    sort_tasks(tasks);
}

pub(crate) fn task_read_output_effect(
    state: &mut TasksTabState,
    session_id: &str,
) -> Option<Effect> {
    let task_id = state.selected_task()?.id.clone();
    state.begin_output_load(&task_id);
    Some(Effect::TaskReadOutput {
        session_id: session_id.to_string(),
        task_id,
        offset: None,
    })
}

pub(crate) fn tasks_tab_key(
    state: &mut TasksTabState,
    session_id: &str,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    if let Some(composer) = state.stdin_input.as_mut() {
        match action {
            Some(ModalAction::Cancel) => {
                state.stdin_input = None;
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Confirm) => {
                let text = composer.expanded_text();
                state.stdin_input = None;
                let Some(task) = state.selected_task() else {
                    return ModalKeyOutcome::None;
                };
                if text.is_empty() {
                    return ModalKeyOutcome::None;
                }
                let input = if text.ends_with('\n') {
                    text
                } else {
                    format!("{text}\n")
                };
                return ModalKeyOutcome::Effect(Effect::TaskSendInput {
                    session_id: session_id.to_string(),
                    task_id: task.id.clone(),
                    input,
                });
            }
            _ => {
                if !matches!(
                    key.code,
                    crossterm::event::KeyCode::Up | crossterm::event::KeyCode::Down
                ) {
                    composer.handle_edit_key(key, width);
                }
                return ModalKeyOutcome::None;
            }
        }
    }

    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            if state.tasks.is_empty() {
                return ModalKeyOutcome::None;
            }
            let next = move_selection(state.selected, -1, state.tasks.len());
            if next != state.selected {
                state.selected = next;
                return task_read_output_effect(state, session_id)
                    .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            if state.tasks.is_empty() {
                return ModalKeyOutcome::None;
            }
            let next = move_selection(state.selected, 1, state.tasks.len());
            if next != state.selected {
                state.selected = next;
                return task_read_output_effect(state, session_id)
                    .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => task_read_output_effect(state, session_id)
            .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect),
        Some(ModalAction::PageUp) => {
            let max = state.output.lines().count().saturating_sub(1);
            state.output_scroll = state
                .output_scroll
                .saturating_add(MODAL_SCROLL_PAGE)
                .min(max);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            state.output_scroll = state.output_scroll.saturating_sub(MODAL_SCROLL_PAGE);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            state.output_scroll = state.output.lines().count().saturating_sub(1);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            state.output_scroll = 0;
            ModalKeyOutcome::None
        }
        _ => {
            if let Some(ch) = plain_char(key) {
                match ch.to_ascii_lowercase() {
                    'x' => {
                        if let Some(task) = state.selected_task()
                            && task_can_stop(task)
                        {
                            return ModalKeyOutcome::Effect(Effect::TaskStop {
                                session_id: session_id.to_string(),
                                task_id: task.id.clone(),
                                reason: None,
                            });
                        }
                    }
                    'i' => {
                        if let Some(task) = state.selected_task()
                            && task_can_send_input(task)
                        {
                            state.stdin_input = Some(Composer::new());
                        }
                    }
                    'r' => {
                        state.loading = true;
                        return ModalKeyOutcome::Effect(Effect::TaskList {
                            session_id: session_id.to_string(),
                        });
                    }
                    'k' if !state.tasks.is_empty() => {
                        let next = move_selection(state.selected, -1, state.tasks.len());
                        if next != state.selected {
                            state.selected = next;
                            return task_read_output_effect(state, session_id)
                                .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
                        }
                    }
                    'j' if !state.tasks.is_empty() => {
                        let next = move_selection(state.selected, 1, state.tasks.len());
                        if next != state.selected {
                            state.selected = next;
                            return task_read_output_effect(state, session_id)
                                .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
                        }
                    }
                    _ => {}
                }
            }
            ModalKeyOutcome::None
        }
    }
}

impl AppState {
    /// Open the unified inspector directly on the `Tasks` tab, or report an
    /// unsupported hint when the server did not advertise `capabilities.tasks`.
    pub(crate) fn open_tasks_modal(&mut self) -> Vec<Effect> {
        if !self.capabilities.tasks {
            self.status_hint = Some("background tasks not supported by server".to_string());
            return Vec::new();
        }
        let mut effects = self.open_subsessions_modal();
        if let Some(Modal::Subsessions(state)) = self.modals.top_mut() {
            state.active_tab = InspectorTab::Tasks;
            state.tasks_enabled = true;
            state.root_session_id = self.session_id.clone();
            state.tasks = TasksTabState::from_tasks(&self.tasks, true);
            if let Some(read_effect) = task_read_output_effect(&mut state.tasks, &self.session_id) {
                effects.push(read_effect);
            }
        }
        effects.push(Effect::TaskList {
            session_id: self.session_id.clone(),
        });
        effects
    }

    /// Build `TasksTabState` for a newly opened inspector modal.
    pub(super) fn seed_inspector_tasks(&self, modal: &mut SubsessionsModalState) {
        modal.tasks_enabled = self.capabilities.tasks;
        modal.root_session_id = self.session_id.clone();
        modal.tasks = TasksTabState::from_tasks(&self.tasks, false);
    }

    /// Update live task state from `SessionEvent::TaskUpdated`.
    pub(crate) fn apply_task_updated(&mut self, task: TaskDescriptor) {
        upsert_task(&mut self.tasks, task.clone());
        for modal in self.modals.iter_mut() {
            if let Modal::Subsessions(state) = modal {
                state.tasks.upsert_task(task.clone());
            }
        }
    }

    pub(crate) fn apply_task_list_outcome(
        &mut self,
        session_id: &str,
        result: Result<TaskListResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        let mut effects = Vec::new();
        match result {
            Ok(list) => {
                let mut sorted = list.tasks;
                sort_tasks(&mut sorted);
                self.tasks = sorted.clone();
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.tasks.replace_tasks(sorted.clone());
                        if state.active_tab == InspectorTab::Tasks {
                            let selected_id =
                                state.tasks.selected_task().map(|task| task.id.as_str());
                            let selection_changed =
                                selected_id != state.tasks.output_task_id.as_deref();
                            if (selection_changed || !state.tasks.output_loading)
                                && let Some(effect) =
                                    task_read_output_effect(&mut state.tasks, session_id)
                            {
                                effects.push(effect);
                            }
                        }
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.tasks.loading = false;
                        state.tasks.error = Some(message.clone());
                    }
                }
                self.report_error("list tasks", &error);
            }
        }
        effects
    }

    pub(crate) fn apply_task_output_outcome(
        &mut self,
        session_id: &str,
        task_id: &str,
        result: Result<TaskReadOutputResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(output) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.tasks.apply_output(task_id, output.clone());
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal
                        && state.tasks.output_task_id.as_deref() == Some(task_id)
                    {
                        state.tasks.output_loading = false;
                        state.tasks.error = Some(message.clone());
                    }
                }
                self.report_error("read task output", &error);
            }
        }
    }

    pub(crate) fn apply_task_stop_outcome(
        &mut self,
        session_id: &str,
        _task_id: &str,
        result: Result<TaskStopResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        match result {
            Ok(stopped) => {
                if let Some(task) = stopped.task {
                    self.apply_task_updated(task);
                }
                Vec::new()
            }
            Err(error) => {
                let message = error.to_string();
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.tasks.error = Some(message.clone());
                    }
                }
                self.report_error("stop task", &error);
                Vec::new()
            }
        }
    }

    pub(crate) fn apply_task_send_input_outcome(
        &mut self,
        session_id: &str,
        task_id: &str,
        result: Result<TaskSendInputResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        match result {
            Ok(sent) => {
                if !sent.accepted {
                    self.status_hint = Some(format!("task {task_id} rejected input"));
                } else {
                    self.status_hint = Some(format!("sent input to task {task_id}"));
                }
                vec![Effect::TaskReadOutput {
                    session_id: session_id.to_string(),
                    task_id: task_id.to_string(),
                    offset: None,
                }]
            }
            Err(error) => {
                let message = error.to_string();
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.tasks.error = Some(message.clone());
                    }
                }
                self.report_error("send task input", &error);
                Vec::new()
            }
        }
    }
}
