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
