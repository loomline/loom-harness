use super::*;

#[tokio::test]
async fn resume_cancels_abandoned_jobs_and_hydrates_terminal_history() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let initial = session_with_provider(&workspace, test_config(), empty_provider());
    let session_id = initial.session_id().to_string();
    let store = initial.store();
    drop(initial);
    let branch = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();

    let orphan = job_info(
        &session_id,
        "job-orphan",
        Some(branch.id.clone()),
        JobStatus::Pending,
    );
    append_durable_job(store.as_ref(), &session_id, &orphan);
    let malformed_entry = store
        .append(
            &session_id,
            EntryKind::Custom {
                namespace: Some("loom:jobs".to_string()),
                data: json!({"record": "job", "job_id": 7, "broken": true}),
            },
        )
        .unwrap();
    let done = JobInfo {
        status: JobStatus::Completed,
        result: Some(Message::assistant_text("done")),
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-done",
            Some(branch.id.clone()),
            JobStatus::Completed,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &done);
    let cancelled = JobInfo {
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-cancelled",
            Some(branch.id.clone()),
            JobStatus::Cancelled,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &cancelled);
    let failed = JobInfo {
        status: JobStatus::Failed,
        error: Some(LoomError::new(ErrorKind::Upstream, "boom")),
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-failed",
            Some(branch.id.clone()),
            JobStatus::Failed,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &failed);
    assert!(
        store
            .load(&session_id)
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry.id == malformed_entry.id),
        "malformed record stays in the session log"
    );
    let mut session = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        empty_provider(),
    )
    .unwrap();
    let orphan_records = durable_job_records_for_id(&session, "job-orphan");
    assert_eq!(orphan_records.len(), 2, "{orphan_records:?}");
    assert_eq!(orphan_records[0]["status"], "started");
    assert_eq!(orphan_records[1]["status"], "cancelled");
    // Recovery binds idempotency to the last non-job branch entry so a later
    // submit with the same key after resume still finds this record.
    assert_eq!(orphan_records[1]["branch"], branch.id);
    assert_eq!(orphan_records[1]["reason"], "resumed");
    assert!(orphan_records[1].get("result").is_none());
    assert!(orphan_records[1].get("error").is_none());

    let output = session
        .run_command("job_status", "job-orphan")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");
    let output = session.run_command("job_status", "job-done").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "completed");
    assert_eq!(fields[8], "result");
    assert_eq!(fields[9], "no_error");
    let output = session
        .run_command("job_status", "job-failed")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "failed");
    assert_eq!(fields[9], "upstream");
    assert_eq!(
        session.run_command("job_status", "missing").await.unwrap(),
        "nil"
    );
    let list = session.run_command("job_list", "").await.unwrap();
    let (count, entries) = list.split_once('#').unwrap();
    assert_eq!(count, "4", "{list}");
    let ids: Vec<&str> = entries
        .split(';')
        .map(|entry| entry.split('|').next().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["job-cancelled", "job-done", "job-failed", "job-orphan"]
    );

    drop(session);
    let mut resumed = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        empty_provider(),
    )
    .unwrap();
    assert_eq!(
        durable_job_records_for_id(&resumed, "job-orphan").len(),
        2,
        "repeated recovery must not append duplicate terminal records"
    );
    let output = resumed
        .run_command("job_status", "job-orphan")
        .await
        .unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");
    assert!(resumed.take_extension_errors().is_empty());
}

#[tokio::test]
async fn fork_cancels_pending_jobs_and_recovers_inherited_started_records() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(vec![
        assistant_text("first answer"),
        assistant_text("fork summary"),
    ]));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    assert_eq!(
        run(&mut session, "hello").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session.load_session().unwrap();
    let first_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[0].clone();
    let first_assistant =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();

    assert_eq!(
        session
            .run_command("job_submit", "pending|pk|||JOB_PENDING")
            .await
            .unwrap(),
        "job-1"
    );
    wait_pending(&provider, 1).await;
    let parent_leaf = session.load_session().unwrap().leaf.unwrap();
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["branch"], first_assistant);

    let summary = session.fork(&first_user).await.unwrap();
    assert_eq!(summary.as_deref(), Some("fork summary"));
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["branch"], first_assistant);
    assert_eq!(
        session.run_command("job_status", "job-1").await.unwrap(),
        "nil",
        "jobs from branches outside the active path are hidden"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert_eq!(provider.pending_count(), 1);

    assert_eq!(
        session.switch_leaf(&parent_leaf, false).await.unwrap(),
        None
    );
    let output = session.run_command("job_status", "job-1").await.unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");
    assert_eq!(
        durable_job_records_for_id(&session, "job-1").len(),
        2,
        "recovery must not duplicate an existing terminal record"
    );

    let (_dir2, workspace2) = make_workspace();
    write_script(&workspace2, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider2 = Arc::new(RoutedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("branch summary"),
    ]));
    let provider2_dyn: Arc<dyn ModelProvider> = provider2.clone();
    let mut session2 = session_with_provider(&workspace2, test_config(), provider2_dyn);
    assert_eq!(
        run(&mut session2, "first").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session2.load_session().unwrap();
    let assistant_one =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();
    let store = session2.store();
    let session2_id = session2.session_id().to_string();
    let inherited = job_info(
        &session2_id,
        "job-inherited",
        Some(assistant_one),
        JobStatus::Pending,
    );
    append_durable_job(store.as_ref(), &session2_id, &inherited);
    assert_eq!(
        run(&mut session2, "second").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session2.load_session().unwrap();
    let second_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[1].clone();

    let summary = session2.fork(&second_user).await.unwrap();
    assert_eq!(summary.as_deref(), Some("branch summary"));
    let fork_entries = session2.load_session().unwrap();
    let fork_leaf = fork_entries.leaf.clone().unwrap();
    let branch_summary_id = fork_entries
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::BranchSummary { summary, .. } if summary == "branch summary" => {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .unwrap();
    let records = durable_job_records_for_id(&session2, "job-inherited");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["branch"], branch_summary_id);
    assert_eq!(records[1]["reason"], "resumed");
    assert_ne!(fork_leaf, branch_summary_id);
    let output = session2
        .run_command("job_status", "job-inherited")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[4], branch_summary_id);
    let list = session2.run_command("job_list", "").await.unwrap();
    assert!(list.starts_with("1#"), "{list}");
    assert!(list.contains("job-inherited|jobs_ext|"), "{list}");
    assert!(list.contains("|cancelled|"), "{list}");
    assert_eq!(provider2.pending_count(), 0);
    assert!(session2.take_extension_errors().is_empty());
}

#[tokio::test]
async fn switch_leaf_recovery_and_cancel_cleanup_write_bound_session() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(vec![assistant_text("one")]));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    assert_eq!(
        run(&mut session, "hello").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session.load_session().unwrap();
    let first_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[0].clone();
    let assistant_one =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();
    let session_id = session.session_id().to_string();
    let store = session.store();
    let inherited = job_info(
        &session_id,
        "job-switch",
        Some(assistant_one.clone()),
        JobStatus::Pending,
    );
    let started_entry = append_durable_job(store.as_ref(), &session_id, &inherited);
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("extra"),
            },
        )
        .unwrap();

    assert_eq!(
        session.switch_leaf(&started_entry, false).await.unwrap(),
        None
    );
    let records = durable_job_records_for_id(&session, "job-switch");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    // The leaf is a job record; recovery binds to the branch head before it.
    assert_eq!(records[1]["branch"], assistant_one);
    assert_eq!(records[1]["reason"], "resumed");
    let output = session
        .run_command("job_status", "job-switch")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[4], assistant_one);

    assert_eq!(
        session.switch_leaf(&started_entry, false).await.unwrap(),
        None
    );
    assert_eq!(
        durable_job_records_for_id(&session, "job-switch").len(),
        2,
        "repeated switch recovery must not append duplicate terminal records"
    );
    assert_eq!(session.switch_leaf(&first_user, false).await.unwrap(), None);
    assert_eq!(
        session
            .run_command("job_status", "job-switch")
            .await
            .unwrap(),
        "nil"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");

    assert_eq!(
        session
            .run_command("job_submit", "cancel|key-c|||JOB_PENDING")
            .await
            .unwrap(),
        "job-1"
    );
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 1);
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "true"
    );
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "false"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(durable_job_records_for_id(&session, "job-1").len(), 2);

    assert_eq!(
        session
            .run_command("job_submit", "bound|key-b|||JOB_PENDING")
            .await
            .unwrap(),
        "job-2"
    );
    let old_id = session.session_id().to_string();
    let other_id = session.store().create().unwrap().id;
    session.switch_session(&other_id).unwrap();
    let old_records = durable_job_records_in_store(store.as_ref(), &old_id);
    let job2: Vec<Value> = old_records
        .into_iter()
        .filter(|record| record["job_id"] == "job-2")
        .collect();
    assert_eq!(job2.len(), 2, "{job2:?}");
    assert_eq!(job2[1]["status"], "cancelled");
    assert_eq!(job2[1]["session_id"], old_id);
    assert!(
        durable_job_records_in_store(store.as_ref(), &other_id).is_empty(),
        "cancel_all must write terminal records to the bound session"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert_eq!(
        session.run_command("job_status", "job-2").await.unwrap(),
        "nil"
    );

    session.switch_session(&old_id).unwrap();
    let list = session.run_command("job_list", "").await.unwrap();
    assert!(list.starts_with("2#"), "{list}");
    let output = session.run_command("job_status", "job-2").await.unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");

    let _new_id = session.new_session().unwrap();
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert!(session.take_extension_errors().is_empty());
}
