use std::fs;
use std::path::PathBuf;

use loom_session::FileSessionStore;
use loom_testing::{run_file_session_store_crash_conformance, run_session_store_conformance};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-conformance-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn file_session_store_passes_conformance_suite() {
    let dir = TempDir::new();
    let base = dir.path.clone();
    let counter = std::sync::atomic::AtomicUsize::new(0);
    run_session_store_conformance(|| {
        let idx = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FileSessionStore::new(base.join(format!("store-{idx}")))
    });
}

#[test]
fn file_session_store_passes_crash_and_corruption_conformance() {
    let dir = TempDir::new();
    run_file_session_store_crash_conformance(&dir.path.join("crash"));
}
