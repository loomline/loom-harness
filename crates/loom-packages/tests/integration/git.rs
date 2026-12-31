use crate::support;
use std::fs;

use loom_core::ErrorKind;
use loom_packages::{Consent, InstallOptions, PackageManager, PackageScope};
use tempfile::TempDir;

use crate::support::{commit_all, init_git_repo, repo_url, test_config, write_package};

fn manager(temp: &TempDir) -> PackageManager {
    PackageManager::new(test_config(temp.path()))
}

#[tokio::test]
async fn git_install_pins_commit_and_update_moves_to_new_commit() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    write_package(&repo, "gitsample", "1.0.0", &["tool:register"]);
    let first_commit = commit_all(&repo, "initial package");

    let manager = manager(&temp);
    let url = repo_url(&repo);
    let locked = manager
        .install(
            PackageScope::User,
            &format!("git+{url}"),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "gitsample");
    assert_eq!(locked.version, "1.0.0");
    assert_eq!(locked.source, format!("git+{url}"));
    assert_eq!(
        locked.resolved.git_commit.as_deref(),
        Some(first_commit.as_str())
    );
    assert!(locked.resolved.archive_sha256.is_none());

    let installed = temp.path().join("config/packages/gitsample/1.0.0");
    assert!(installed.join("manifest.toml").is_file());
    assert!(installed.join("main.lua").is_file());
    assert!(!installed.join(".git").exists());

    let lock = fs::read_to_string(temp.path().join("config/packages.lock")).unwrap();
    assert!(lock.contains(&first_commit));

    // Advance the repository and update: the lockfile records the new commit
    // and keeps the old version directory as the previous rollback generation.
    write_package(&repo, "gitsample", "1.1.0", &["tool:register"]);
    let second_commit = commit_all(&repo, "bump version");
    assert_ne!(first_commit, second_commit);

    let updated = manager
        .update(PackageScope::User, Some("gitsample"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(
        updated[0].resolved.git_commit.as_deref(),
        Some(second_commit.as_str())
    );
    let new_installed = temp.path().join("config/packages/gitsample/1.1.0");
    assert!(new_installed.join("manifest.toml").is_file());
    assert!(temp.path().join("config/packages/gitsample/1.0.0").is_dir());
    let lock = fs::read_to_string(temp.path().join("config/packages.lock")).unwrap();
    assert!(lock.contains(&second_commit));
    assert!(lock.contains(&first_commit));
}

#[tokio::test]
async fn git_ref_selects_tag_branch_or_commit() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    write_package(&repo, "gitsample", "1.0.0", &[]);
    let first_commit = commit_all(&repo, "first");
    support::git(&repo, &["tag", "v1.0.0"]);

    write_package(&repo, "gitsample", "1.1.0", &[]);
    let second_commit = commit_all(&repo, "second");

    let manager = manager(&temp);
    let url = repo_url(&repo);

    // Pinned to the earlier tag: installs 1.0.0 and records the first commit.
    let locked = manager
        .install(
            PackageScope::User,
            &format!("git+{url}#v1.0.0"),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "1.0.0");
    assert_eq!(
        locked.resolved.git_commit.as_deref(),
        Some(first_commit.as_str())
    );
    assert_eq!(locked.source, format!("git+{url}#v1.0.0"));

    // Pinned to the branch tip resolves the second commit.
    let pinned = temp.path().join("pinned");
    let manager2 = PackageManager::new(test_config(&pinned));
    let locked = manager2
        .install(
            PackageScope::User,
            &format!("git+{url}#main"),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "1.1.0");
    assert_eq!(
        locked.resolved.git_commit.as_deref(),
        Some(second_commit.as_str())
    );

    // Pinned to an explicit commit SHA.
    let pinned_commit = temp.path().join("pinned-commit");
    let manager3 = PackageManager::new(test_config(&pinned_commit));
    let locked = manager3
        .install(
            PackageScope::User,
            &format!("git+{url}#{first_commit}"),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "1.0.0");
    assert_eq!(
        locked.resolved.git_commit.as_deref(),
        Some(first_commit.as_str())
    );
}

#[tokio::test]
async fn git_invalid_ref_and_missing_repo_are_structured_errors() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    write_package(&repo, "gitsample", "1.0.0", &[]);
    commit_all(&repo, "initial");

    let manager = manager(&temp);
    let url = repo_url(&repo);
    let error = manager
        .install(
            PackageScope::User,
            &format!("git+{url}#does-not-exist"),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert!(manager.list().unwrap().is_empty());
    assert!(!temp.path().join("config/packages.lock").exists());

    let missing = format!("git+file://{}", temp.path().join("no-repo").display());
    let error = manager
        .install(PackageScope::User, &missing, &InstallOptions::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Upstream);
    assert!(manager.list().unwrap().is_empty());
}
