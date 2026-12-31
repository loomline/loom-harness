//! Deterministic core for the external-editor escape hatch.
//!
//! The runner restores the terminal, calls [`edit_text_from_env`], always
//! re-enters the terminal, and then applies the result to the composer. The
//! core keeps environment lookup and process spawning injectable so tests can
//! use fake editors without touching the real terminal.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum edited text size accepted back from the external editor (4 MiB).
pub const MAX_EDITOR_BYTES: usize = 4 * 1024 * 1024;

/// Failure while resolving the editor, staging the temp file, or running the
/// editor.
#[derive(Debug)]
pub enum ExternalEditorError {
    /// The editor command resolved to no program.
    EmptyCommand,
    /// The editor command has an unterminated quote.
    UnterminatedQuote(String),
    /// Creating or writing the temporary text file failed.
    TempFile(io::Error),
    /// Writing the initial composer text failed.
    Write(io::Error),
    /// Starting or waiting for the editor process failed.
    Spawn {
        /// Program that failed to start.
        program: String,
        /// Underlying IO error.
        error: io::Error,
    },
    /// The editor exited unsuccessfully.
    NonZeroExit(Option<i32>),
    /// Reading the edited text back failed.
    Read(io::Error),
}

impl fmt::Display for ExternalEditorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCommand => f.write_str("editor command is empty"),
            Self::UnterminatedQuote(command) => {
                write!(f, "unterminated quote in editor command `{command}`")
            }
            Self::TempFile(error) => write!(f, "failed to create temp file: {error}"),
            Self::Write(error) => write!(f, "failed to write temp file: {error}"),
            Self::Spawn { program, error } => {
                write!(f, "failed to start editor `{program}`: {error}")
            }
            Self::NonZeroExit(Some(code)) => {
                write!(f, "editor exited with status {code}")
            }
            Self::NonZeroExit(None) => f.write_str("editor terminated by signal"),
            Self::Read(error) => write!(f, "failed to read edited text: {error}"),
        }
    }
}

impl std::error::Error for ExternalEditorError {}

/// Split a simple editor command line into program and arguments.
///
/// Supports whitespace separation, single/double quotes, and backslash escapes
/// outside single quotes. Enough for `$VISUAL`/`$EDITOR` values such as
/// `code --wait` or `"/path with spaces/editor" --flag`.
pub fn split_editor_command(raw: &str) -> Result<Vec<String>, ExternalEditorError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if active == '"' && ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if !current.is_empty() {
                        parts.push(std::mem::take(&mut current));
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return Err(ExternalEditorError::UnterminatedQuote(raw.to_string()));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if parts.is_empty() {
        return Err(ExternalEditorError::EmptyCommand);
    }
    Ok(parts)
}

/// Resolve `$VISUAL`, then `$EDITOR`, then fallback `vi` into argv.
pub fn resolve_editor_command(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, ExternalEditorError> {
    for key in ["VISUAL", "EDITOR"] {
        if let Some(value) = env(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return split_editor_command(trimmed);
            }
        }
    }
    split_editor_command("vi")
}

struct PrivateEditorTemp {
    dir: PathBuf,
    path: PathBuf,
}

impl PrivateEditorTemp {
    fn create() -> io::Result<(Self, fs::File)> {
        use std::fs::DirBuilder;
        use std::time::{SystemTime, UNIX_EPOCH};

        let directory = std::env::temp_dir();
        let pid = std::process::id();
        let mut last_err = None;
        for _ in 0..100 {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = directory.join(format!("loom-tui-edit-{pid}-{nanos:x}-{sequence}"));
            let mut dir_builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dir_builder.mode(0o700);
            }
            match dir_builder.create(&dir) {
                Ok(()) => {
                    let path = dir.join("prompt.md");
                    let mut opts = OpenOptions::new();
                    opts.write(true).read(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                    }
                    match opts.open(&path) {
                        Ok(file) => return Ok((Self { dir, path }, file)),
                        Err(error) => {
                            let _ = fs::remove_dir(&dir);
                            return Err(error);
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique temp editor file",
            )
        }))
    }

    fn read_to_string(&self) -> io::Result<String> {
        use std::io::Read;
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let file = opts.open(&self.path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "temp editor file is not a regular file",
            ));
        }
        let mut buf = Vec::new();
        file.take((MAX_EDITOR_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)?;
        if buf.len() > MAX_EDITOR_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("edited text exceeds maximum size of {MAX_EDITOR_BYTES} bytes"),
            ));
        }
        String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

impl Drop for PrivateEditorTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Run the configured editor on `initial` and return the edited text.
///
/// The temp file and its private directory are always removed before returning,
/// including on editor failure or non-zero exit.
pub fn edit_text(
    initial: &str,
    env: &dyn Fn(&str) -> Option<String>,
    run: &mut dyn FnMut(&Path, &[String]) -> io::Result<ExitStatus>,
) -> Result<String, ExternalEditorError> {
    let command = resolve_editor_command(env)?;
    let (temp, mut file) = PrivateEditorTemp::create().map_err(ExternalEditorError::TempFile)?;
    let write_result = file
        .write_all(initial.as_bytes())
        .and_then(|_| file.flush());
    drop(file);
    if let Err(error) = write_result {
        return Err(ExternalEditorError::Write(error));
    }
    run(&temp.path, &command)
        .map_err(|error| ExternalEditorError::Spawn {
            program: command[0].clone(),
            error,
        })
        .and_then(|status| {
            if status.success() {
                temp.read_to_string().map_err(ExternalEditorError::Read)
            } else {
                Err(ExternalEditorError::NonZeroExit(status.code()))
            }
        })
}

/// Spawn an editor process with inherited stdio, waiting for it to exit.
pub fn spawn_editor(path: &Path, command: &[String]) -> io::Result<ExitStatus> {
    let Some((program, args)) = command.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "editor command is empty",
        ));
    };
    Command::new(program).args(args).arg(path).status()
}

/// Edit `initial` using `$VISUAL`/`$EDITOR` (fallback `vi`) and inherited
/// terminal stdio. Callers restore the terminal before and re-enter after.
pub fn edit_text_from_env(initial: &str) -> Result<String, ExternalEditorError> {
    edit_text(initial, &|key| std::env::var(key).ok(), &mut spawn_editor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_file_uses_private_dir_md_suffix_and_cleans_up_dir() {
        let mut seen_path = PathBuf::new();
        let mut seen_dir = PathBuf::new();
        let env = |key: &str| (key == "EDITOR").then(|| "fake".to_string());
        let result = edit_text("hello", &env, &mut |path, _| {
            seen_path = path.to_path_buf();
            seen_dir = path.parent().expect("private parent dir").to_path_buf();
            assert_eq!(path.extension().and_then(|s| s.to_str()), Some("md"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = fs::metadata(&seen_dir).unwrap().permissions().mode() & 0o777;
                let file_mode = fs::metadata(&seen_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700, "temp dir mode was {dir_mode:#o}");
                assert_eq!(file_mode, 0o600, "temp file mode was {file_mode:#o}");
            }
            fs::write(path, "updated").unwrap();
            Command::new("true").status()
        })
        .unwrap();
        assert_eq!(result, "updated");
        assert!(!seen_path.exists());
        assert!(!seen_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn edit_text_refuses_symlink_replacement_on_read() {
        let target = tempfile::NamedTempFile::new().unwrap();
        fs::write(target.path(), "secret").unwrap();
        let env = |key: &str| (key == "EDITOR").then(|| "fake".to_string());
        let error = edit_text("hello", &env, &mut |path, _| {
            fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(target.path(), path).unwrap();
            Command::new("true").status()
        })
        .unwrap_err();
        assert!(matches!(error, ExternalEditorError::Read(_)));
    }

    #[cfg(unix)]
    #[test]
    fn edit_text_refuses_fifo_replacement_on_read() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let env = |key: &str| (key == "EDITOR").then(|| "fake".to_string());
        let error = edit_text("hello", &env, &mut |path, _| {
            fs::remove_file(path).unwrap();
            let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
            Command::new("true").status()
        })
        .unwrap_err();
        match error {
            ExternalEditorError::Read(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidData),
            other => panic!("expected Read(InvalidData), got {other:?}"),
        }
    }

    #[test]
    fn edit_text_rejects_oversized_file() {
        let env = |key: &str| (key == "EDITOR").then(|| "fake".to_string());
        let error = edit_text("hello", &env, &mut |path, _| {
            fs::write(path, vec![b'x'; MAX_EDITOR_BYTES + 1]).unwrap();
            Command::new("true").status()
        })
        .unwrap_err();
        match error {
            ExternalEditorError::Read(err) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert!(err.to_string().contains("exceeds maximum size"));
            }
            other => panic!("expected Read(InvalidData), got {other:?}"),
        }
    }
}
