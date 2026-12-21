//! Host-parameterized layered TOML config file loading.
//!
//! Hosts own their config schema, default layer, trust rule, and merge
//! semantics; the runtime only handles file I/O and TOML parsing errors
//! consistently.

use std::path::Path;

use loom_core::LoomError;
use serde::de::DeserializeOwned;

/// Load one TOML config file. A missing file yields `Ok(None)`; other read
/// failures and parse failures return a config error naming the path.
pub fn load_config_file<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LoomError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(LoomError::config(format!(
                "failed to read config file `{}`: {error}",
                path.display()
            )));
        }
    };
    let value = toml::from_str::<T>(&contents).map_err(|error| {
        LoomError::config(format!(
            "failed to parse config file `{}`: {error}",
            path.display()
        ))
    })?;
    Ok(Some(value))
}

/// Load the user and project config layers in order, independent of how the
/// host decides to merge them.
pub fn load_config_layers<T: DeserializeOwned>(
    user_path: Option<&Path>,
    project_path: Option<&Path>,
) -> Result<(Option<T>, Option<T>), LoomError> {
    let user = match user_path {
        Some(path) => load_config_file(path)?,
        None => None,
    };
    let project = match project_path {
        Some(path) => load_config_file(path)?,
        None => None,
    };
    Ok((user, project))
}

/// Load both layers, then let the host provide the default user layer, the
/// trust decision derived from that user layer, and the merge closure applied
/// only when a project file exists.
pub fn load_layered_toml<T, D, Trust, Merge>(
    user_path: Option<&Path>,
    project_path: Option<&Path>,
    default: D,
    project_trusted: Trust,
    merge: Merge,
) -> Result<T, LoomError>
where
    T: DeserializeOwned,
    D: FnOnce() -> T,
    Trust: FnOnce(&T) -> bool,
    Merge: FnOnce(T, T, bool) -> T,
{
    let (user, project) = load_config_layers::<T>(user_path, project_path)?;
    let base = user.unwrap_or_else(default);
    match project {
        Some(project) => {
            let trusted = project_trusted(&base);
            Ok(merge(base, project, trusted))
        }
        None => Ok(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    struct TestConfig {
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        trust_project: bool,
    }

    #[test]
    fn missing_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let loaded: Option<TestConfig> = load_config_file(&path).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn read_error_and_parse_error_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let read_error = load_config_file::<TestConfig>(dir.path()).unwrap_err();
        assert!(
            read_error.message.contains("failed to read config file"),
            "{read_error}"
        );
        assert!(
            read_error
                .message
                .contains(&dir.path().display().to_string()),
            "{read_error}"
        );

        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "not = { valid").unwrap();
        let parse_error = load_config_file::<TestConfig>(&path).unwrap_err();
        assert!(
            parse_error.message.contains("failed to parse config file"),
            "{parse_error}"
        );
        assert!(
            parse_error.message.contains(&path.display().to_string()),
            "{parse_error}"
        );
    }

    #[test]
    fn layered_loader_applies_host_trust_and_merge() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.toml");
        let project = dir.path().join("project.toml");
        std::fs::write(&user, "value = \"user\"\ntrust_project = true\n").unwrap();
        std::fs::write(&project, "value = \"project\"\n").unwrap();
        let seen_trust = std::cell::Cell::new(None);
        let merged = load_layered_toml(
            Some(&user),
            Some(&project),
            TestConfig::default,
            |base| base.trust_project,
            |base, overlay, trusted| {
                seen_trust.set(Some(trusted));
                TestConfig {
                    value: if trusted { overlay.value } else { base.value },
                    trust_project: base.trust_project,
                }
            },
        )
        .unwrap();
        assert_eq!(seen_trust.get(), Some(true));
        assert_eq!(merged.value.as_deref(), Some("project"));
    }

    #[test]
    fn layered_loader_uses_default_and_skips_missing_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("missing.toml");
        let loaded = load_layered_toml::<TestConfig, _, _, _>(
            None,
            Some(&project),
            || TestConfig {
                value: Some("default".to_string()),
                trust_project: false,
            },
            |base| base.trust_project,
            |_, overlay, _| overlay,
        )
        .unwrap();
        assert_eq!(loaded.value.as_deref(), Some("default"));
        assert!(!loaded.trust_project);
    }
}
