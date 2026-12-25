//! Static Lua syntax checks that compile source without executing it.
//!
//! Package inspection and installation use this to reject syntax errors in
//! entry files and stubs without running any top-level code.

use std::path::Path;

use loom_core::LoomError;
use loom_ext::abi::AbiManifest;
use loom_packages::{PackageError, PackageResult, PackageValidator};

const DEFAULT_LUA_ENTRY: &str = "main.lua";

/// Compiles `source` as a Lua chunk and discards the compiled function.
/// Runtime errors and side effects never execute; only syntax errors fail.
pub fn validate_lua_syntax(source: &str) -> Result<(), LoomError> {
    let lua = mlua::Lua::new();
    lua.load(source)
        .set_name("package.lua")
        .into_function()
        .map(|_| ())
        .map_err(|error| LoomError::config(format!("invalid Lua syntax: {error}")))
}

/// Reads `path` and runs [`validate_lua_syntax`] on its contents.
pub fn validate_lua_file(path: &Path) -> Result<(), LoomError> {
    let source = std::fs::read_to_string(path).map_err(|error| {
        LoomError::config(format!(
            "failed to read Lua file `{}`: {error}",
            path.display()
        ))
    })?;
    validate_lua_syntax(&source)
        .map_err(|error| LoomError::config(format!("{} in `{}`", error.message, path.display())))
}

/// Package-tree validator for Lua packages.
///
/// `loom-packages` stays runtime-agnostic and calls this injected validator on
/// install, update, inspect, and link. Packages declaring another `runtime`
/// are skipped; packages with no `runtime` field are treated as Lua to keep
/// existing manifests validating.
#[derive(Debug, Clone, Copy, Default)]
pub struct LuaPackageValidator;

impl LuaPackageValidator {
    pub fn new() -> Self {
        Self
    }
}

impl PackageValidator for LuaPackageValidator {
    fn validate(&self, manifest: &AbiManifest, package_dir: &Path) -> PackageResult<()> {
        if manifest
            .runtime
            .as_deref()
            .is_some_and(|runtime| runtime != "lua")
        {
            return Ok(());
        }
        if loom_packages::is_resource_only_package(manifest, package_dir) {
            return Ok(());
        }
        let entry = manifest.entry.as_deref().unwrap_or(DEFAULT_LUA_ENTRY);
        let entry_path = package_dir.join(entry);
        let source = std::fs::read_to_string(&entry_path).map_err(|error| {
            PackageError::Loom(LoomError::config(format!(
                "package `{}` entry `{entry}` could not be read: {error}",
                manifest.name
            )))
        })?;
        validate_lua_syntax(&source).map_err(|error| {
            PackageError::Loom(LoomError::config(format!(
                "package `{}` entry `{entry}` has invalid Lua syntax: {}",
                manifest.name, error.message
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ErrorKind;

    #[test]
    fn accepts_syntactically_valid_code_without_running_it() {
        let source = "error('must not run')\nloom.register_tool{ name = 'x', execute = function() return 1 end }\n";
        validate_lua_syntax(source).unwrap();
    }

    #[test]
    fn rejects_syntax_errors_as_config_errors() {
        let error = validate_lua_syntax("local function = end").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("invalid Lua syntax"), "{error}");
    }

    #[test]
    fn file_helper_reports_path_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.lua");
        std::fs::write(&path, "if then").unwrap();
        let error = validate_lua_file(&path).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("bad.lua"), "{error}");
        let missing = validate_lua_file(&dir.path().join("missing.lua")).unwrap_err();
        assert_eq!(missing.kind, ErrorKind::Config);
    }
}
