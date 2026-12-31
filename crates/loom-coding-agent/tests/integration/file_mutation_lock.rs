use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use loom_coding_agent::tools::{EditTool, WriteTool, with_file_mutation_lock};
use loom_core::{CancellationToken, Tool, ToolContext};
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::oneshot;

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

async fn hold_lock(path: std::path::PathBuf) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        with_file_mutation_lock(&path, async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        })
        .await;
    });
    entered_rx.await.unwrap();
    (release_tx, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_file_mutations_serialize_across_path_spellings() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let (release, first) = hold_lock(file.clone()).await;

    let alias = dir.path().join("missing").join("..").join("file.txt");
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let mut second = tokio::spawn(async move {
        with_file_mutation_lock(&alias, async move {
            flag.store(true, Ordering::SeqCst);
        })
        .await;
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut second)
            .await
            .is_err(),
        "second mutation ran while the first held the lock"
    );
    assert!(!ran.load(Ordering::SeqCst));
    release.send(()).unwrap();
    first.await.unwrap();
    second.await.unwrap();
    assert!(ran.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn different_files_mutate_in_parallel() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    let (_release, _first) = hold_lock(a).await;
    tokio::time::timeout(
        Duration::from_secs(1),
        with_file_mutation_lock(&b, async { "b" }),
    )
    .await
    .expect("different files must not block each other");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_tool_waits_for_file_mutation_lock() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "before").unwrap();
    let (release, holder) = hold_lock(file.clone()).await;

    let tool = EditTool::new(dir.path());
    let mut edit = tokio::spawn(async move {
        tool.execute(
            json!({
                "path": "file.txt",
                "old_string": "before",
                "new_string": "after"
            }),
            ctx("edit"),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut edit)
            .await
            .is_err(),
        "edit must wait for the per-file mutation lock"
    );
    release.send(()).unwrap();
    holder.await.unwrap();
    let result = edit.await.unwrap();
    assert!(!result.is_error, "{result:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_tool_waits_for_file_mutation_lock() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("nested").join("file.txt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "before").unwrap();
    let (release, holder) = hold_lock(file.clone()).await;

    let tool = WriteTool::new(dir.path());
    let mut write = tokio::spawn(async move {
        tool.execute(
            json!({"path": "nested/file.txt", "content": "after"}),
            ctx("write"),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut write)
            .await
            .is_err(),
        "write must wait for the per-file mutation lock"
    );
    release.send(()).unwrap();
    holder.await.unwrap();
    let result = write.await.unwrap();
    assert!(!result.is_error, "{result:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
}
