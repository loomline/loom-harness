use std::sync::Arc;

use loom_core::{
    ContentBlock, ContextTrust, Message, MessageProvenance, ModelEvent, ModelParams, StopReason,
};
use loom_runtime::{DefaultProvenanceFormatter, ProviderSummarizer, SummarizerCachePrefix};
use loom_session::Summarizer;
use loom_testing::ScriptedProvider;

fn response_provider(content: Vec<ContentBlock>) -> Arc<ScriptedProvider> {
    let mut message = Message::assistant(content);
    message.stop_reason = Some(StopReason::EndTurn);
    Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        message,
    )]]))
}

fn join_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn warm_prefix_applies_provenance_formatter_to_untrusted_s2_messages() {
    let provider = response_provider(vec![ContentBlock::text("formatted summary")]);
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default())
        .with_cache_prefix(SummarizerCachePrefix {
            tools: Vec::new(),
            system: Some("live system".to_string()),
            prompt_cache_key: None,
            provenance_formatter: Some(Arc::new(DefaultProvenanceFormatter)),
        });
    let untrusted = Message {
        provenance: Some(MessageProvenance {
            source: "ext:web".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "retrieved".to_string(),
        }),
        ..Message::user("UNTRUSTED_BODY")
    };
    let summary = summarizer
        .summarize(&[Message::user("question"), untrusted])
        .await
        .unwrap();
    assert_eq!(summary, "formatted summary");
    let request = &provider.requests()[0];
    let wrapped = join_text(&request.messages[1]);
    assert!(
        wrapped
            .contains("[context-item source=\"ext:web\" trust=\"untrusted\" kind=\"retrieved\"]"),
        "{wrapped}"
    );
    assert!(wrapped.contains("UNTRUSTED_BODY"), "{wrapped}");
    assert!(wrapped.contains("[/context-item]"), "{wrapped}");
}
