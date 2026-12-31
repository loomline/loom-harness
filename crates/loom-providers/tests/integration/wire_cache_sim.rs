use loom_core::{
    CancellationToken, ContentBlock, Message, ModelParams, ModelRequest, ToolDefinition,
};
use loom_providers::{
    build_anthropic_messages_request_with_cache, build_openai_chat_request,
    build_openai_responses_request,
};
use loom_testing::{WireProviderFormat, simulate_wire_cache};
use serde_json::{Value, json};

const S3_MARKER: &str = "[s3-ephemeral-tail]";

fn stable_system_prompt() -> String {
    let mut prompt = String::from(
        "You are a deterministic agent operating under a four-segment context contract.\n\
         Keep S0 stable across turns. Never rely on mutable plan text inside system prompts.\n",
    );
    for idx in 0..40 {
        prompt.push_str(&format!(
            "Guideline {idx:02}: Preserve prefix stability, verify tool outputs, and keep edits focused.\n"
        ));
    }
    prompt
}

fn base_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_item".into(),
            description:
                "Read a named item by identifier with optional pagination offset and byte limit."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Opaque item identifier"},
                    "offset": {"type": "integer", "description": "Start byte offset"},
                    "limit": {"type": "integer", "description": "Maximum bytes to return"}
                },
                "required": ["id"]
            }),
        },
        ToolDefinition {
            name: "write_item".into(),
            description: "Write updated contents to a named item atomically.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Opaque item identifier"},
                    "content": {"type": "string", "description": "Replacement body"}
                },
                "required": ["id", "content"]
            }),
        },
        ToolDefinition {
            name: "search_index".into(),
            description:
                "Search indexed records using a structured query and optional scope filter.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query string"},
                    "scope": {"type": "string", "description": "Optional scope namespace"},
                    "limit": {"type": "integer", "description": "Maximum hits to return"}
                },
                "required": ["query"]
            }),
        },
        ToolDefinition {
            name: "run_check".into(),
            description: "Execute a verification check and return structured status output.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Verification target name"},
                    "strict": {"type": "boolean", "description": "Fail on warnings"}
                },
                "required": ["target"]
            }),
        },
    ]
}

fn deferred_tool() -> ToolDefinition {
    ToolDefinition {
        name: "inspect_trace".into(),
        description: "Inspect detailed execution trace events for a completed run.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "trace_id": {"type": "string"},
                "tail_lines": {"type": "integer"}
            },
            "required": ["trace_id"]
        }),
    }
}

fn make_request(
    system: &str,
    tools: &[ToolDefinition],
    messages: &[Message],
    step: usize,
    cache_key: &str,
) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: Some(system.to_string()),
        messages: messages.to_vec(),
        ephemeral_tail: vec![Message::user(format!(
            "{S3_MARKER} step={step} est_tokens={} plan_progress={step}/40 next=verify-step-{step}",
            2_000 + step * 320
        ))],
        tools: tools.to_vec(),
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        prompt_cache_key: Some(cache_key.to_string()),
        ..Default::default()
    }
}

fn encode_all(requests: &[ModelRequest]) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let anthropic = requests
        .iter()
        .map(|req| build_anthropic_messages_request_with_cache(req, true).unwrap())
        .collect();
    let openai_chat = requests
        .iter()
        .map(|req| build_openai_chat_request(req).unwrap())
        .collect();
    let openai_responses = requests
        .iter()
        .map(|req| build_openai_responses_request(req).unwrap())
        .collect();
    (anthropic, openai_chat, openai_responses)
}

#[test]
fn forty_step_controlled_trajectory_achieves_ninety_percent_warm_hit_ratio_across_providers() {
    let system = stable_system_prompt();
    let tools = base_tools();
    let cache_key = "session:controlled-40-step";

    let mut history: Vec<Message> = vec![Message::user(
        "Execute the 40-step verification workflow and report results.",
    )];
    let mut requests = Vec::with_capacity(40);

    for step in 0..40 {
        if step > 0 {
            if step % 5 == 0 {
                // Periodically end S2 with a plain Role::User turn so Anthropic
                // exercises BOTH Role::User + S3 and Role::Tool + S3 merging.
                history.push(Message::assistant_text(format!(
                    "Completed milestone before step {step}; ready for follow-up."
                )));
                history.push(Message::user(format!(
                    "Continue with milestone batch {step} and keep checking invariants."
                )));
            } else {
                let call_id = format!("call-{step:02}");
                history.push(Message::assistant(vec![
                    ContentBlock::text(format!("Running check for step {step}.")),
                    ContentBlock::tool_call(
                        call_id.clone(),
                        "run_check",
                        json!({"target": format!("unit-{step:02}"), "strict": true}),
                    ),
                ]));
                history.push(Message::tool_results(vec![ContentBlock::tool_result(
                    call_id,
                    Some("run_check".into()),
                    vec![ContentBlock::text(format!(
                        "step {step:02}: 12 assertions passed, 0 failed; digest=sha256:{step:064x}"
                    ))],
                    false,
                )]));
            }
        }
        requests.push(make_request(&system, &tools, &history, step, cache_key));
    }

    let (anthropic_reqs, chat_reqs, responses_reqs) = encode_all(&requests);

    let anthropic =
        simulate_wire_cache(WireProviderFormat::Anthropic, &anthropic_reqs, &[S3_MARKER]);
    assert_eq!(anthropic.turns.len(), 40);
    assert_eq!(
        anthropic.total_s3_breakpoint_violations, 0,
        "Anthropic must never place cache_control on S3 blocks (even when merged with S2 user/tool messages)"
    );
    for stats in &anthropic.turns {
        assert_eq!(
            stats.breakpoint_positions.len(),
            3,
            "turn {} expected 3 Anthropic breakpoints (tools, system, S2)",
            stats.turn
        );
    }
    assert!(
        anthropic.warm_hit_ratio >= 0.90,
        "Anthropic warm hit ratio {:.4} must be >= 0.90",
        anthropic.warm_hit_ratio
    );

    let chat = simulate_wire_cache(WireProviderFormat::OpenAiChat, &chat_reqs, &[S3_MARKER]);
    assert_eq!(chat.turns.len(), 40);
    assert_eq!(chat.cache_key_changes, 0);
    assert!(
        chat.warm_hit_ratio >= 0.90,
        "OpenAI Chat warm hit ratio {:.4} must be >= 0.90",
        chat.warm_hit_ratio
    );

    let responses = simulate_wire_cache(
        WireProviderFormat::OpenAiResponses,
        &responses_reqs,
        &[S3_MARKER],
    );
    assert_eq!(responses.turns.len(), 40);
    assert_eq!(responses.cache_key_changes, 0);
    assert!(
        responses.warm_hit_ratio >= 0.90,
        "OpenAI Responses warm hit ratio {:.4} must be >= 0.90",
        responses.warm_hit_ratio
    );
}

#[test]
fn sticky_deferred_tool_activation_rewarms_once_and_preserves_prefix_stability() {
    let system = stable_system_prompt();
    let mut tools = base_tools();
    let cache_key = "session:sticky-deferred-tool";

    let mut history = vec![Message::user("Start investigation with base tools.")];
    let mut requests = Vec::with_capacity(20);

    for step in 0..20 {
        if step == 8 {
            // Tail-append newly activated deferred tool and keep it sticky.
            tools.push(deferred_tool());
        }
        if step > 0 {
            let call_id = format!("sticky-{step:02}");
            let tool_name = if step >= 8 {
                "inspect_trace"
            } else {
                "read_item"
            };
            let args = if step >= 8 {
                json!({"trace_id": format!("tr-{step}"), "tail_lines": 50})
            } else {
                json!({"id": format!("doc-{step}")})
            };
            history.push(Message::assistant(vec![ContentBlock::tool_call(
                call_id.clone(),
                tool_name,
                args,
            )]));
            history.push(Message::tool_results(vec![ContentBlock::tool_result(
                call_id,
                Some(tool_name.into()),
                vec![ContentBlock::text(format!(
                    "result for step {step}: ok (payload={:040})",
                    step
                ))],
                false,
            )]));
        }
        requests.push(make_request(&system, &tools, &history, step, cache_key));
    }

    let (anthropic_reqs, chat_reqs, responses_reqs) = encode_all(&requests);

    let anthropic =
        simulate_wire_cache(WireProviderFormat::Anthropic, &anthropic_reqs, &[S3_MARKER]);
    assert_eq!(anthropic.total_s3_breakpoint_violations, 0);
    // Turns after the single activation re-warm (steps 9..20) remain > 0.90.
    let (post_cached, post_total) = anthropic.turns[9..]
        .iter()
        .fold((0usize, 0usize), |(c, t), s| {
            (c + s.cached_units, t + s.total_prefix_units)
        });
    let post_ratio = post_cached as f64 / post_total as f64;
    assert!(
        post_ratio >= 0.90,
        "Anthropic post-activation hit ratio {post_ratio:.4} must be >= 0.90"
    );

    for (name, format, wire) in [
        ("OpenAI Chat", WireProviderFormat::OpenAiChat, &chat_reqs),
        (
            "OpenAI Responses",
            WireProviderFormat::OpenAiResponses,
            &responses_reqs,
        ),
    ] {
        let report = simulate_wire_cache(format, wire, &[S3_MARKER]);
        assert_eq!(
            report.cache_key_changes, 0,
            "{name} cache key must stay stable"
        );
        // On activation turn 8, system + initial tools still match the prior prefix.
        assert!(
            report.turns[8].cached_units > 0,
            "{name} must keep S0 system and initial tools cached on tail-append activation"
        );
        let (post_c, post_t) = report.turns[9..]
            .iter()
            .fold((0usize, 0usize), |(c, t), s| {
                (c + s.cached_units, t + s.total_prefix_units)
            });
        let ratio = post_c as f64 / post_t as f64;
        assert!(
            ratio >= 0.90,
            "{name} post-activation hit ratio {ratio:.4} must be >= 0.90"
        );
    }
}

#[test]
fn compaction_epoch_switch_preserves_cache_key_and_s0_prefix_reuse() {
    let system = stable_system_prompt();
    let tools = base_tools();
    // Session-scoped key must NOT change across compaction epochs.
    let cache_key = "session:compaction-epoch-stable";

    let mut history = vec![Message::user("Initial task before compaction.")];
    let mut requests = Vec::with_capacity(16);

    for step in 0..16 {
        if step == 8 {
            // Simulate durable compaction epoch switch: replace older S2 history
            // with S1 structured summary + kept suffix, keeping S0 & cache key intact.
            history = vec![
                Message::user(
                    "[compaction summary]\n## Progress\nCompleted steps 1..7.\n## Recovery Handles\nblob:0000",
                ),
                Message::user("Continue with post-compaction work."),
            ];
        } else if step > 0 {
            let call_id = format!("compact-{step:02}");
            history.push(Message::assistant(vec![ContentBlock::tool_call(
                call_id.clone(),
                "read_item",
                json!({"id": format!("item-{step}")}),
            )]));
            history.push(Message::tool_results(vec![ContentBlock::tool_result(
                call_id,
                Some("read_item".into()),
                vec![ContentBlock::text(format!("item-{step} body"))],
                false,
            )]));
        }
        requests.push(make_request(&system, &tools, &history, step, cache_key));
    }

    let (anthropic_reqs, chat_reqs, responses_reqs) = encode_all(&requests);

    let anthropic =
        simulate_wire_cache(WireProviderFormat::Anthropic, &anthropic_reqs, &[S3_MARKER]);
    assert_eq!(anthropic.total_s3_breakpoint_violations, 0);
    // On compaction turn 8, Anthropic still hits the tools + system S0 breakpoint.
    assert_eq!(
        anthropic.turns[8].cached_units, anthropic.turns[8].breakpoint_positions[1],
        "Anthropic must keep S0 (tools + system) cached across compaction epoch switch"
    );

    let chat = simulate_wire_cache(WireProviderFormat::OpenAiChat, &chat_reqs, &[S3_MARKER]);
    assert_eq!(
        chat.cache_key_changes, 0,
        "OpenAI Chat prompt_cache_key must not change across compaction epochs"
    );
    assert!(
        chat.turns[8].cached_units > 0,
        "OpenAI Chat must keep S0 cached across compaction epoch switch"
    );

    let responses = simulate_wire_cache(
        WireProviderFormat::OpenAiResponses,
        &responses_reqs,
        &[S3_MARKER],
    );
    assert_eq!(
        responses.cache_key_changes, 0,
        "OpenAI Responses prompt_cache_key must not change across compaction epochs"
    );
    assert!(
        responses.turns[8].cached_units > 0,
        "OpenAI Responses must keep S0 cached across compaction epoch switch"
    );
}

#[test]
fn forty_step_unified_trajectory_covers_sticky_tools_microcompact_and_durable_compaction() {
    let system = stable_system_prompt();
    let mut tools = base_tools();
    let cache_key = "session:unified-40-step-lifecycle";

    let mut history: Vec<Message> = vec![Message::user(
        "Execute the 40-step unified lifecycle trajectory with sticky tools, microcompact, and compaction.",
    )];
    let mut requests = Vec::with_capacity(40);

    // Epoch transition steps on one 40-step trajectory:
    // - step 10: sticky deferred tool tail-append (`inspect_trace`)
    // - step 20: microcompact epoch (compacts older read tool results in place with recovery handles)
    // - step 30: durable compaction epoch (replaces S1+S2 with structured summary + kept suffix)
    let transition_steps = [0usize, 10, 20, 30];

    for step in 0..40 {
        if step == 10 {
            tools.push(deferred_tool());
        } else if step == 20 {
            // Simulate microcompact epoch: compact older tool results into
            // compact handle-backed placeholders while keeping recent batches.
            for msg in history.iter_mut().take(12) {
                if msg.role == loom_core::Role::Tool {
                    for block in &mut msg.content {
                        if let ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } = block
                        {
                            *content = vec![ContentBlock::text(format!(
                                "[microcompacted tool_result {tool_call_id}; recover via entry:{tool_call_id}]"
                            ))];
                        }
                    }
                }
            }
        } else if step == 30 {
            // Simulate durable compaction epoch: replace history with S1 summary + kept suffix.
            history = vec![
                Message::user(
                    "[compaction summary]\n## Progress\nCompleted steps 1..29.\n\
                     ## Failed Approaches & Error Evidence\nNone.\n\
                     ## Recovery Handles\nentry:call-01",
                ),
                Message::user("Continue post-compaction verification steps."),
            ];
        }

        if step > 0 && step != 30 {
            let call_id = format!("uni-{step:02}");
            let tool_name = if step >= 10 && step % 3 == 0 {
                "inspect_trace"
            } else {
                "read_item"
            };
            let args = if tool_name == "inspect_trace" {
                json!({"trace_id": format!("tr-{step:02}"), "tail_lines": 25})
            } else {
                json!({"id": format!("doc-{step:02}")})
            };
            history.push(Message::assistant(vec![
                ContentBlock::text(format!("Step {step} executing {tool_name}.")),
                ContentBlock::tool_call(call_id.clone(), tool_name, args),
            ]));
            history.push(Message::tool_results(vec![ContentBlock::tool_result(
                call_id,
                Some(tool_name.into()),
                vec![ContentBlock::text(format!(
                    "step {step:02} ok: payload={}",
                    "P".repeat(160)
                ))],
                false,
            )]));
        }

        requests.push(make_request(&system, &tools, &history, step, cache_key));
    }

    let (anthropic_reqs, chat_reqs, responses_reqs) = encode_all(&requests);

    let anthropic =
        simulate_wire_cache(WireProviderFormat::Anthropic, &anthropic_reqs, &[S3_MARKER]);
    assert_eq!(anthropic.turns.len(), 40);
    assert_eq!(anthropic.total_s3_breakpoint_violations, 0);
    for stats in &anthropic.turns {
        assert_eq!(
            stats.breakpoint_positions.len(),
            3,
            "turn {} expected 3 Anthropic breakpoints (tools, system, S2)",
            stats.turn
        );
    }
    // Microcompact (turn 20) and durable compaction (turn 30) both keep S0
    // (tools + system) cached at breakpoint_positions[1].
    for epoch_turn in [20usize, 30] {
        assert_eq!(
            anthropic.turns[epoch_turn].cached_units,
            anthropic.turns[epoch_turn].breakpoint_positions[1],
            "Anthropic turn {epoch_turn} must keep S0 (tools + system) cached across epoch switch"
        );
    }

    let steady_ratio = |turns: &[loom_testing::TurnCacheStats]| -> f64 {
        let (cached, total) = turns
            .iter()
            .filter(|t| !transition_steps.contains(&t.turn))
            .fold((0usize, 0usize), |(c, tot), s| {
                (c + s.cached_units, tot + s.total_prefix_units)
            });
        cached as f64 / total as f64
    };

    let anth_steady = steady_ratio(&anthropic.turns);
    assert!(
        anth_steady >= 0.90,
        "Anthropic steady-step warm hit ratio {anth_steady:.4} must be >= 0.90"
    );

    for (name, format, wire) in [
        ("OpenAI Chat", WireProviderFormat::OpenAiChat, &chat_reqs),
        (
            "OpenAI Responses",
            WireProviderFormat::OpenAiResponses,
            &responses_reqs,
        ),
    ] {
        let report = simulate_wire_cache(format, wire, &[S3_MARKER]);
        assert_eq!(report.turns.len(), 40);
        assert_eq!(
            report.cache_key_changes, 0,
            "{name} prompt_cache_key must stay constant across sticky activation, microcompact, and compaction"
        );
        for transition in [10usize, 20, 30] {
            assert!(
                report.turns[transition].cached_units > 0,
                "{name} turn {transition} must reuse cached S0 prefix across transition"
            );
        }
        let ratio = steady_ratio(&report.turns);
        assert!(
            ratio >= 0.90,
            "{name} steady-step warm hit ratio {ratio:.4} must be >= 0.90"
        );
    }
}
