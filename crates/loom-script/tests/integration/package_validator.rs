use std::fs;
use std::path::Path;

use loom_ext::abi::parse_abi_manifest_toml;
use loom_packages::PackageValidator;
use loom_script::LuaPackageValidator;
use tempfile::tempdir;

fn write_package(dir: &Path, manifest: &str, entry: &str, source: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("manifest.toml"), manifest).unwrap();
    fs::write(dir.join(entry), source).unwrap();
}

#[test]
fn lua_validator_rejects_invalid_lua_entries() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();

    for (runtime_line, dir_name) in [("", "absent-runtime"), ("runtime = \"lua\"\n", "lua")] {
        let dir = temp.path().join(dir_name);
        let manifest_source = format!(
            "name = \"broken-pkg\"\nversion = \"1.0.0\"\n{runtime_line}entry = \"main.lua\"\n"
        );
        write_package(&dir, &manifest_source, "main.lua", "function broken(\n");
        let manifest = parse_abi_manifest_toml(&manifest_source).unwrap();
        let error = validator.validate(&manifest, &dir).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("package `broken-pkg` entry `main.lua` has invalid Lua syntax"),
            "{message}"
        );
        assert_eq!(error.kind(), loom_core::ErrorKind::Config);
    }
}

#[test]
fn lua_validator_accepts_valid_lua_without_executing_it() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();
    let source = "error('must not run')\nlocal value = 1\n";
    let manifest_source = "name = \"good-pkg\"\nversion = \"1.0.0\"\nruntime = \"lua\"\n";
    let dir = temp.path().join("good");
    write_package(&dir, manifest_source, "main.lua", source);
    let manifest = parse_abi_manifest_toml(manifest_source).unwrap();
    validator.validate(&manifest, &dir).unwrap();
}

#[test]
fn lua_validator_skips_other_runtimes() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();
    let manifest_source =
        "name = \"python-pkg\"\nversion = \"1.0.0\"\nruntime = \"python\"\nentry = \"main.py\"\n";
    let dir = temp.path().join("python");
    write_package(&dir, manifest_source, "main.py", "def broken(:\n");
    let manifest = parse_abi_manifest_toml(manifest_source).unwrap();
    validator.validate(&manifest, &dir).unwrap();
}

#[test]
fn lua_validator_and_discovery_accept_pure_resource_packages_without_lua_entry() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();

    let dir = temp.path().join("skill-pack");
    fs::create_dir_all(dir.join("skills/deploy")).unwrap();
    let manifest_source =
        "name = \"skill-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n";
    fs::write(dir.join("manifest.toml"), manifest_source).unwrap();
    fs::write(
        dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy skill\n---\nDeploy body.\n",
    )
    .unwrap();
    let manifest = parse_abi_manifest_toml(manifest_source).unwrap();

    // Pure resource packages without main.lua must validate cleanly.
    validator.validate(&manifest, &dir).unwrap();

    // Lua discovery must skip pure resource packages with zero specs and zero load errors.
    let discovered = loom_script::discover_lua_specs_in_dirs(
        &[],
        std::slice::from_ref(&dir),
        &[],
        &std::collections::BTreeMap::new(),
    );
    assert!(discovered.specs.is_empty(), "{:?}", discovered.specs);
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
}

#[test]
fn lua_validator_still_rejects_empty_package_missing_entry() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();

    let dir = temp.path().join("empty-pkg");
    fs::create_dir_all(&dir).unwrap();
    let manifest_source = "name = \"empty-pkg\"\nversion = \"1.0.0\"\n";
    fs::write(dir.join("manifest.toml"), manifest_source).unwrap();
    let manifest = parse_abi_manifest_toml(manifest_source).unwrap();

    let err = validator.validate(&manifest, &dir).unwrap_err();
    assert!(
        err.to_string().contains("could not be read"),
        "package declaring no resources and no entry must still fail: {err}"
    );
}

#[test]
fn lua_validator_still_validates_legacy_package_with_skills_and_main_lua() {
    let temp = tempdir().unwrap();
    let validator = LuaPackageValidator::new();

    let dir = temp.path().join("legacy-pkg");
    fs::create_dir_all(dir.join("skills/deploy")).unwrap();
    let manifest_source =
        "name = \"legacy-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n";
    write_package(&dir, manifest_source, "main.lua", "function broken(\n");
    fs::write(
        dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy skill\n---\nDeploy body.\n",
    )
    .unwrap();
    let manifest = parse_abi_manifest_toml(manifest_source).unwrap();

    let err = validator.validate(&manifest, &dir).unwrap_err();
    assert!(
        err.to_string().contains("invalid Lua syntax"),
        "legacy package shipping main.lua alongside skills must still validate main.lua: {err}"
    );
}

#[test]
fn lua_discovery_allows_lua_package_depending_on_pure_resource_package() {
    let temp = tempdir().unwrap();

    let resource_pkg = temp.path().join("skill-pack");
    fs::create_dir_all(resource_pkg.join("skills/deploy")).unwrap();
    fs::write(
        resource_pkg.join("manifest.toml"),
        "name = \"skill-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n",
    )
    .unwrap();
    fs::write(
        resource_pkg.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy skill\n---\nDeploy body.\n",
    )
    .unwrap();

    let consumer_pkg = temp.path().join("consumer-ext");
    write_package(
        &consumer_pkg,
        "name = \"consumer-ext\"\nversion = \"1.0.0\"\nentry = \"main.lua\"\ndepends_on = [\"skill-pack\"]\n",
        "main.lua",
        "local ok = true\n",
    );

    let discovered = loom_script::discover_lua_specs_in_dirs(
        &[],
        &[resource_pkg, consumer_pkg],
        &[],
        &std::collections::BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "Lua package depending on a pure resource package must not fail discovery: {:?}",
        discovered.load_errors
    );
    let ids: Vec<&str> = discovered.specs.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["consumer-ext"]);
}
