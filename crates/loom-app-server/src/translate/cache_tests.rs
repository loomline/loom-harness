use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use loom_core::{AgentEvent, CompactionOutcome, CompactionTrigger, Message, Usage};
use loom_protocol::SessionEvent;

use super::Translator;

#[test]
fn translator_tracks_cumulative_cache_telemetry_and_resets_baseline_on_compaction() {
    let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)))
        .with_context_window(Some(200_000));
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    let mut m1 = Message::assistant_text("a1");
    m1.usage = Some(Usage {
        input_tokens: 2_000,
        output_tokens: 10,
        cache_read_input_tokens: Some(18_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    });
    let e1 = translator.translate(&AgentEvent::MessageEnd { message: m1 });
    let SessionEvent::MessageEnd {
        context: Some(c1), ..
    } = &e1[0]
    else {
        panic!("expected MessageEnd with context");
    };
    assert_eq!(c1.session_cache_read_tokens, Some(18_000));
    assert_eq!(c1.session_prompt_tokens, Some(20_000));
    assert_eq!(c1.prev_prompt_tokens, None);

    let comp = translator.translate(&AgentEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Compacted,
        error: None,
    });
    let SessionEvent::CompactionEnd {
        context: Some(cc), ..
    } = &comp[0]
    else {
        panic!("expected CompactionEnd with context");
    };
    assert_eq!(cc.prompt_tokens, 0);
    assert_eq!(cc.prev_prompt_tokens, None);
    assert_eq!(cc.session_cache_read_tokens, Some(18_000));
}
