mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::LoomError;
use loom_ext::abi::{AbiManifest, HostCapabilities, parse_abi_manifest_toml};
use loom_packages::{
    InstallOptions, PackageError, PackageManager, PackageScope, PackageValidator, inspect_package,
    inspect_package_with_validator,
};
use tempfile::TempDir;

use support::{local_spec, test_config, write_package_with};

struct RejectingValidator {
    calls: Arc<AtomicUsize>,
    expected_name: &'static str,
}

impl PackageValidator for RejectingValidator {
    fn validate(
        &self,
        manifest: &AbiManifest,
        package_dir: &Path,
    ) -> loom_packages::PackageResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(manifest.name, self.expected_name);
        if let Some(entry) = manifest.entry.as_deref() {
            assert!(package_dir.join(entry).is_file());
        }
        Err(PackageError::Loom(LoomError::config(
            "custom validation failed: boom",
        )))
    }
}

fn write_non_lua_package(dir: &Path, name: &str, entry: &str, runtime: Option<&str>) -> String {
    fs::create_dir_all(dir).unwrap();
    let mut manifest = format!("name = \"{name}\"\nversion = \"1.0.0\"\nentry = \"{entry}\"\n");
    if let Some(runtime) = runtime {
        manifest.push_str(&format!("runtime = \"{runtime}\"\n"));
    }
    fs::write(dir.join("manifest.toml"), &manifest).unwrap();
    fs::write(dir.join(entry), "def broken(:\n").unwrap();
    manifest
}

#[tokio::test]
async fn installed_validator_is_invoked_and_blocks_installation() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/guarded");
    write_package_with(&source, "guarded", "1.0.0", &[], None, None, "entry.py");
    let calls = Arc::new(AtomicUsize::new(0));
    let validator = RejectingValidator {
        calls: calls.clone(),
        expected_name: "guarded",
    };
    let manager = PackageManager::new(test_config(temp.path())).with_validator(validator);

    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("custom validation failed: boom"),
        "{error}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!temp.path().join("config/packages/guarded").exists());
    assert!(!temp.path().join("config/packages.lock").exists());
}

#[tokio::test]
async fn update_invokes_injected_validator() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/updatable");
    write_package_with(&source, "updatable", "1.0.0", &[], None, None, "main.lua");
    let plain = PackageManager::new(test_config(temp.path()));
    plain
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package_with(&source, "updatable", "2.0.0", &[], None, None, "main.lua");
    let calls = Arc::new(AtomicUsize::new(0));
    let manager =
        PackageManager::new(test_config(temp.path())).with_validator(RejectingValidator {
            calls: calls.clone(),
            expected_name: "updatable",
        });
    let error = manager
        .update(PackageScope::User, Some("updatable"), &Default::default())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("custom validation failed: boom"),
        "{error}"
    );
    assert!(calls.load(Ordering::SeqCst) >= 1);
    assert!(!temp.path().join("config/packages/updatable/2.0.0").exists());
}

#[test]
fn inspect_entry_point_invokes_injected_validator() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/inspected");
    write_package_with(&source, "inspected", "1.0.0", &[], None, None, "main.lua");
    let calls = Arc::new(AtomicUsize::new(0));
    let validator = RejectingValidator {
        calls: calls.clone(),
        expected_name: "inspected",
    };

    let error = inspect_package_with_validator(&source, &HostCapabilities::new(), Some(&validator))
        .unwrap_err();
    assert!(
        error.to_string().contains("custom validation failed: boom"),
        "{error}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Without a validator the structural checks still succeed.
    let inspection = inspect_package(&source, &HostCapabilities::new()).unwrap();
    assert_eq!(inspection.name, "inspected");
}

#[tokio::test]
async fn custom_runtime_is_forwarded_to_validator_and_invalid_runtime_rejected() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/polyglot");
    write_non_lua_package(&source, "polyglot", "main.py", Some("python"));
    let calls = Arc::new(AtomicUsize::new(0));
    let validator = RejectingValidator {
        calls: calls.clone(),
        expected_name: "polyglot",
    };
    let error = inspect_package_with_validator(&source, &HostCapabilities::new(), Some(&validator))
        .unwrap_err();
    assert!(
        error.to_string().contains("custom validation failed: boom"),
        "{error}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "valid custom runtime must be forwarded to the injected validator"
    );

    let manager =
        PackageManager::new(test_config(temp.path())).with_validator(RejectingValidator {
            calls: calls.clone(),
            expected_name: "polyglot",
        });
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("custom validation failed: boom"),
        "{error}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!temp.path().join("config/packages/polyglot").exists());

    // Without a validator, structural inspection succeeds for any valid runtime id.
    let inspection = inspect_package(&source, &HostCapabilities::new()).unwrap();
    assert_eq!(inspection.manifest.runtime.as_deref(), Some("python"));

    // Invalid runtime identifiers are rejected before invoking the validator.
    let bad = temp.path().join("source/bad-runtime");
    write_non_lua_package(&bad, "bad-runtime", "main.py", Some("bad/runtime"));
    let calls_bad = Arc::new(AtomicUsize::new(0));
    let validator_bad = RejectingValidator {
        calls: calls_bad.clone(),
        expected_name: "bad-runtime",
    };
    let error =
        inspect_package_with_validator(&bad, &HostCapabilities::new(), Some(&validator_bad))
            .unwrap_err();
    assert!(error.to_string().contains("field `runtime`"), "{error}");
    assert_eq!(calls_bad.load(Ordering::SeqCst), 0);
}

#[test]
fn manifest_runtime_field_parses_and_round_trips() {
    let manifest = parse_abi_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nruntime = \"lua\"\nentry = \"script.lua\"\n",
    )
    .unwrap();
    assert_eq!(manifest.runtime.as_deref(), Some("lua"));
    assert_eq!(manifest.entry.as_deref(), Some("script.lua"));

    let encoded = toml::to_string(&manifest).unwrap();
    let decoded = parse_abi_manifest_toml(&encoded).unwrap();
    assert_eq!(decoded, manifest);

    let minimal = parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"").unwrap();
    assert_eq!(minimal.runtime, None);
    let minimal_toml = toml::to_string(&minimal).unwrap();
    assert!(!minimal_toml.contains("\nruntime ="), "{minimal_toml}");
}

#[test]
fn package_validator_accepts_arc_trait_object() {
    let calls = Arc::new(AtomicUsize::new(0));
    let validator: Arc<dyn PackageValidator> = Arc::new(RejectingValidator {
        calls: calls.clone(),
        expected_name: "ext",
    });
    let _manager = PackageManager::new(test_config(PathBuf::from("/tmp/loom-pkg-test").as_path()))
        .with_validator(validator);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
