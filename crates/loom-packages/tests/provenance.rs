mod support;

use std::fs;

use loom_packages::{
    Attestation, Consent, DetachedSignature, InstallOptions, LockedPackage, Lockfile,
    MAX_ATTESTATION_STATEMENT_BYTES, MAX_SIGNATURE_BYTES, PackageManager, PackageProvenance,
    PackageScope, ResolvedSource, validate_provenance,
};
use serde_json::json;
use tempfile::TempDir;

use support::{local_spec, test_config, write_package};

fn digest() -> String {
    format!("sha256:{}", "d".repeat(64))
}

fn sample_provenance(package_digest: &str) -> PackageProvenance {
    PackageProvenance {
        publisher: Some("example-publisher".to_string()),
        signatures: vec![DetachedSignature {
            algorithm: "ed25519".to_string(),
            key_id: "publisher-key-1".to_string(),
            signature: "c2lnbmF0dXJl".to_string(),
            signed_digest: package_digest.to_string(),
        }],
        attestations: vec![Attestation {
            kind: "sigstore".to_string(),
            subject_digest: package_digest.to_string(),
            predicate_type: Some("https://slsa.dev/provenance/v1".to_string()),
            statement: json!({"subject": [{"name": "demo", "digest": package_digest}], "predicate": {"builder": "ci"}}),
        }],
    }
}

#[test]
fn valid_detached_signature_and_attestation_are_accepted_and_bounded() {
    let package_digest = digest();
    let provenance = sample_provenance(&package_digest);
    validate_provenance(&provenance, &package_digest).unwrap();
    let serialized = serde_json::to_string(&provenance).unwrap();
    let parsed: PackageProvenance = serde_json::from_str(&serialized).unwrap();
    assert_eq!(parsed, provenance);

    // Empty provenance lists are valid.
    validate_provenance(&PackageProvenance::default(), &package_digest).unwrap();

    let mut wrong_signature = provenance.clone();
    wrong_signature.signatures[0].signed_digest = format!("sha256:{}", "e".repeat(64));
    let error = validate_provenance(&wrong_signature, &package_digest).unwrap_err();
    assert!(error.to_string().contains("signed_digest"), "{error}");

    let mut wrong_subject = provenance.clone();
    wrong_subject.attestations[0].subject_digest = format!("sha256:{}", "e".repeat(64));
    let error = validate_provenance(&wrong_subject, &package_digest).unwrap_err();
    assert!(error.to_string().contains("subject_digest"), "{error}");

    let mut unknown_algorithm = provenance.clone();
    unknown_algorithm.signatures[0].algorithm = "rot13".to_string();
    let error = validate_provenance(&unknown_algorithm, &package_digest).unwrap_err();
    assert!(error.to_string().contains("algorithm"), "{error}");

    let mut empty_publisher = provenance.clone();
    empty_publisher.publisher = Some(String::new());
    assert!(validate_provenance(&empty_publisher, &package_digest).is_err());

    let mut empty_key = provenance.clone();
    empty_key.signatures[0].key_id.clear();
    assert!(validate_provenance(&empty_key, &package_digest).is_err());

    let mut empty_signature = provenance.clone();
    empty_signature.signatures[0].signature.clear();
    assert!(validate_provenance(&empty_signature, &package_digest).is_err());

    let mut oversized_signature = provenance.clone();
    oversized_signature.signatures[0].signature = "a".repeat(MAX_SIGNATURE_BYTES + 1);
    let error = validate_provenance(&oversized_signature, &package_digest).unwrap_err();
    assert!(error.to_string().contains("signature exceeds"), "{error}");

    let mut oversized_statement = provenance.clone();
    oversized_statement.attestations[0].statement =
        json!({"blob": "a".repeat(MAX_ATTESTATION_STATEMENT_BYTES + 1)});
    let error = validate_provenance(&oversized_statement, &package_digest).unwrap_err();
    assert!(error.to_string().contains("statement exceeds"), "{error}");

    assert!(validate_provenance(&provenance, "not-a-digest").is_err());
}

#[test]
fn lockfile_roundtrips_provenance_and_rejects_digest_mismatch() {
    let package_digest = digest();
    let locked = LockedPackage {
        name: "demo".to_string(),
        version: "1.0.0".to_string(),
        source: "local:/tmp/demo".to_string(),
        source_origin: None,
        resolved: ResolvedSource::default(),
        capabilities: vec!["tool:register".to_string()],
        installed_path: Some("demo/1.0.0".to_string()),
        digest: Some(package_digest.clone()),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: Some(sample_provenance(&package_digest)),
        previous: None,
    };
    let mut lockfile = Lockfile::new();
    lockfile.upsert(locked.clone());
    let text = lockfile.to_json_string().unwrap();
    let parsed = Lockfile::parse(&text).unwrap();
    assert_eq!(parsed.get("demo").unwrap(), &locked);
    assert_eq!(parsed.to_json_string().unwrap(), text);

    let mut mismatched = locked;
    mismatched.provenance = Some(sample_provenance(&format!("sha256:{}", "e".repeat(64))));
    let mut bad_lock = Lockfile::new();
    bad_lock.upsert(mismatched);
    let error = bad_lock.to_json_string().unwrap_err();
    assert!(error.to_string().contains("does not match"), "{error}");
}

#[tokio::test]
async fn provenance_does_not_bypass_capability_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));
    let installed = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let package_digest = installed.digest.clone().unwrap();

    // Attach valid provenance to the existing lockfile entry.
    let lock_path = temp.path().join("config/packages.lock");
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
    let provenance = serde_json::to_value(sample_provenance(&package_digest)).unwrap();
    document["packages"][0]["provenance"] = provenance;
    fs::write(&lock_path, serde_json::to_string_pretty(&document).unwrap()).unwrap();
    let loaded = Lockfile::load(&lock_path).unwrap();
    assert!(loaded.get("demo").unwrap().provenance.is_some());

    write_package(
        &source,
        "demo",
        "1.1.0",
        &["tool:register", "session:write"],
    );
    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        loom_packages::PackageError::ConsentRequired { .. }
    ));
    assert_eq!(manager.list().unwrap()[0].version, "1.0.0");

    manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(manager.list().unwrap()[0].version, "1.1.0");
}

#[tokio::test]
async fn update_preserves_provenance_generation_for_rollback() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));
    let installed = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let package_digest = installed.digest.clone().unwrap();
    let provenance = sample_provenance(&package_digest);

    let lock_path = temp.path().join("config/packages.lock");
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
    document["packages"][0]["provenance"] = serde_json::to_value(&provenance).unwrap();
    fs::write(
        &lock_path,
        serde_json::to_string_pretty(&document).unwrap() + "\n",
    )
    .unwrap();

    write_package(&source, "demo", "1.1.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    assert!(updated[0].provenance.is_none());
    assert_eq!(
        updated[0].previous.as_ref().unwrap().provenance,
        Some(provenance.clone())
    );

    let rolled = manager.rollback(PackageScope::User, "demo").unwrap();
    assert_eq!(rolled.version, "1.0.0");
    assert_eq!(rolled.provenance, Some(provenance));
    assert_eq!(rolled.digest.as_deref(), Some(package_digest.as_str()));
}
