//! Verification that the base tool suite executes against virtual
//! `FsBackend`, `ShellBackend`, and `SearchBackend` implementations bound to a
//! host-nonexistent `/virtual/workspace`, plus local workdir and confinement
//! checks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, ErrorKind, Tool, ToolContext, ToolResult};
use loom_tools::{
    BaseToolsConfig, FsBackend, FsError, FsMetadata, FsWriteOptions, GlobRequest, GrepRequest,
    LocalShellBackend, ReadTool, SearchBackend, ShellBackend, ShellExecOutput, ShellExecRequest,
    ShellOutputSink, base_tools,
};
use serde_json::json;

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "c1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        ..Default::default()
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Default)]
struct MemoryFs {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    write_options: Mutex<Vec<FsWriteOptions>>,
}

#[async_trait]
impl FsBackend for MemoryFs {
    async fn metadata(
        &self,
        path: &Path,
        cancel: CancellationToken,
    ) -> Result<FsMetadata, FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("cancelled"));
        }
        let files = self.files.lock().unwrap();
        let data = files
            .get(path)
            .ok_or_else(|| FsError::tool_error(format!("not found: {}", path.display())))?;
        Ok(FsMetadata {
            len: data.len() as u64,
            is_file: true,
            is_dir: false,
            is_symlink: false,
        })
    }

    async fn read_bytes(&self, path: &Path, cancel: CancellationToken) -> Result<Vec<u8>, FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("cancelled"));
        }
        let files = self.files.lock().unwrap();
        files
            .get(path)
            .cloned()
            .ok_or_else(|| FsError::tool_error(format!("not found: {}", path.display())))
    }

    async fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        options: FsWriteOptions,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("cancelled"));
        }
        if options.confine_to_workspace && !path.starts_with(&options.root) {
            return Err(FsError::permission(format!(
                "refusing to write outside workspace root: {}",
                options.display_path
            )));
        }
        self.write_options.lock().unwrap().push(options);
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }
}

struct VirtualShell {
    seen: Mutex<Vec<(String, PathBuf)>>,
}

#[async_trait]
impl ShellBackend for VirtualShell {
    async fn exec(
        &self,
        request: ShellExecRequest,
        _cancel: CancellationToken,
        _on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        self.seen
            .lock()
            .unwrap()
            .push((request.command.clone(), request.workdir.clone()));
        Ok(ShellExecOutput::Exited {
            output: format!(
                "virtual-exec@{}::{}",
                request.workdir.display(),
                request.command
            ),
            exit_code: Some(0),
            signal: None,
        })
    }
}

struct VirtualSearch {
    fs: Arc<MemoryFs>,
}

#[async_trait]
impl SearchBackend for VirtualSearch {
    async fn glob(&self, request: GlobRequest, _cancel: CancellationToken) -> ToolResult {
        let files = self.fs.files.lock().unwrap();
        let mut names: Vec<String> = files
            .keys()
            .filter_map(|path| path.strip_prefix(&request.root).ok())
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .filter(|name| {
                request.pattern == "**/*"
                    || request
                        .pattern
                        .strip_prefix("**/*.")
                        .is_some_and(|ext| name.ends_with(&format!(".{ext}")))
            })
            .collect();
        names.sort();
        if names.is_empty() {
            ToolResult::text("no matches")
        } else {
            ToolResult::text(names.join("\n"))
        }
    }

    async fn grep(&self, request: GrepRequest, _cancel: CancellationToken) -> ToolResult {
        let files = self.fs.files.lock().unwrap();
        let mut lines = Vec::new();
        for (path, bytes) in files.iter() {
            let Ok(rel) = path.strip_prefix(&request.root) else {
                continue;
            };
            let text = String::from_utf8_lossy(bytes);
            for (idx, line) in text.lines().enumerate() {
                if line.contains(&request.pattern) {
                    lines.push(format!("{}:{}: {}", rel.display(), idx + 1, line));
                }
            }
        }
        if lines.is_empty() {
            ToolResult::text("no matches")
        } else {
            ToolResult::text(lines.join("\n"))
        }
    }
}

#[tokio::test]
async fn base_tools_operate_on_virtual_workspace_without_host_fs() {
    let root = Path::new("/virtual/workspace");
    assert!(
        !root.exists(),
        "test requires a host-nonexistent virtual root"
    );

    let fs_backend = Arc::new(MemoryFs::default());
    let shell_backend = Arc::new(VirtualShell {
        seen: Mutex::new(Vec::new()),
    });
    let search_backend = Arc::new(VirtualSearch {
        fs: Arc::clone(&fs_backend),
    });

    let tools = base_tools(
        root,
        BaseToolsConfig::new()
            .with_file_backend(Arc::clone(&fs_backend) as Arc<dyn FsBackend>)
            .with_shell_backend(Arc::clone(&shell_backend) as Arc<dyn ShellBackend>)
            .with_search_backend(search_backend)
            .with_workspace_confinement(true),
    );
    let find = |name: &str| tools.iter().find(|t| t.name() == name).unwrap();

    // write
    let write_res = find("write")
        .execute(
            json!({"path": "sub/hello.txt", "content": "alpha\nbeta\ngamma\n"}),
            ctx("write"),
        )
        .await;
    assert!(!write_res.is_error, "{write_res:?}");
    assert_eq!(text_of(&write_res), "wrote 17 bytes to sub/hello.txt");

    // read
    let read_res = find("read")
        .execute(json!({"path": "sub/hello.txt"}), ctx("read"))
        .await;
    assert!(!read_res.is_error, "{read_res:?}");
    assert_eq!(text_of(&read_res), "1: alpha\n2: beta\n3: gamma");

    // edit
    let edit_res = find("edit")
        .execute(
            json!({"path": "sub/hello.txt", "old_string": "beta", "new_string": "BETA"}),
            ctx("edit"),
        )
        .await;
    assert!(!edit_res.is_error, "{edit_res:?}");
    assert_eq!(
        fs_backend
            .files
            .lock()
            .unwrap()
            .get(&root.join("sub/hello.txt"))
            .unwrap(),
        b"alpha\nBETA\ngamma\n"
    );

    // confinement propagated to read, write, edit
    for tool_name in ["read", "write", "edit"] {
        let args = match tool_name {
            "read" => json!({"path": "/outside/secret.txt"}),
            "write" => json!({"path": "/outside/secret.txt", "content": "no"}),
            _ => json!({"path": "/outside/secret.txt", "old_string": "a", "new_string": "b"}),
        };
        let res = find(tool_name).execute(args, ctx(tool_name)).await;
        assert!(
            res.is_error,
            "{tool_name} must reject out-of-workspace path"
        );
        assert_eq!(res.error_kind_of(), Some(ErrorKind::Permission));
    }

    // Verify write options carried create_parents + confine_to_workspace.
    {
        let opts = fs_backend.write_options.lock().unwrap();
        assert_eq!(opts.len(), 2);
        assert!(opts[0].create_parents && opts[0].confine_to_workspace);
        assert!(!opts[1].create_parents && opts[1].confine_to_workspace);
    }

    // bash with relative workdir and explicit absolute virtual workdir
    let bash_rel = find("bash")
        .execute(json!({"command": "pwd", "workdir": "sub"}), ctx("bash"))
        .await;
    assert!(!bash_rel.is_error, "{bash_rel:?}");
    assert_eq!(
        text_of(&bash_rel),
        "virtual-exec@/virtual/workspace/sub::pwd"
    );

    let bash_abs = find("bash")
        .execute(
            json!({"command": "ls", "workdir": "/virtual/other"}),
            ctx("bash"),
        )
        .await;
    assert!(!bash_abs.is_error, "{bash_abs:?}");
    assert_eq!(text_of(&bash_abs), "virtual-exec@/virtual/other::ls");

    // glob
    let glob_res = find("glob")
        .execute(json!({"pattern": "**/*.txt"}), ctx("glob"))
        .await;
    assert!(!glob_res.is_error, "{glob_res:?}");
    assert_eq!(text_of(&glob_res), "sub/hello.txt");

    // grep
    let grep_res = find("grep")
        .execute(json!({"pattern": "BETA"}), ctx("grep"))
        .await;
    assert!(!grep_res.is_error, "{grep_res:?}");
    assert_eq!(text_of(&grep_res), "sub/hello.txt:2: BETA");

    assert!(
        !root.exists(),
        "virtual backend execution must never create the virtual root on host"
    );
}

#[tokio::test]
async fn local_shell_backend_rejects_missing_and_non_directory_workdirs() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();

    let backend = LocalShellBackend::new();
    let mut noop = |_s, _c: &str| {};

    let err_missing = backend
        .exec(
            ShellExecRequest {
                command: "echo hi".into(),
                workdir: missing,
                timeout: None,
            },
            CancellationToken::new(),
            &mut noop,
        )
        .await
        .unwrap_err();
    assert!(
        err_missing.contains("invalid workdir"),
        "unexpected error: {err_missing}"
    );

    let err_file = backend
        .exec(
            ShellExecRequest {
                command: "echo hi".into(),
                workdir: file,
                timeout: None,
            },
            CancellationToken::new(),
            &mut noop,
        )
        .await
        .unwrap_err();
    assert!(
        err_file.contains("invalid workdir") && err_file.contains("not a directory"),
        "unexpected error: {err_file}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_tool_with_confinement_refuses_symlink_escape() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "top-secret").unwrap();
    std::os::unix::fs::symlink(&secret, ws.join("escape.txt")).unwrap();

    let tool = ReadTool::new(&ws).with_workspace_confinement(true);
    let res = tool
        .execute(json!({"path": "escape.txt"}), ctx("read"))
        .await;
    assert!(res.is_error);
    assert_eq!(res.error_kind_of(), Some(ErrorKind::Permission));
}

#[tokio::test]
async fn default_fs_backend_confinement_blocks_escapes_for_dot_roots() {
    let backend = MemoryFs::default();
    let cancel = CancellationToken::new();
    for root_str in [".", "./"] {
        let root = Path::new(root_str);
        for escape in ["../secret", "../../etc/passwd", "/etc/passwd"] {
            let target = root.join(escape);
            let read_err = backend
                .verify_read_target(&target, root, escape, cancel.clone())
                .await
                .expect_err("read escape must be rejected");
            assert_eq!(
                read_err.kind,
                ErrorKind::Permission,
                "root={root_str} escape={escape}"
            );

            let opts = FsWriteOptions::new(root, escape).with_workspace_confinement(true);
            let write_err = backend
                .verify_write_target(&target, &opts, cancel.clone())
                .await
                .expect_err("write escape must be rejected");
            assert_eq!(
                write_err.kind,
                ErrorKind::Permission,
                "root={root_str} escape={escape}"
            );
        }

        let inside = root.join("sub/ok.txt");
        backend
            .verify_read_target(&inside, root, "sub/ok.txt", cancel.clone())
            .await
            .expect("in-workspace read must be allowed");
        let opts = FsWriteOptions::new(root, "sub/ok.txt").with_workspace_confinement(true);
        backend
            .verify_write_target(&inside, &opts, cancel.clone())
            .await
            .expect("in-workspace write must be allowed");
    }
}
