use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use loom_tui::external_editor::{
    ExternalEditorError, edit_text, resolve_editor_command, spawn_editor, split_editor_command,
};

fn success_status() -> ExitStatus {
    Command::new("true").status().expect("run true")
}

fn failure_status() -> ExitStatus {
    Command::new("false").status().expect("run false")
}

#[test]
fn split_editor_command_handles_quotes_escapes_and_errors() {
    assert_eq!(split_editor_command("vi").unwrap(), vec!["vi".to_string()]);
    assert_eq!(
        split_editor_command("code --wait").unwrap(),
        vec!["code".to_string(), "--wait".to_string()]
    );
    assert_eq!(
        split_editor_command("\"/path with spaces/editor\" --flag").unwrap(),
        vec!["/path with spaces/editor".to_string(), "--flag".to_string()]
    );
    assert_eq!(
        split_editor_command("'single quoted' plain\\ value").unwrap(),
        vec!["single quoted".to_string(), "plain value".to_string()]
    );
    assert_eq!(
        split_editor_command("\"escaped \\\" quote\"").unwrap(),
        vec!["escaped \" quote".to_string()]
    );
    assert!(matches!(
        split_editor_command("   "),
        Err(ExternalEditorError::EmptyCommand)
    ));
    assert!(matches!(
        split_editor_command("\"unterminated"),
        Err(ExternalEditorError::UnterminatedQuote(_))
    ));
}

#[test]
fn resolve_editor_command_prefers_visual_then_editor_then_vi() {
    let env = |key: &str| match key {
        "VISUAL" => Some("visual --wait".to_string()),
        "EDITOR" => Some("editor".to_string()),
        _ => None,
    };
    assert_eq!(
        resolve_editor_command(&env).unwrap(),
        vec!["visual".to_string(), "--wait".to_string()]
    );

    let env = |key: &str| match key {
        "VISUAL" => Some("  ".to_string()),
        "EDITOR" => Some("nano".to_string()),
        _ => None,
    };
    assert_eq!(
        resolve_editor_command(&env).unwrap(),
        vec!["nano".to_string()]
    );

    let env = |_key: &str| None;
    assert_eq!(
        resolve_editor_command(&env).unwrap(),
        vec!["vi".to_string()]
    );
}

#[test]
fn edit_text_writes_initial_text_reads_result_and_removes_temp_file() {
    let mut seen_path = PathBuf::new();
    let mut seen_command: Vec<String> = Vec::new();
    let result = edit_text(
        "initial text",
        &|key| (key == "EDITOR").then(|| "fake --flag".to_string()),
        &mut |path, command| {
            seen_path = path.to_path_buf();
            seen_command = command.to_vec();
            assert_eq!(fs::read_to_string(path).unwrap(), "initial text");
            fs::write(path, "edited text\n").unwrap();
            Ok(success_status())
        },
    )
    .unwrap();
    assert_eq!(result, "edited text\n");
    assert_eq!(seen_command, vec!["fake".to_string(), "--flag".to_string()]);
    assert!(!seen_path.exists(), "temp editor file must be removed");
}

#[test]
fn edit_text_keeps_initial_text_on_nonzero_exit_and_removes_temp() {
    let path = RefCell::new(PathBuf::new());
    let error = edit_text(
        "keep me",
        &|key| (key == "VISUAL").then(|| "false".to_string()),
        &mut |temp, _command| {
            *path.borrow_mut() = temp.to_path_buf();
            Ok(failure_status())
        },
    )
    .unwrap_err();
    assert!(matches!(error, ExternalEditorError::NonZeroExit(Some(1))));
    assert!(
        !path.borrow().exists(),
        "temp editor file must be removed on failure"
    );
}

#[test]
fn edit_text_reports_spawn_failure_and_removes_temp() {
    let path = RefCell::new(PathBuf::new());
    let error = edit_text(
        "content",
        &|key| (key == "EDITOR").then(|| "missing-editor --wait".to_string()),
        &mut |temp, _command| {
            *path.borrow_mut() = temp.to_path_buf();
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not found",
            ))
        },
    )
    .unwrap_err();
    match error {
        ExternalEditorError::Spawn { program, .. } => {
            assert_eq!(program, "missing-editor");
        }
        other => panic!("expected spawn error, got {other:?}"),
    }
    assert!(!path.borrow().exists());
}

#[cfg(unix)]
#[test]
fn edit_text_runs_fake_editor_script_from_injected_env() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-editor.sh");
    fs::write(
        &script,
        "#!/bin/sh\nfor last; do :; done\nprintf 'from script\\nsecond line' > \"$last\"\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();

    let env = |key: &str| (key == "VISUAL").then(|| format!("{} --ignored", script.display()));
    let result = edit_text("initial", &env, &mut spawn_editor).unwrap();
    assert_eq!(result, "from script\nsecond line");
}

#[cfg(unix)]
#[test]
fn fake_editor_script_nonzero_exit_does_not_hang() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fail-editor.sh");
    fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();

    let env = |key: &str| (key == "EDITOR").then(|| script.display().to_string());
    let error = edit_text("initial", &env, &mut spawn_editor).unwrap_err();
    assert!(matches!(error, ExternalEditorError::NonZeroExit(Some(3))));
}
