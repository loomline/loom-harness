//! Static Lua syntax checks that compile source without executing it.
//!
//! Package inspection and installation use this to reject syntax errors in
//! entry files and stubs without running any top-level code.

use std::path::Path;

use loom_core::LoomError;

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
