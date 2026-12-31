use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{AgentInput, CancellationToken, ContentBlock, LoomError, MediaKind, MediaSource};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, SubagentDefinition, SubagentLimits, SubagentProgress,
    SubagentRuntime, TaskSpawner, is_agent_input_empty, split_agent_input,
};

struct InlineSpawner;

impl TaskSpawner for InlineSpawner {
    fn spawn(&self, task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>) {
        tokio::spawn(task);
    }
}

struct RecordingLauncher;

#[async_trait]
impl ChildSessionLauncher for RecordingLauncher {
    async fn spawn_child(&self, _spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: "child-media-1".to_string(),
            mode: ChildSessionMode::Fresh,
        })
    }
}

#[derive(Default)]
struct RecordingRunner {
    steered_inputs: Mutex<Vec<AgentInput>>,
    resumed_specs: Mutex<Vec<ChildRunSpec>>,
    gate: tokio::sync::Notify,
    block_initial: std::sync::atomic::AtomicBool,
    started: tokio::sync::Notify,
}

#[async_trait]
impl ChildAgentRunner for RecordingRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if self.block_initial.load(std::sync::atomic::Ordering::SeqCst) {
            self.started.notify_waiters();
            tokio::select! {
                _ = self.gate.notified() => {}
                _ = cancel.cancelled() => return Err(LoomError::cancel()),
            }
        }
        Ok(ChildRunResult::new("initial done"))
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.resumed_specs.lock().unwrap().push(spec);
        Ok(ChildRunResult::new("resumed done"))
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        panic!("text-only steer_child must not be called when steer_child_input is implemented");
    }

    fn steer_child_input(
        &self,
        _child_session_id: &str,
        input: &AgentInput,
    ) -> Result<bool, LoomError> {
        self.steered_inputs.lock().unwrap().push(input.clone());
        Ok(true)
    }
}

fn sample_media_block() -> ContentBlock {
    ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Base64 {
            data: "iVBORw0KGgo=".to_string(),
        },
        name: Some("shot.png".to_string()),
    }
}

#[test]
fn split_and_agent_input_helpers_preserve_media_blocks() {
    let media = sample_media_block();
    let media_only = AgentInput::new(vec![media.clone()]);
    assert!(!is_agent_input_empty(&media_only));
    let (text, extra) = split_agent_input(&media_only);
    assert!(text.is_empty());
    assert_eq!(extra, vec![media.clone()]);

    let empty = AgentInput::text("   ");
    assert!(is_agent_input_empty(&empty));

    let spec = ChildRunSpec::new("c1", SubagentDefinition::named("worker"), 1, "", 4, None)
        .with_extra_content(vec![media.clone()]);
    let assembled = spec.agent_input_with_prompt(String::new());
    assert_eq!(assembled.content, vec![media.clone()]);

    let with_text = spec.agent_input_with_prompt("look here".to_string());
    assert_eq!(
        with_text.content,
        vec![ContentBlock::text("look here"), media]
    );
}

#[tokio::test]
async fn send_and_queue_agent_input_forward_media_to_steer_and_resume() {
    let runtime = SubagentRuntime::with_spawner(SubagentLimits::default(), Arc::new(InlineSpawner));
    let runner = Arc::new(RecordingRunner::default());
    runner
        .block_initial
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let spec = ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh);
    let definition = SubagentDefinition::named("worker");
    let sink: loom_subagent::ChildNotificationSink = Arc::new(|_| {});
    let handle = runtime
        .delegate_background(
            Arc::new(RecordingLauncher),
            runner.clone(),
            spec,
            "start",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .expect("spawn child");

    runner.started.notified().await;

    let media = sample_media_block();
    let steer_input = AgentInput::new(vec![ContentBlock::text("check image"), media.clone()]);
    runtime
        .send_agent_input_with_outcome(&handle.child_session_id, steer_input.clone())
        .expect("steer media input");
    assert_eq!(*runner.steered_inputs.lock().unwrap(), vec![steer_input]);

    // Queue a media-only follow-up while the initial run is active; when the
    // initial run finishes, resume_child must receive the media in extra_content.
    let queued_media_only = AgentInput::new(vec![media.clone()]);
    runtime
        .queue_agent_input_with_outcome(&handle.child_session_id, queued_media_only)
        .expect("queue media-only input");

    runner.gate.notify_waiters();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if !runner.resumed_specs.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("resume_child invoked with queued media");

    let resumed = runner.resumed_specs.lock().unwrap().clone();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].prompt, "");
    assert_eq!(resumed[0].extra_content, vec![media]);
}
