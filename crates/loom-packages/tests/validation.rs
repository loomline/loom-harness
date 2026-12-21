mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::LoomError;
use loom_ext::{ExtensionManifest, HostCapabilities, parse_manifest_toml};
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
        manifest: &ExtensionManifest,
        package_dir: &Path,
    ) -> loom_packages::PackageResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(manifest.name, self.expected_name);
        assert!(package_dir.join(&manifest.entry).is_file());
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
async fn unknown_runtime_is_refused_before_validator_or_install() {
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
        error.to_string().contains("unsupported runtime `python`"),
        "{error}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "unknown runtime must be refused before runtime validation"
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
        error.to_string().contains("unsupported runtime `python`"),
        "{error}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!temp.path().join("config/packages/polyglot").exists());

    // The manifest parser still records the declared runtime verbatim so
    // callers can inspect why it was refused.
    let manifest =
        parse_manifest_toml(&fs::read_to_string(source.join("manifest.toml")).unwrap()).unwrap();
    assert_eq!(manifest.runtime.as_deref(), Some("python"));
    assert!(inspect_package(&source, &HostCapabilities::new()).is_err());
}

#[test]
fn manifest_runtime_field_parses_and_round_trips() {
    let manifest = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nruntime = \"lua\"\nentry = \"script.lua\"\n",
    )
    .unwrap();
    assert_eq!(manifest.runtime.as_deref(), Some("lua"));
    assert_eq!(manifest.entry, "script.lua");

    let encoded = toml::to_string(&manifest).unwrap();
    let decoded = parse_manifest_toml(&encoded).unwrap();
    assert_eq!(decoded, manifest);

    let minimal = parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"").unwrap();
    assert_eq!(minimal.runtime, None);
    let minimal_toml = toml::to_string(&minimal).unwrap();
    assert!(!minimal_toml.contains("runtime"), "{minimal_toml}");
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
