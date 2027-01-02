//! Comprehensive integration tests for `loom-tools`: replaceable backends,
//! atomic multi-hunk fuzzy `edit`, structured diffs, `bash` `workdir`, and
//! image decode/resize/base64 budget enforcement.

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, MediaKind, MediaSource, Tool, ToolContext,
    ToolResult,
};
use loom_tools::image::{ImageProcessingConfig, process_image_bytes};
use loom_tools::{
    BaseToolsConfig, BashTool, EditTool, GlobRequest, GlobTool, GrepRequest, GrepTool, ReadTool,
    SearchBackend, ShellBackend, ShellExecOutput, ShellExecRequest, ShellOutputSink, ShellStream,
    WriteTool, base_tool_groups, base_tools,
};
use serde_json::json;
use tempfile::tempdir;

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "c1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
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

fn encode_image(img: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format)
        .expect("encode test image");
    out
}

fn noisy_rgb_image(w: u32, h: u32) -> DynamicImage {
    let mut buf = image::RgbImage::new(w, h);
    let mut seed: u32 = 0x1234_5678;
    for y in 0..h {
        for x in 0..w {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 24) as u8;
            let g = ((seed >> 16) as u8) ^ (x as u8);
            let b = ((seed >> 8) as u8) ^ (y as u8);
            buf.put_pixel(x, y, image::Rgb([r, g, b]));
        }
    }
    DynamicImage::ImageRgb8(buf)
}

fn noisy_rgba_image(w: u32, h: u32) -> DynamicImage {
    let mut buf = RgbaImage::new(w, h);
    let mut seed: u32 = 0x9e37_79b9;
    for y in 0..h {
        for x in 0..w {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 24) as u8;
            let g = (seed >> 16) as u8;
            let b = (seed >> 8) as u8;
            let a = if (x + y) % 5 == 0 { 128 } else { 255 };
            buf.put_pixel(x, y, Rgba([r, g, b, a]));
        }
    }
    DynamicImage::ImageRgba8(buf)
}

struct RecordingShellBackend {
    requests: Mutex<Vec<ShellExecRequest>>,
}

#[async_trait]
impl ShellBackend for RecordingShellBackend {
    async fn exec(
        &self,
        request: ShellExecRequest,
        _cancel: CancellationToken,
        on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        on_output(ShellStream::Stdout, "fake-out");
        let workdir = request.workdir.display().to_string();
        self.requests.lock().unwrap().push(request);
        Ok(ShellExecOutput::Exited {
            output: format!("ran in {workdir}"),
            exit_code: Some(0),
            signal: None,
        })
    }
}

struct RecordingSearchBackend {
    glob_calls: Mutex<Vec<GlobRequest>>,
    grep_calls: Mutex<Vec<GrepRequest>>,
}

#[async_trait]
impl SearchBackend for RecordingSearchBackend {
    async fn glob(&self, request: GlobRequest, _cancel: CancellationToken) -> ToolResult {
        self.glob_calls.lock().unwrap().push(request);
        ToolResult::text("virtual/file.rs")
    }

    async fn grep(&self, request: GrepRequest, _cancel: CancellationToken) -> ToolResult {
        self.grep_calls.lock().unwrap().push(request);
        ToolResult::text("virtual/file.rs:1: hit")
    }
}

#[tokio::test]
async fn custom_shell_and_search_backends_replace_local_impls() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir_all(&sub).unwrap();

    let shell = Arc::new(RecordingShellBackend {
        requests: Mutex::new(Vec::new()),
    });
    let search = Arc::new(RecordingSearchBackend {
        glob_calls: Mutex::new(Vec::new()),
        grep_calls: Mutex::new(Vec::new()),
    });

    let bash = BashTool::with_backend(dir.path(), shell.clone());
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let mut context = ctx("bash");
    context.updates = Some(loom_core::ToolUpdateSender::new(tx));
    let out = bash
        .execute(json!({"command": "echo hi", "workdir": "sub"}), context)
        .await;
    assert!(!out.is_error, "{out:?}");
    assert!(text_of(&out).contains("sub"));
    let update = rx.try_recv().unwrap();
    assert_eq!(update["kind"], "stdout_delta");
    assert_eq!(update["delta"], "fake-out");
    {
        let recorded = shell.requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].command, "echo hi");
        assert_eq!(recorded[0].workdir, sub);
    }

    let glob = GlobTool::with_backend(dir.path(), search.clone());
    let g_out = glob.execute(json!({"pattern": "*.rs"}), ctx("glob")).await;
    assert_eq!(text_of(&g_out), "virtual/file.rs");
    assert_eq!(search.glob_calls.lock().unwrap().len(), 1);

    let grep = GrepTool::with_backend(dir.path(), search.clone());
    let r_out = grep.execute(json!({"pattern": "hit"}), ctx("grep")).await;
    assert_eq!(text_of(&r_out), "virtual/file.rs:1: hit");
    assert_eq!(search.grep_calls.lock().unwrap().len(), 1);

    let tools = base_tools(
        dir.path(),
        BaseToolsConfig::new()
            .with_shell_backend(shell)
            .with_search_backend(search),
    );
    assert_eq!(tools.len(), 6);
    assert_eq!(base_tool_groups().len(), 3);
}

#[tokio::test]
async fn bash_validates_workdir_and_declares_workdir_annotation() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("pkg");
    fs::create_dir_all(&sub).unwrap();
    let file = dir.path().join("not_a_dir.txt");
    fs::write(&file, "hello").unwrap();

    let bash = BashTool::new(dir.path());
    let ann = bash.annotations();
    assert_eq!(ann.shell_command_arg.as_deref(), Some("command"));
    assert_eq!(ann.workdir_arg.as_deref(), Some("workdir"));

    let ok = bash
        .execute(json!({"command": "pwd", "workdir": "pkg"}), ctx("bash"))
        .await;
    assert!(!ok.is_error, "{ok:?}");
    let canon_sub = fs::canonicalize(&sub).unwrap();
    assert_eq!(
        PathBuf::from(text_of(&ok).trim()),
        canon_sub,
        "relative workdir must run inside subdirectory"
    );

    let other = tempdir().unwrap();
    let abs_ok = bash
        .execute(
            json!({"command": "pwd", "workdir": other.path().to_str().unwrap()}),
            ctx("bash"),
        )
        .await;
    assert!(!abs_ok.is_error, "{abs_ok:?}");
    assert_eq!(
        PathBuf::from(text_of(&abs_ok).trim()),
        fs::canonicalize(other.path()).unwrap()
    );

    let empty = bash
        .execute(json!({"command": "echo hi", "workdir": "   "}), ctx("bash"))
        .await;
    assert!(empty.is_error);
    assert_eq!(empty.error.unwrap().kind, ErrorKind::InvalidRequest);

    let missing = bash
        .execute(
            json!({"command": "echo hi", "workdir": "nope"}),
            ctx("bash"),
        )
        .await;
    assert!(missing.is_error);
    assert!(text_of(&missing).contains("invalid workdir"));

    let not_dir = bash
        .execute(
            json!({"command": "echo hi", "workdir": "not_a_dir.txt"}),
            ctx("bash"),
        )
        .await;
    assert!(not_dir.is_error);
    assert!(text_of(&not_dir).contains("not a directory"));
}

#[tokio::test]
async fn edit_multi_hunk_atomic_and_structured_diff() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("sample.rs");
    fs::write(&file, "fn one() {\n    1\n}\n\nfn two() {\n    2\n}\n").unwrap();

    let edit = EditTool::new(dir.path());
    let result = edit
        .execute(
            json!({
                "path": "sample.rs",
                "edits": [
                    {"old_string": "    1", "new_string": "    10"},
                    {"old_string": "    2", "new_string": "    20"}
                ]
            }),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(text_of(&result), "edited sample.rs (2 replacement(s))");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "fn one() {\n    10\n}\n\nfn two() {\n    20\n}\n"
    );

    let structured = result
        .structured_output
        .expect("edit must attach structured_output");
    assert_eq!(structured["kind"], "file_edit");
    assert_eq!(structured["path"], "sample.rs");
    assert_eq!(structured["replacements"], 2);
    assert_eq!(structured["match_modes"], json!(["exact", "exact"]));
    let unified = structured["unified_diff"].as_str().unwrap();
    assert!(unified.contains("--- a/sample.rs"), "{unified}");
    assert!(unified.contains("+++ b/sample.rs"), "{unified}");
    assert!(unified.contains("-    1"), "{unified}");
    assert!(unified.contains("+    10"), "{unified}");
    assert!(unified.contains("-    2"), "{unified}");
    assert!(unified.contains("+    20"), "{unified}");
    assert!(!structured["hunks"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn edit_rejects_overlap_and_mutual_exclusivity_without_modifying_file() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    let initial = "alpha beta gamma\n";
    fs::write(&file, initial).unwrap();
    let edit = EditTool::new(dir.path());

    let overlap = edit
        .execute(
            json!({
                "path": "a.txt",
                "edits": [
                    {"old_string": "alpha beta", "new_string": "X"},
                    {"old_string": "beta gamma", "new_string": "Y"}
                ]
            }),
            ctx("edit"),
        )
        .await;
    assert!(overlap.is_error);
    assert!(text_of(&overlap).contains("overlap"));
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);

    let both = edit
        .execute(
            json!({
                "path": "a.txt",
                "old_string": "alpha",
                "new_string": "ALPHA",
                "edits": [{"old_string": "beta", "new_string": "BETA"}]
            }),
            ctx("edit"),
        )
        .await;
    assert!(both.is_error);
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);

    let neither = edit.execute(json!({"path": "a.txt"}), ctx("edit")).await;
    assert!(neither.is_error);

    let empty_edits = edit
        .execute(json!({"path": "a.txt", "edits": []}), ctx("edit"))
        .await;
    assert!(empty_edits.is_error);
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);
}

#[tokio::test]
async fn edit_four_tier_fuzzy_matching_and_ambiguous_rejection() {
    let dir = tempdir().unwrap();
    let edit = EditTool::new(dir.path());

    // Tier 2: trailing whitespace (exact fails because trailing spaces differ)
    let f2 = dir.path().join("trailing.txt");
    fs::write(&f2, "hello   \t\nworld\n").unwrap();
    let r2 = edit
        .execute(
            json!({"path": "trailing.txt", "old_string": "hello \nworld", "new_string": "hi\nworld"}),
            ctx("edit"),
        )
        .await;
    assert!(!r2.is_error, "{r2:?}");
    assert_eq!(fs::read_to_string(&f2).unwrap(), "hi\nworld\n");
    assert_eq!(
        r2.structured_output.unwrap()["match_modes"],
        json!(["trailing_whitespace"])
    );

    // Tier 3: whitespace normalized with relative re-indentation
    let f3 = dir.path().join("indent.rs");
    fs::write(
        &f3,
        "impl S {\n    fn go() {\n        let x = 1;\n    }\n}\n",
    )
    .unwrap();
    let r3 = edit
        .execute(
            json!({
                "path": "indent.rs",
                "old_string": "fn go() {\n    let x = 1;\n}",
                "new_string": "fn go() {\n    let x = 2;\n    let y = 3;\n}"
            }),
            ctx("edit"),
        )
        .await;
    assert!(!r3.is_error, "{r3:?}");
    assert_eq!(
        fs::read_to_string(&f3).unwrap(),
        "impl S {\n    fn go() {\n        let x = 2;\n        let y = 3;\n    }\n}\n"
    );
    assert_eq!(
        r3.structured_output.unwrap()["match_modes"],
        json!(["whitespace_normalized"])
    );

    // Tier 4: unicode punctuation confusables
    let f4 = dir.path().join("unicode.txt");
    fs::write(&f4, "let s = \u{201C}it\u{2019}s\u{2014}ok\u{201D};\n").unwrap();
    let r4 = edit
        .execute(
            json!({
                "path": "unicode.txt",
                "old_string": "let s = \"it's-ok\";",
                "new_string": "let s = \"done\";"
            }),
            ctx("edit"),
        )
        .await;
    assert!(!r4.is_error, "{r4:?}");
    assert_eq!(fs::read_to_string(&f4).unwrap(), "let s = \"done\";\n");
    assert_eq!(
        r4.structured_output.unwrap()["match_modes"],
        json!(["unicode_normalized"])
    );

    // Ambiguous fuzzy match fails immediately without mutating disk
    let f_amb = dir.path().join("amb.txt");
    let amb_initial = "    foo\n        foo\n";
    fs::write(&f_amb, amb_initial).unwrap();
    let r_amb = edit
        .execute(
            json!({"path": "amb.txt", "old_string": "foo", "new_string": "bar"}),
            ctx("edit"),
        )
        .await;
    assert!(r_amb.is_error);
    assert!(text_of(&r_amb).contains("appears 2 times"));
    assert_eq!(fs::read_to_string(&f_amb).unwrap(), amb_initial);
}

#[cfg(unix)]
#[tokio::test]
async fn edit_and_write_preserve_file_permissions_atomically() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let script = dir.path().join("run.sh");
    fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let edit = EditTool::new(dir.path());
    let res = edit
        .execute(
            json!({"path": "run.sh", "old_string": "old", "new_string": "new"}),
            ctx("edit"),
        )
        .await;
    assert!(!res.is_error, "{res:?}");
    let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "atomic rename must preserve executable mode");

    let write = WriteTool::new(dir.path());
    let wres = write
        .execute(
            json!({"path": "run.sh", "content": "#!/bin/sh\necho two\n"}),
            ctx("write"),
        )
        .await;
    assert!(!wres.is_error, "{wres:?}");
    let mode_after = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_after, 0o755);
}

#[test]
fn image_processing_validates_resizes_and_enforces_base64_budget() {
    let small_png = encode_image(&DynamicImage::new_rgba8(4, 4), ImageFormat::Png);
    let passthrough = process_image_bytes(
        &small_png,
        Some("image/png"),
        &ImageProcessingConfig::default(),
    )
    .expect("small valid png");
    assert_eq!(passthrough.bytes, small_png);
    assert_eq!(passthrough.media_type, "image/png");
    assert!(!passthrough.resized);
    assert!(!passthrough.transcoded);

    let corrupt = b"\x89PNG\r\n\x1a\nnot-a-real-png";
    assert!(process_image_bytes(corrupt, None, &ImageProcessingConfig::default()).is_err());

    // Oversized opaque PNG is resized and transcoded to JPEG to satisfy budget.
    let big_rgb = encode_image(&noisy_rgb_image(512, 512), ImageFormat::Png);
    let budget_cfg = ImageProcessingConfig {
        max_file_bytes: 20 * 1024 * 1024,
        max_dimension: 256,
        max_base64_bytes: 40_000,
    };
    let compressed =
        process_image_bytes(&big_rgb, Some("image/png"), &budget_cfg).expect("compress opaque");
    assert_eq!(compressed.media_type, "image/jpeg");
    assert!(compressed.resized);
    assert!(compressed.transcoded);
    assert!(compressed.width <= 256 && compressed.height <= 256);
    assert!(compressed.bytes.len().div_ceil(3) * 4 <= 40_000);

    // Alpha PNG stays PNG and downscales to fit the base64 budget.
    let big_rgba = encode_image(&noisy_rgba_image(256, 256), ImageFormat::Png);
    let alpha_cfg = ImageProcessingConfig {
        max_file_bytes: 20 * 1024 * 1024,
        max_dimension: 192,
        max_base64_bytes: 120_000,
    };
    let alpha_out =
        process_image_bytes(&big_rgba, Some("image/png"), &alpha_cfg).expect("compress alpha");
    assert_eq!(alpha_out.media_type, "image/png");
    assert!(alpha_out.resized);
    assert!(!alpha_out.transcoded);
    assert!(alpha_out.width <= 192 && alpha_out.height <= 192);
    assert!(alpha_out.bytes.len().div_ceil(3) * 4 <= 120_000);

    // Impossible budget fails closed.
    let impossible = ImageProcessingConfig {
        max_file_bytes: 20 * 1024 * 1024,
        max_dimension: 256,
        max_base64_bytes: 16,
    };
    let err = process_image_bytes(&big_rgb, None, &impossible).unwrap_err();
    assert!(err.contains("base64 budget"), "{err}");
}

#[tokio::test]
async fn read_tool_decodes_resizes_and_rejects_corrupt_images() {
    let dir = tempdir().unwrap();
    let corrupt_path = dir.path().join("corrupt.png");
    fs::write(&corrupt_path, b"\x89PNG\r\n\x1a\nbroken").unwrap();
    let tool = ReadTool::with_image_config(
        dir.path(),
        ImageProcessingConfig {
            max_file_bytes: 20 * 1024 * 1024,
            max_dimension: 128,
            max_base64_bytes: 32_000,
        },
    );
    let err_res = tool
        .execute(json!({"path": "corrupt.png"}), ctx("read"))
        .await;
    assert!(err_res.is_error);
    assert_eq!(err_res.error.unwrap().kind, ErrorKind::ToolError);

    let big_png = encode_image(&noisy_rgb_image(300, 200), ImageFormat::Png);
    fs::write(dir.path().join("big.png"), &big_png).unwrap();
    let ok = tool.execute(json!({"path": "big.png"}), ctx("read")).await;
    assert!(!ok.is_error, "{ok:?}");
    match &ok.content[0] {
        ContentBlock::Media {
            kind,
            media_type,
            source: MediaSource::Base64 { data },
            ..
        } => {
            assert_eq!(*kind, MediaKind::Image);
            assert_eq!(media_type, "image/jpeg");
            assert!(data.len() <= 32_000);
            let decoded = STANDARD.decode(data).unwrap();
            let img = image::load_from_memory(&decoded).unwrap();
            assert!(img.width() <= 128 && img.height() <= 128);
        }
        other => panic!("expected base64 image media, got {other:?}"),
    }
}

#[tokio::test]
async fn glob_and_grep_declare_path_arg_and_confine_absolute_patterns() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    let other = ws.join("other");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(sub.join("inside.rs"), "fn inside() {}\n").unwrap();
    fs::write(other.join("other.rs"), "fn other() {}\n").unwrap();
    fs::write(outside.join("secret.rs"), "fn secret() {}\n").unwrap();

    let glob = GlobTool::new(&ws);
    let grep = GrepTool::new(&ws);
    assert_eq!(glob.annotations().path_arg.as_deref(), Some("path"));
    assert_eq!(grep.annotations().path_arg.as_deref(), Some("path"));

    // Absolute pattern escaping root is rejected with actionable guidance.
    let esc = glob
        .execute(json!({"pattern": "/etc/**"}), ctx("glob"))
        .await;
    assert!(esc.is_error, "absolute escaping pattern must fail");
    assert_eq!(esc.error_kind_of(), Some(ErrorKind::Permission));
    let esc_msg = text_of(&esc);
    assert!(
        esc_msg.contains("path") && esc_msg.contains("relative"),
        "expected actionable error message, got: {esc_msg}"
    );

    // Lexical parent traversal in absolute pattern is rejected.
    let parent_pat = format!("{}/../outside/*.rs", ws.display());
    let esc_parent = glob
        .execute(json!({"pattern": parent_pat}), ctx("glob"))
        .await;
    assert!(esc_parent.is_error);
    assert_eq!(esc_parent.error_kind_of(), Some(ErrorKind::Permission));

    // Absolute pattern inside workspace root succeeds.
    let inside_pat = format!("{}/**/*.rs", ws.display());
    let ok_inside = glob
        .execute(json!({"pattern": inside_pat}), ctx("glob"))
        .await;
    assert!(!ok_inside.is_error, "{ok_inside:?}");
    assert!(text_of(&ok_inside).contains("inside.rs"));

    // Absolute pattern inside root but outside explicit `path` base is rejected.
    let other_pat = format!("{}/other/*.rs", ws.display());
    let esc_base = glob
        .execute(json!({"path": "sub", "pattern": other_pat}), ctx("glob"))
        .await;
    assert!(esc_base.is_error);
    assert_eq!(esc_base.error_kind_of(), Some(ErrorKind::Permission));

    // Explicit workspace confinement rejects escaping `path` on both tools.
    let confined_glob = GlobTool::new(&ws).with_workspace_confinement(true);
    let confined_grep = GrepTool::new(&ws).with_workspace_confinement(true);
    for path in ["../outside", outside.to_str().unwrap()] {
        let g = confined_glob
            .execute(json!({"pattern": "*.rs", "path": path}), ctx("glob"))
            .await;
        assert!(g.is_error, "confined glob must reject path={path}");
        assert_eq!(g.error_kind_of(), Some(ErrorKind::Permission));

        let r = confined_grep
            .execute(json!({"pattern": "secret", "path": path}), ctx("grep"))
            .await;
        assert!(r.is_error, "confined grep must reject path={path}");
        assert_eq!(r.error_kind_of(), Some(ErrorKind::Permission));
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
        let g = confined_glob
            .execute(
                json!({"pattern": "*.rs", "path": "escape_link"}),
                ctx("glob"),
            )
            .await;
        assert!(g.is_error, "confined glob must reject symlink escape");
        assert_eq!(g.error_kind_of(), Some(ErrorKind::Permission));

        let r = confined_grep
            .execute(
                json!({"pattern": "secret", "path": "escape_link"}),
                ctx("grep"),
            )
            .await;
        assert!(r.is_error, "confined grep must reject symlink escape");
        assert_eq!(r.error_kind_of(), Some(ErrorKind::Permission));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_fs_backend_metadata_reports_symlinks_accurately() {
    use loom_tools::{FsBackend, LocalFsBackend};

    let dir = tempdir().unwrap();
    let target = dir.path().join("target.txt");
    fs::write(&target, "hello world").unwrap();
    let link = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let broken = dir.path().join("broken.txt");
    std::os::unix::fs::symlink(dir.path().join("missing.txt"), &broken).unwrap();

    let backend = LocalFsBackend::new();
    let cancel = CancellationToken::new();

    let target_meta = backend.metadata(&target, cancel.clone()).await.unwrap();
    assert!(!target_meta.is_symlink);
    assert!(target_meta.is_file);
    assert_eq!(target_meta.len, 11);

    let link_meta = backend.metadata(&link, cancel.clone()).await.unwrap();
    assert!(link_meta.is_symlink, "valid symlink must set is_symlink");
    assert!(link_meta.is_file, "valid symlink must preserve target type");
    assert_eq!(link_meta.len, 11, "valid symlink must preserve target size");

    let broken_meta = backend.metadata(&broken, cancel).await.unwrap();
    assert!(broken_meta.is_symlink, "broken symlink must set is_symlink");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_shell_backend_handles_high_volume_output_and_cancellation() {
    use loom_tools::LocalShellBackend;

    let dir = tempdir().unwrap();
    let backend = LocalShellBackend::new();
    let mut noop = |_s, _c: &str| {};

    // High-volume output exercises bounded channel backpressure + spill file.
    let res = backend
        .exec(
            ShellExecRequest {
                command: "yes 0123456789abcdef0123456789abcdef | head -n 8000".into(),
                workdir: dir.path().to_path_buf(),
                timeout: None,
            },
            CancellationToken::new(),
            &mut noop,
        )
        .await
        .unwrap();
    match res {
        ShellExecOutput::Exited {
            output, exit_code, ..
        } => {
            assert_eq!(exit_code, Some(0));
            assert!(
                output.contains("output truncated; full output:"),
                "expected spill marker in output"
            );
            if let Some(start) = output.find("full output: ") {
                let path_str = output[start + "full output: ".len()..]
                    .split(')')
                    .next()
                    .unwrap();
                let path = PathBuf::from(path_str);
                let len = fs::metadata(&path).unwrap().len();
                let _ = fs::remove_file(&path);
                assert!(len >= 8000 * 32, "spill file missing bytes: {len}");
            }
        }
        other => panic!("expected Exited, got {other:?}"),
    }

    // Cancellation mid-stream returns Cancelled promptly without hanging.
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });
    let cancelled = backend
        .exec(
            ShellExecRequest {
                command: "while true; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n'; done".into(),
                workdir: dir.path().to_path_buf(),
                timeout: Some(std::time::Duration::from_secs(5)),
            },
            cancel,
            &mut noop,
        )
        .await
        .unwrap();
    assert!(
        matches!(cancelled, ShellExecOutput::Cancelled { .. }),
        "expected Cancelled, got {cancelled:?}"
    );
}
