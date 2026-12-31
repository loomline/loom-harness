use std::sync::Arc;

use loom_core::{ExecutionRef, Message, ModelEvent, ModelParams, TraceContext};
use loom_runtime::ProviderSummarizer;
use loom_session::Summarizer;
use loom_testing::ScriptedProvider;

#[tokio::test]
async fn provider_summarizer_propagates_execution_lineage_and_trace() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("summary 1"))],
        vec![ModelEvent::Message(Message::assistant_text("summary 2"))],
    ]));
    let exec = ExecutionRef::new("sess-sum", "runtime", "inv-sum").with_branch(Some("branch-sum"));
    let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let trace = TraceContext::new()
        .with_traceparent(tp)
        .expect("valid traceparent");
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default())
        .with_execution(exec)
        .with_trace(trace);

    let messages = vec![Message::user("hello")];
    assert_eq!(summarizer.summarize(&messages).await.unwrap(), "summary 1");
    assert_eq!(summarizer.summarize(&messages).await.unwrap(), "summary 2");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].attempt.execution.session_id, "sess-sum");
    assert_eq!(
        requests[0].attempt.execution.branch_id.as_deref(),
        Some("branch-sum")
    );
    assert_eq!(requests[0].attempt.execution.agent_id, "runtime");
    assert_eq!(requests[0].attempt.execution.invocation_id, "inv-sum");
    assert_eq!(requests[0].attempt.model_call_id, "inv-sum-summary-1");
    assert_eq!(requests[1].attempt.model_call_id, "inv-sum-summary-2");
    assert_eq!(requests[0].attempt.trace.traceparent.as_deref(), Some(tp));
}
