use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use loom_core::{ErrorKind, LoomError};
use loom_ext::*;
use serde_json::{Value, json};

mod support;
use support::*;

fn context_with(
    id: &str,
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
) -> ExtensionContext {
    let manifest = manifest_with_requires(id, requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::new()).unwrap();
    ExtensionContext::new(ExtensionId::new(id), generation, grant, clock)
}

#[test]
fn ephemeral_store_is_scoped_by_extension_and_generation() {
    let store: EphemeralStore = Arc::new(Mutex::new(HashMap::new()));
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let a = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    )
    .with_ephemeral_store(store.clone());
    let b = context_with(
        "b",
        Generation::new(1),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    )
    .with_ephemeral_store(store.clone());

    a.ephemeral_set("k", json!({ "v": 1 })).unwrap();
    assert_eq!(a.ephemeral_get("k").unwrap(), Some(json!({ "v": 1 })));
    assert_eq!(b.ephemeral_get("k").unwrap(), None);
    assert!(!b.ephemeral_delete("k").unwrap());
    assert_eq!(a.ephemeral_get("k").unwrap(), Some(json!({ "v": 1 })));

    a.ephemeral_set("k2", json!(2)).unwrap();
    a.ephemeral_clear().unwrap();
    assert_eq!(a.ephemeral_get("k").unwrap(), None);
    assert_eq!(a.ephemeral_get("k2").unwrap(), None);
    assert!(!a.ephemeral_delete("k").unwrap());

    a.ephemeral_set("d", json!(3)).unwrap();
    assert!(a.ephemeral_delete("d").unwrap());
    assert_eq!(a.ephemeral_get("d").unwrap(), None);

    // Clear for one extension leaves another extension's keys intact.
    a.ephemeral_set("shared", json!("a")).unwrap();
    b.ephemeral_set("shared", json!("b")).unwrap();
    a.ephemeral_clear().unwrap();
    assert_eq!(a.ephemeral_get("shared").unwrap(), None);
    assert_eq!(b.ephemeral_get("shared").unwrap(), Some(json!("b")));
}

#[test]
fn ephemeral_values_are_invisible_to_new_generation() {
    let store: EphemeralStore = Arc::new(Mutex::new(HashMap::new()));
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let gen1 = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    )
    .with_ephemeral_store(store.clone());
    gen1.ephemeral_set("k", json!(1)).unwrap();
    let _next = clock.begin_generation();
    let gen2 = context_with(
        "a",
        Generation::new(2),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    )
    .with_ephemeral_store(store.clone());
    assert_eq!(gen2.ephemeral_get("k").unwrap(), None);
    gen2.ephemeral_set("k", json!(2)).unwrap();
    assert_eq!(gen2.ephemeral_get("k").unwrap(), Some(json!(2)));

    for error in [
        gen1.ephemeral_get("k").unwrap_err(),
        gen1.ephemeral_set("k", json!(3)).unwrap_err(),
        gen1.ephemeral_delete("k").unwrap_err(),
        gen1.ephemeral_clear().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
}

#[test]
fn ephemeral_methods_gate_capabilities_keys_and_store() {
    let store: EphemeralStore = Arc::new(Mutex::new(HashMap::new()));
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));

    let no_state = context_with("a", Generation::new(1), clock.clone(), &[SESSION_READ])
        .with_ephemeral_store(store.clone());
    for error in [
        no_state.ephemeral_set("k", json!(1)).unwrap_err(),
        no_state.ephemeral_delete("k").unwrap_err(),
        no_state.ephemeral_clear().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Permission);
    }

    let no_read = context_with("a", Generation::new(1), clock.clone(), &[STATE_WRITE])
        .with_ephemeral_store(store.clone());
    assert_eq!(
        no_read.ephemeral_get("k").unwrap_err().kind,
        ErrorKind::Permission
    );

    let allowed = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    )
    .with_ephemeral_store(store.clone());
    for error in [
        allowed.ephemeral_set("", json!(1)).unwrap_err(),
        allowed.ephemeral_get("").unwrap_err(),
        allowed.ephemeral_delete("").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }

    let no_store = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[STATE_WRITE, SESSION_READ],
    );
    for error in [
        no_store.ephemeral_set("k", json!(1)).unwrap_err(),
        no_store.ephemeral_get("k").unwrap_err(),
        no_store.ephemeral_delete("k").unwrap_err(),
        no_store.ephemeral_clear().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("no ephemeral store"),
            "{}",
            error.message
        );
    }
    assert!(store.lock().unwrap().is_empty());
}

#[test]
fn host_attaches_ephemeral_store_and_prunes_older_generations() {
    let host = ExtensionHost::default();
    host.ephemeral_store()
        .lock()
        .unwrap()
        .insert((0, "old".to_string(), "k".to_string()), json!(0));

    let mut builder1 = host.begin_generation();
    assert!(host.ephemeral_store().lock().unwrap().is_empty());
    {
        let api = builder1
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[STATE_WRITE, SESSION_READ]),
            )
            .unwrap();
        api.context().ephemeral_set("k", json!(1)).unwrap();
        assert_eq!(api.context().ephemeral_get("k").unwrap(), Some(json!(1)));
    }
    let snapshot1 = builder1.publish().unwrap();
    assert_eq!(snapshot1.generation(), Generation::new(1));
    {
        let store = host.ephemeral_store();
        let store = store.lock().unwrap();
        assert_eq!(
            store.get(&(1, "ext".to_string(), "k".to_string())),
            Some(&json!(1))
        );
    }

    let mut builder2 = host.begin_generation();
    assert!(host.ephemeral_store().lock().unwrap().is_empty());
    {
        let api = builder2
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[STATE_WRITE, SESSION_READ]),
            )
            .unwrap();
        assert_eq!(api.context().ephemeral_get("k").unwrap(), None);
        api.context().ephemeral_set("k", json!(2)).unwrap();
        assert_eq!(api.context().ephemeral_get("k").unwrap(), Some(json!(2)));
    }
    let snapshot2 = builder2.publish().unwrap();
    assert_eq!(snapshot2.generation(), Generation::new(2));
    let store = host.ephemeral_store();
    let store = store.lock().unwrap();
    assert_eq!(store.len(), 1);
    assert_eq!(
        store.get(&(2, "ext".to_string(), "k".to_string())),
        Some(&json!(2))
    );
}

struct MockCacheSink {
    entries: Mutex<HashMap<(String, String), Value>>,
    calls: Mutex<Vec<String>>,
}

impl MockCacheSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl CacheSink for MockCacheSink {
    fn cache_get(&self, extension: &str, key: &str) -> Result<Option<Value>, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("get:{extension}:{key}"));
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(extension.to_string(), key.to_string()))
            .cloned())
    }

    fn cache_set(&self, extension: &str, key: &str, value: &Value) -> Result<(), LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("set:{extension}:{key}"));
        self.entries
            .lock()
            .unwrap()
            .insert((extension.to_string(), key.to_string()), value.clone());
        Ok(())
    }

    fn cache_delete(&self, extension: &str, key: &str) -> Result<bool, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("delete:{extension}:{key}"));
        Ok(self
            .entries
            .lock()
            .unwrap()
            .remove(&(extension.to_string(), key.to_string()))
            .is_some())
    }

    fn cache_list(&self, extension: &str) -> Result<Vec<String>, LoomError> {
        self.calls.lock().unwrap().push(format!("list:{extension}"));
        let mut keys: Vec<String> = self
            .entries
            .lock()
            .unwrap()
            .keys()
            .filter(|(owner, _)| owner == extension)
            .map(|(_, key)| key.clone())
            .collect();
        keys.sort();
        Ok(keys)
    }
}

#[test]
fn context_cache_methods_gate_validate_and_forward() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let sink = MockCacheSink::new();

    let read_only = context_with("a", Generation::new(1), clock.clone(), &[CACHE_READ])
        .with_cache_sink(sink.clone());
    assert_eq!(
        read_only.cache_set("k", json!(1)).unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        read_only.cache_delete("k").unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(read_only.cache_get("k").unwrap(), None);
    assert_eq!(read_only.cache_list().unwrap(), Vec::<String>::new());

    let write_only = context_with("a", Generation::new(1), clock.clone(), &[CACHE_WRITE])
        .with_cache_sink(sink.clone());
    write_only.cache_set("k", json!(1)).unwrap();
    assert_eq!(
        write_only.cache_get("k").unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        write_only.cache_list().unwrap_err().kind,
        ErrorKind::Permission
    );
    assert!(write_only.cache_delete("k").unwrap());

    let both = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[CACHE_READ, CACHE_WRITE],
    )
    .with_cache_sink(sink.clone());
    both.cache_set("k1", json!({ "v": 1 })).unwrap();
    both.cache_set("k2", json!(2)).unwrap();
    assert_eq!(both.cache_get("k1").unwrap(), Some(json!({ "v": 1 })));
    assert_eq!(
        both.cache_list().unwrap(),
        vec!["k1".to_string(), "k2".to_string()]
    );

    let other = context_with(
        "b",
        Generation::new(1),
        clock.clone(),
        &[CACHE_READ, CACHE_WRITE],
    )
    .with_cache_sink(sink.clone());
    assert_eq!(other.cache_get("k1").unwrap(), None);
    assert!(other.cache_list().unwrap().is_empty());

    for error in [
        both.cache_get("").unwrap_err(),
        both.cache_set("", json!(1)).unwrap_err(),
        both.cache_delete("").unwrap_err(),
        both.cache_get("a\0b").unwrap_err(),
        both.cache_set("a\0b", json!(1)).unwrap_err(),
        both.cache_delete("a\0b").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }
    assert_eq!(sink.calls.lock().unwrap().len(), 10);
}

#[test]
fn cache_methods_require_sink_and_current_generation() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let no_sink = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[CACHE_READ, CACHE_WRITE],
    );
    for error in [
        no_sink.cache_get("k").unwrap_err(),
        no_sink.cache_set("k", json!(1)).unwrap_err(),
        no_sink.cache_delete("k").unwrap_err(),
        no_sink.cache_list().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no cache sink"), "{}", error.message);
    }

    let sink = MockCacheSink::new();
    let stale = context_with(
        "a",
        Generation::new(1),
        clock.clone(),
        &[CACHE_READ, CACHE_WRITE],
    )
    .with_cache_sink(sink.clone());
    let _next = clock.begin_generation();
    for error in [
        stale.cache_get("k").unwrap_err(),
        stale.cache_set("k", json!(1)).unwrap_err(),
        stale.cache_delete("k").unwrap_err(),
        stale.cache_list().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
    assert!(sink.calls.lock().unwrap().is_empty());
}

#[test]
fn host_attaches_cache_sink_to_contexts() {
    let sink = MockCacheSink::new();
    let default_host = ExtensionHost::default();
    assert!(default_host.cache_sink().is_none());

    let host = ExtensionHost::default().with_cache_sink(sink.clone());
    assert!(host.cache_sink().is_some());
    let mut builder = host.begin_generation();
    {
        let api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[CACHE_READ, CACHE_WRITE]),
            )
            .unwrap();
        api.context().cache_set("k", json!("v")).unwrap();
        assert_eq!(api.context().cache_get("k").unwrap(), Some(json!("v")));
    }
    let _snapshot = builder.finish();
    assert_eq!(
        sink.entries
            .lock()
            .unwrap()
            .get(&("ext".to_string(), "k".to_string())),
        Some(&json!("v"))
    );
}
