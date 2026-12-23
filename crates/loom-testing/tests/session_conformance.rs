use loom_testing::{MemorySessionStore, run_session_store_conformance};

#[test]
fn memory_session_store_passes_conformance_suite() {
    run_session_store_conformance(MemorySessionStore::new);
}
