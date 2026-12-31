use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{Message, Usage};
use loom_session::{
    EntryKind, FileSessionStore, ModelUsageTotals, Session, SessionEntry, SessionStore,
    latest_usage, record_usage, usage_totals,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-usage-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

fn usage_entry(id: &str, parent: Option<&str>, value: Usage) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Usage {
            usage: value,
            model: None,
            origin: loom_session::UsageOrigin::Main,
        },
    )
}

#[test]
fn latest_usage_is_none_on_empty_session() {
    let session = Session::empty("s");
    assert_eq!(latest_usage(&session).unwrap(), None);
}

#[test]
fn latest_usage_reads_last_usage_on_current_path_only() {
    let entries = vec![
        SessionEntry::new(
            "u1",
            None,
            EntryKind::Message {
                message: Message::user("q"),
            },
        ),
        usage_entry("g1", Some("u1"), usage(10, 1)),
        usage_entry("g2", Some("g1"), usage(20, 2)),
        // Sibling branch usage that is not on the current path.
        SessionEntry::new(
            "u2",
            Some("u1".to_string()),
            EntryKind::Message {
                message: Message::user("other branch"),
            },
        ),
        usage_entry("g3", Some("u2"), usage(999, 999)),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let other_branch = Session::from_entries("s", session.entries.clone(), Some("g3".to_string()));
    assert_eq!(latest_usage(&other_branch).unwrap(), Some(usage(999, 999)));
}

#[test]
fn latest_usage_resets_at_latest_compaction() {
    let entries = vec![
        usage_entry("g1", None, usage(100, 10)),
        SessionEntry::new(
            "c1",
            Some("g1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "g1".to_string(),
                tokens_before: Some(100),
                first_kept_entry_id: None,
            },
        ),
        usage_entry("g2", Some("c1"), usage(20, 2)),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let stale = Session::from_entries("s", session.entries[..2].to_vec(), Some("c1".to_string()));
    assert_eq!(latest_usage(&stale).unwrap(), None);
}

#[test]
fn record_usage_appends_entry_with_model_and_updates_leaf() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let first = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("hi"),
            },
        )
        .unwrap();

    let value = Usage {
        input_tokens: 42,
        output_tokens: 7,
        cache_read_input_tokens: Some(5),
        cache_creation_input_tokens: Some(3),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: Some(2),
    };
    let entry = record_usage(&store, &id, &value, Some("claude")).unwrap();
    assert_eq!(entry.parent_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(
        entry.kind,
        EntryKind::Usage {
            usage: value,
            model: Some("claude".to_string()),
            origin: loom_session::UsageOrigin::Main,
        }
    );

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(entry.id.as_str()));
    assert_eq!(latest_usage(&loaded).unwrap(), Some(value));

    let anonymous = record_usage(&store, &id, &usage(1, 2), None).unwrap();
    let loaded = store.load(&id).unwrap();
    assert_eq!(
        anonymous.kind,
        EntryKind::Usage {
            usage: usage(1, 2),
            model: None,
            origin: loom_session::UsageOrigin::Main,
        }
    );
    assert_eq!(latest_usage(&loaded).unwrap(), Some(usage(1, 2)));
}

fn model_usage_entry(
    id: &str,
    parent: Option<&str>,
    value: Usage,
    model: Option<&str>,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Usage {
            usage: value,
            model: model.map(str::to_string),
            origin: loom_session::UsageOrigin::Main,
        },
    )
}

#[test]
fn usage_totals_is_empty_without_usage_entries() {
    let session = Session::empty("s");
    assert_eq!(usage_totals(&session).unwrap(), vec![]);
}

#[test]
fn legacy_usage_json_without_origin_deserializes_as_main() {
    let line = r#"{"id":"g1","parentId":null,"v":2,"type":"usage","usage":{"input_tokens":10,"output_tokens":5},"model":"m1"}"#;
    let parsed = loom_session::parse_entry_line(line).unwrap();
    let loom_session::ParsedLine::Entry(entry) = parsed else {
        panic!("expected entry");
    };
    assert_eq!(
        entry.kind,
        EntryKind::Usage {
            usage: usage(10, 5),
            model: Some("m1".to_string()),
            origin: loom_session::UsageOrigin::Main,
        }
    );
}

#[test]
fn auxiliary_usage_is_excluded_from_latest_usage_and_model_but_included_in_totals() {
    let main_usage = usage(120, 15);
    let aux_usage = Usage {
        input_tokens: 9_999,
        output_tokens: 400,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let entries = vec![
        SessionEntry::new(
            "g1",
            None,
            EntryKind::Usage {
                usage: main_usage,
                model: Some("main-model".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        ),
        SessionEntry::new(
            "g2",
            Some("g1".to_string()),
            EntryKind::Usage {
                usage: aux_usage,
                model: Some("aux-model".to_string()),
                origin: loom_session::UsageOrigin::Auxiliary {
                    job_id: Some("job-1".to_string()),
                },
            },
        ),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(latest_usage(&session).unwrap(), Some(main_usage));
    assert_eq!(
        loom_session::latest_usage_model(&session).unwrap(),
        Some("main-model".to_string())
    );
    let totals = usage_totals(&session).unwrap();
    assert_eq!(totals.len(), 2);
    assert_eq!(totals[0].model.as_deref(), Some("aux-model"));
    assert_eq!(totals[0].input_tokens, 9_999);
    assert_eq!(totals[1].model.as_deref(), Some("main-model"));
    assert_eq!(totals[1].input_tokens, 120);
}

#[test]
fn cache_miss_tracker_respects_noise_floor_dilution_and_sticky_flag() {
    let mut tracker = loom_session::CacheMissTracker::new();
    // Provider never reports cache fields: sticky flag stays false, no misses.
    let no_cache = Usage {
        input_tokens: 10_000,
        output_tokens: 10,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(tracker.record_main(&no_cache), 0);
    assert!(!tracker.reported_cache);
    assert_eq!(tracker.record_main(&no_cache), 0);
    assert_eq!(tracker.snapshot().missed_cache_tokens, None);

    // First cache-reporting call turns sticky flag on.
    let first_cached = Usage {
        input_tokens: 2_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(18_000),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(tracker.record_main(&first_cached), 0);
    assert!(tracker.reported_cache);

    // Denominator dilution: new tokens added, entire previous prompt (20k) retained.
    let diluted = Usage {
        input_tokens: 15_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(20_000),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(tracker.record_main(&diluted), 0);
    assert_eq!(tracker.snapshot().missed_cache_tokens, Some(0));
    assert_eq!(tracker.snapshot().prev_prompt_tokens, Some(20_000));

    // Alignment jitter within noise floor (1024 tokens) is ignored.
    let jitter = Usage {
        input_tokens: 1_024,
        output_tokens: 50,
        cache_read_input_tokens: Some(33_976),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(tracker.record_main(&jitter), 0);
    assert_eq!(tracker.snapshot().missed_cache_tokens, Some(0));

    // True miss when sticky reported_cache is true even with cache_read == 0.
    let full_miss = Usage {
        input_tokens: 35_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(tracker.record_main(&full_miss), 35_000);
    assert_eq!(tracker.snapshot().missed_cache_tokens, Some(35_000));
    assert_eq!(tracker.snapshot().session_missed_cache_tokens, 35_000);
}

#[test]
fn cache_usage_telemetry_resets_on_compaction_and_branch_summary_not_model_change() {
    let cached = |input, read| Usage {
        input_tokens: input,
        output_tokens: 10,
        cache_read_input_tokens: Some(read),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let entries = vec![
        SessionEntry::new(
            "g1",
            None,
            EntryKind::Usage {
                usage: cached(30_000, 0),
                model: Some("model-a".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        ),
        // Auxiliary job must not affect cache miss tracker.
        SessionEntry::new(
            "aux",
            Some("g1".to_string()),
            EntryKind::Usage {
                usage: cached(1_000, 0),
                model: Some("aux".to_string()),
                origin: loom_session::UsageOrigin::Auxiliary {
                    job_id: Some("j1".to_string()),
                },
            },
        ),
        // ModelChange must NOT reset prev_prompt_tokens so model-switch miss stays visible.
        SessionEntry::new(
            "mc",
            Some("aux".to_string()),
            EntryKind::ModelChange {
                model: "model-b".to_string(),
                provider: None,
            },
        ),
        SessionEntry::new(
            "g2",
            Some("mc".to_string()),
            EntryKind::Usage {
                usage: cached(28_000, 2_000),
                model: Some("model-b".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        ),
        SessionEntry::new(
            "c1",
            Some("g2".to_string()),
            EntryKind::Compaction {
                summary: "sum".to_string(),
                replaces_up_to: "g2".to_string(),
                tokens_before: Some(30_000),
                first_kept_entry_id: None,
            },
        ),
        SessionEntry::new(
            "g3",
            Some("c1".to_string()),
            EntryKind::Usage {
                usage: cached(5_000, 0),
                model: Some("model-b".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        ),
    ];
    let session = Session::from_entries("s", entries, Some("g3".to_string()));
    let tel = loom_session::cache_usage_telemetry(&session).unwrap();
    // Wait: g1 had cache_read=0 & cache_write=0 (reported_cache still false until g2!).
    // So g2 turns reported_cache on with prev=30k, curr=30k, read=2k -> missed=28k!
    assert_eq!(tel.session_missed_cache_tokens, 28_000);
    // Compaction reset prev_prompt_tokens before g3 so g3 has no previous baseline.
    assert_eq!(tel.prev_prompt_tokens, None);
    assert_eq!(tel.missed_cache_tokens, None);

    // BranchSummary also resets prev_prompt_tokens.
    let mut entries2 = session.entries.clone();
    entries2.push(SessionEntry::new(
        "bs",
        Some("g3".to_string()),
        EntryKind::BranchSummary {
            summary: "branch".to_string(),
            from_leaf: None,
        },
    ));
    entries2.push(SessionEntry::new(
        "g4",
        Some("bs".to_string()),
        EntryKind::Usage {
            usage: cached(4_000, 0),
            model: Some("model-b".to_string()),
            origin: loom_session::UsageOrigin::Main,
        },
    ));
    let session2 = Session::from_entries("s", entries2, Some("g4".to_string()));
    let tel2 = loom_session::cache_usage_telemetry(&session2).unwrap();
    assert_eq!(tel2.session_missed_cache_tokens, 28_000);
    assert_eq!(tel2.prev_prompt_tokens, None);
}

#[test]
fn cache_miss_tracker_preserves_latest_prompt_baseline_across_resume() {
    let turn1 = Usage {
        input_tokens: 0,
        output_tokens: 50,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(100_000),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let entries = vec![model_usage_entry("g1", None, turn1, Some("claude"))];
    let session = Session::from_entries("s", entries, Some("g1".to_string()));

    // Snapshot after 1 turn has no prior-call baseline, while the live tracker
    // MUST hold 100k as `prev_prompt_tokens` so a resumed Turn 2 miss is caught.
    let mut tracker = loom_session::cache_miss_tracker(&session).unwrap();
    assert!(tracker.reported_cache);
    assert_eq!(tracker.prev_prompt_tokens, 100_000);
    assert_eq!(tracker.snapshot().prev_prompt_tokens, None);

    let turn2_full_miss = Usage {
        input_tokens: 105_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let missed = tracker.record_main(&turn2_full_miss);
    assert_eq!(missed, 100_000);
    assert_eq!(tracker.snapshot().prev_prompt_tokens, Some(100_000));
    assert_eq!(tracker.snapshot().missed_cache_tokens, Some(100_000));
    assert_eq!(tracker.prev_prompt_tokens, 105_000);
}

#[test]
fn usage_totals_groups_by_model_ordered_with_none_first() {
    let zombie = Usage {
        input_tokens: 1,
        output_tokens: 2,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: Some(3),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let b = Usage {
        input_tokens: 10,
        output_tokens: 20,
        cache_read_input_tokens: Some(5),
        cache_creation_input_tokens: Some(7),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: Some(6),
    };
    let a = Usage {
        input_tokens: 100,
        output_tokens: 200,
        cache_read_input_tokens: Some(50),
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let entries = vec![
        model_usage_entry("g1", None, b, Some("model-b")),
        model_usage_entry("g2", Some("g1"), a, Some("model-a")),
        model_usage_entry("g3", Some("g2"), zombie, None),
        model_usage_entry("g4", Some("g3"), b, Some("model-b")),
    ];
    let session = Session::from_entries("s", entries, Some("g4".to_string()));
    let totals = usage_totals(&session).unwrap();
    assert_eq!(
        totals,
        vec![
            ModelUsageTotals {
                model: None,
                input_tokens: 1,
                output_tokens: 2,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 3,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                reasoning_tokens: None,
            },
            ModelUsageTotals {
                model: Some("model-a".to_string()),
                input_tokens: 100,
                output_tokens: 200,
                cache_read_input_tokens: 50,
                cache_creation_input_tokens: 0,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                reasoning_tokens: None,
            },
            ModelUsageTotals {
                model: Some("model-b".to_string()),
                input_tokens: 20,
                output_tokens: 40,
                cache_read_input_tokens: 10,
                cache_creation_input_tokens: 14,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                reasoning_tokens: Some(12),
            },
        ]
    );
}

#[test]
fn usage_totals_covers_compaction_history_but_only_current_branch() {
    let entries = vec![
        model_usage_entry("g1", None, usage(100, 10), Some("model-a")),
        SessionEntry::new(
            "c1",
            Some("g1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "g1".to_string(),
                tokens_before: Some(100),
                first_kept_entry_id: None,
            },
        ),
        model_usage_entry("g2", Some("c1"), usage(20, 2), Some("model-a")),
        // Sibling branch usage that is not on the current path.
        model_usage_entry("g3", Some("c1"), usage(999, 999), Some("model-a")),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(
        usage_totals(&session).unwrap(),
        vec![ModelUsageTotals {
            model: Some("model-a".to_string()),
            input_tokens: 120,
            output_tokens: 12,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            reasoning_tokens: None,
        }]
    );
}
