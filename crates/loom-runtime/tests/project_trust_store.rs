//! Harness-level tests for [`loom_runtime::ProjectTrustStore`] without
//! `loom-coding-agent`.

use std::sync::Arc;

use loom_runtime::{ProjectTrustStore, TrustEntry, TrustUpdate, parent_folder};
use tempfile::tempdir;

#[test]
fn exact_match_upward_inheritance_and_child_override() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("host-config/trust.json");
    let store = ProjectTrustStore::new(&trust_path);

    let parent = root.path().join("projects");
    let child = parent.join("app");
    let grandchild = child.join("packages/web");
    let denied_child = parent.join("untrusted-repo");
    std::fs::create_dir_all(&grandchild).unwrap();
    std::fs::create_dir_all(&denied_child).unwrap();

    assert_eq!(store.get(&child).unwrap(), None);
    assert_eq!(store.get_entry(&child).unwrap(), None);

    store.set(&parent, true).unwrap();
    let canon_parent = std::fs::canonicalize(&parent).unwrap();
    let canon_denied = std::fs::canonicalize(&denied_child).unwrap();

    assert_eq!(store.get(&parent).unwrap(), Some(true));
    assert_eq!(store.get(&child).unwrap(), Some(true));
    assert_eq!(store.get(&grandchild).unwrap(), Some(true));
    assert_eq!(
        store.get_entry(&grandchild).unwrap(),
        Some(TrustEntry {
            path: canon_parent.clone(),
            trusted: true,
        })
    );

    // Explicit child denial overrides inherited parent trust.
    store.set(&denied_child, false).unwrap();
    assert_eq!(store.get(&denied_child).unwrap(), Some(false));
    assert_eq!(
        store.get_entry(&denied_child).unwrap(),
        Some(TrustEntry {
            path: canon_denied,
            trusted: false,
        })
    );
    assert_eq!(store.get(&child).unwrap(), Some(true));
}

#[test]
fn set_many_atomically_trusts_parent_and_clears_conflicting_child() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    let store = ProjectTrustStore::new(&trust_path);

    let parent = root.path().join("org");
    let child = parent.join("service");
    std::fs::create_dir_all(&child).unwrap();

    store.set(&child, false).unwrap();
    assert_eq!(store.get(&child).unwrap(), Some(false));

    store
        .set_many(&[TrustUpdate::set(&parent, true), TrustUpdate::remove(&child)])
        .unwrap();

    let canon_parent = std::fs::canonicalize(&parent).unwrap();
    assert_eq!(store.get(&child).unwrap(), Some(true));
    assert_eq!(
        store.get_entry(&child).unwrap(),
        Some(TrustEntry {
            path: canon_parent.clone(),
            trusted: true,
        })
    );
    assert_eq!(
        store.list().unwrap(),
        vec![TrustEntry {
            path: canon_parent,
            trusted: true,
        }]
    );
}

#[test]
fn remove_deletes_exact_entry_and_list_is_sorted() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    let store = ProjectTrustStore::new(&trust_path);

    let b = root.path().join("b-repo");
    let a = root.path().join("a-repo");
    std::fs::create_dir_all(&b).unwrap();
    std::fs::create_dir_all(&a).unwrap();

    store.set(&b, true).unwrap();
    store.set(&a, false).unwrap();

    let canon_a = std::fs::canonicalize(&a).unwrap();
    let canon_b = std::fs::canonicalize(&b).unwrap();
    assert_eq!(
        store.list().unwrap(),
        vec![
            TrustEntry {
                path: canon_a,
                trusted: false,
            },
            TrustEntry {
                path: canon_b,
                trusted: true,
            },
        ]
    );

    assert!(store.remove(&a).unwrap());
    assert!(!store.remove(&a).unwrap());
    assert_eq!(store.get(&a).unwrap(), None);
    assert_eq!(store.get(&b).unwrap(), Some(true));
}

#[cfg(unix)]
#[test]
fn persisted_trust_file_uses_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let trust_path = root.path().join("nested/trust.json");
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let store = ProjectTrustStore::new(&trust_path);
    store.set(&repo, true).unwrap();

    let mode = std::fs::metadata(&trust_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn concurrent_updates_preserve_all_entries() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    let store = Arc::new(ProjectTrustStore::new(&trust_path));

    let count = 16;
    let mut paths = Vec::with_capacity(count);
    for idx in 0..count {
        let dir = root.path().join(format!("repo-{idx:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        paths.push(dir);
    }

    let handles: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(idx, path)| {
            let store = Arc::clone(&store);
            let path = path.clone();
            std::thread::spawn(move || {
                store.set(&path, idx % 2 == 0).unwrap();
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    let entries = store.list().unwrap();
    assert_eq!(entries.len(), count);
    for (idx, path) in paths.iter().enumerate() {
        assert_eq!(store.get(path).unwrap(), Some(idx % 2 == 0));
    }
}

#[test]
fn parent_folder_excludes_filesystem_root() {
    let root = tempdir().unwrap();
    let child = root.path().join("workspace");
    std::fs::create_dir_all(&child).unwrap();

    let canon_child = std::fs::canonicalize(&child).unwrap();
    assert_eq!(
        parent_folder(&child),
        canon_child.parent().map(|p| p.to_path_buf())
    );

    #[cfg(unix)]
    {
        assert_eq!(parent_folder(std::path::Path::new("/")), None);
        assert_eq!(parent_folder(std::path::Path::new("/top-level")), None);
    }
}

#[test]
fn corrupt_json_returns_config_error() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    std::fs::write(&trust_path, "{ not valid json").unwrap();

    let store = ProjectTrustStore::new(&trust_path);
    let err = store.get(root.path()).unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Config);
    assert!(err.message.contains("invalid trust store"), "{err}");
}

#[test]
fn nonexistent_parent_traversal_does_not_inherit_sibling_trust() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    let store = ProjectTrustStore::new(&trust_path);

    let trusted = root.path().join("org/trusted");
    std::fs::create_dir_all(&trusted).unwrap();
    store.set(&trusted, true).unwrap();

    let traversal = trusted.join("../untrusted");
    assert_eq!(store.get(&traversal).unwrap(), None);
    assert_eq!(store.get_entry(&traversal).unwrap(), None);

    // Deeper nonexistent path traversing out of a trusted directory also stays untrusted.
    let nested_traversal = trusted.join("missing/../..").join("untrusted-sibling");
    assert_eq!(store.get(&nested_traversal).unwrap(), None);
    assert_eq!(store.get_entry(&nested_traversal).unwrap(), None);
}

#[test]
fn revoke_atomically_removes_exact_or_writes_deny_override_under_trusted_parent() {
    let root = tempdir().unwrap();
    let trust_path = root.path().join("trust.json");
    let store = ProjectTrustStore::new(&trust_path);

    let parent = root.path().join("org");
    let standalone = root.path().join("standalone");
    let child = parent.join("app");
    std::fs::create_dir_all(&standalone).unwrap();
    std::fs::create_dir_all(&child).unwrap();

    let canon_parent = std::fs::canonicalize(&parent).unwrap();
    let canon_child = std::fs::canonicalize(&child).unwrap();

    // Unknown path returns NotTrusted.
    assert_eq!(
        store.revoke(&standalone).unwrap(),
        loom_runtime::RevokeResult::NotTrusted
    );

    // Exact entry with no trusted ancestor is removed.
    store.set(&standalone, true).unwrap();
    assert_eq!(
        store.revoke(&standalone).unwrap(),
        loom_runtime::RevokeResult::Removed
    );
    assert_eq!(store.get(&standalone).unwrap(), None);

    // Child under a trusted parent records an explicit false override.
    store.set(&parent, true).unwrap();
    store.set(&child, true).unwrap();
    assert_eq!(
        store.revoke(&child).unwrap(),
        loom_runtime::RevokeResult::DeniedOverParent {
            overridden_parent: canon_parent,
        }
    );
    assert_eq!(store.get(&child).unwrap(), Some(false));

    // Revoking an already-denied child reports AlreadyDenied without altering state.
    assert_eq!(
        store.revoke(&child).unwrap(),
        loom_runtime::RevokeResult::AlreadyDenied {
            entry_path: canon_child,
        }
    );
    assert_eq!(store.get(&child).unwrap(), Some(false));
    assert_eq!(store.get(&parent).unwrap(), Some(true));
}
