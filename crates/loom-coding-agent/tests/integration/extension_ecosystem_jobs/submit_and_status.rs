use super::*;

#[tokio::test]
async fn lua_jobs_submit_status_list_idempotency_and_visibility() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    write_script(&workspace, "jobs_other.lua", JOBS_OTHER_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(Vec::new()));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    let session_id = session.session_id().to_string();
    let generation = session.extension_infos().0.to_string();
    let initial_branch = session.load_session().unwrap().leaf.unwrap_or_default();

    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    wait_pending(&provider, 1).await;
    let output = session.run_command("job_status", "job-1").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields.len(), 10, "{output}");
    assert_eq!(fields[0], "job-1");
    assert_eq!(fields[1], "jobs_ext");
    assert_eq!(fields[2], generation);
    assert_eq!(fields[3], session_id);
    assert_eq!(fields[4], initial_branch);
    assert_eq!(fields[5], "work");
    assert_eq!(fields[6], "key-1");
    assert_eq!(fields[7], "started");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");

    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.pending_count(), 1);
    assert_eq!(durable_job_records(&session).len(), 1);
    let output = session
        .run_command("job_submit", "work|   |")
        .await
        .unwrap();
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("idempotency_key"), "{output}");

    assert_eq!(
        session
            .run_command("job_submit", "alias|k2|model_complete|")
            .await
            .unwrap(),
        "job-2"
    );
    assert_eq!(
        session
            .run_command("job_submit", "typed|k3||model_complete|")
            .await
            .unwrap(),
        "job-3"
    );
    wait_pending(&provider, 3).await;
    let output = session
        .run_command("job_submit", "bad|k4|shell|")
        .await
        .unwrap();
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("unsupported job kind"), "{output}");

    let output = session.run_command("ctx_status", "job-2").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[0], "job-2");
    assert_eq!(fields[7], "started");
    assert_eq!(
        session.run_command("ctx_list", "").await.unwrap(),
        "3|job-1:started;job-2:started;job-3:started"
    );

    assert_eq!(
        session.run_command("other_status", "job-1").await.unwrap(),
        "nil"
    );
    assert_eq!(session.run_command("other_list", "").await.unwrap(), "0|");
    assert_eq!(
        session.run_command("other_cancel", "job-1").await.unwrap(),
        "false"
    );
    assert_eq!(
        session.run_command("other_submit", "").await.unwrap(),
        "job-4"
    );
    wait_pending(&provider, 4).await;
    assert_eq!(
        session.run_command("other_list", "").await.unwrap(),
        "1|job-4:started"
    );
    assert_eq!(
        session.run_command("job_cancel", "job-4").await.unwrap(),
        "false",
        "another extension cannot cancel a job it does not own"
    );
    assert_eq!(
        session.run_command("other_cancel", "job-4").await.unwrap(),
        "true"
    );
    assert_eq!(
        session.run_command("other_list", "").await.unwrap(),
        "1|job-4:cancelled"
    );

    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "true"
    );
    let output = session.run_command("job_status", "job-1").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "false"
    );
    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.pending_count(), 4);
    assert_eq!(
        session.run_command("ctx_list", "").await.unwrap(),
        "3|job-1:cancelled;job-2:started;job-3:started"
    );

    let records = durable_job_records(&session);
    for record in &records {
        assert_eq!(record["record"], "job", "{record}");
    }
    let job1: Vec<Value> = records
        .into_iter()
        .filter(|record| record["job_id"] == "job-1")
        .collect();
    assert_eq!(job1.len(), 2, "{job1:?}");
    assert_eq!(job1[0]["status"], "started");
    assert_eq!(job1[0]["extension_id"], "jobs_ext");
    assert_eq!(job1[0]["session_id"], session_id);
    assert_eq!(job1[0]["idempotency_key"], "key-1");
    assert!(job1[0].get("result").is_none());
    assert!(job1[0].get("error").is_none());
    assert_eq!(job1[1]["status"], "cancelled");
    assert!(job1[1].get("result").is_none());
    assert!(job1[1].get("error").is_none());

    assert_eq!(
        session.run_command("job_cancel", "job-2").await.unwrap(),
        "true"
    );
    assert_eq!(
        session.run_command("job_cancel", "job-3").await.unwrap(),
        "true"
    );
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn completed_and_failed_jobs_update_durable_records_once() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(Vec::new()));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);

    assert_eq!(
        session
            .run_command("job_submit", "finish|ck|||JOB_COMPLETE")
            .await
            .unwrap(),
        "job-1"
    );
    let output = wait_terminal_status(&mut session, "job-1").await;
    let fields = status_fields(&output);
    assert_eq!(fields[7], "completed");
    assert_eq!(fields[8], "result");
    assert_eq!(fields[9], "no_error");
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "completed");
    assert_eq!(records[1]["record"], "job");
    assert!(records[1]["result"].is_object(), "{:?}", records[1]);
    assert!(records[1].get("error").is_none());

    assert_eq!(
        session
            .run_command("job_submit", "finish|ck|||JOB_COMPLETE")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.marker_count("JOB_COMPLETE"), 1);
    assert_eq!(durable_job_records_for_id(&session, "job-1").len(), 2);

    assert_eq!(
        session
            .run_command("job_submit", "fail|fk|||JOB_FAIL")
            .await
            .unwrap(),
        "job-2"
    );
    let output = wait_terminal_status(&mut session, "job-2").await;
    let fields = status_fields(&output);
    assert_eq!(fields[7], "failed");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "upstream");
    let records = durable_job_records_for_id(&session, "job-2");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "failed");
    assert!(records[1].get("result").is_none());
    assert_eq!(records[1]["error"]["kind"], "upstream");
    assert_eq!(provider.marker_count("JOB_FAIL"), 1);

    let list = session.run_command("job_list", "").await.unwrap();
    let (count, entries) = list.split_once('#').unwrap();
    assert_eq!(count, "2", "{list}");
    let entries: Vec<&str> = entries.split(';').collect();
    assert!(entries[0].starts_with("job-1|jobs_ext|"), "{list}");
    assert!(entries[0].contains("|completed|result|"), "{list}");
    assert!(entries[1].starts_with("job-2|jobs_ext|"), "{list}");
    assert!(entries[1].contains("|failed|no_result|upstream"), "{list}");
    assert!(session.take_extension_errors().is_empty());
}
