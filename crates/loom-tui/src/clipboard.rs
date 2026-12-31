//! Injectable clipboard image reader for terminal image paste (`Ctrl+V`).
//!
//! Uses lightweight platform commands rather than native clipboard crates, and
//! stays replaceable or disableable through [`crate::RunOptions`].

use std::io::Read;
#[cfg(any(target_os = "macos", target_os = "windows", all(test, unix)))]
use std::path::Path;

use loom_app_client::MAX_ATTACHMENT_BYTES;

/// Upper bound on clipboard metadata command output (e.g. MIME target lists).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const MAX_METADATA_BYTES: usize = 64 * 1024;

/// Image payload read from the host clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    /// Display name used for the resulting attachment chip.
    pub name: String,
    /// MIME media type (for example `"image/png"`).
    pub media_type: String,
    /// Raw encoded image bytes.
    pub bytes: Vec<u8>,
}

/// Host-injectable provider for reading an image from the system clipboard.
pub trait ClipboardProvider: Send + Sync {
    /// Return `Ok(Some(image))` when an image is available, `Ok(None)` when
    /// the clipboard holds no image (or no clipboard helper is installed), and
    /// `Err(message)` on an unexpected read failure.
    fn read_image(&self) -> Result<Option<ClipboardImage>, String>;
}

/// Default [`ClipboardProvider`] backed by standard OS clipboard commands.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboardProvider;

impl ClipboardProvider for SystemClipboardProvider {
    fn read_image(&self) -> Result<Option<ClipboardImage>, String> {
        read_system_clipboard_image()
    }
}

fn validate_typed_image_bytes(
    bytes: Vec<u8>,
    name: &str,
    media_type: &str,
) -> Result<Option<ClipboardImage>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "clipboard image exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes ({} bytes)",
            bytes.len()
        ));
    }
    Ok(Some(ClipboardImage {
        name: name.to_string(),
        media_type: media_type.to_string(),
        bytes,
    }))
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn validate_image_bytes(bytes: Vec<u8>) -> Result<Option<ClipboardImage>, String> {
    validate_typed_image_bytes(bytes, "clipboard.png", "image/png")
}

#[cfg(any(target_os = "linux", test))]
const LINUX_IMAGE_MIMES: &[(&str, &str)] = &[
    ("image/png", "clipboard.png"),
    ("image/jpeg", "clipboard.jpg"),
    ("image/webp", "clipboard.webp"),
    ("image/gif", "clipboard.gif"),
];

#[cfg(any(target_os = "linux", test))]
fn select_linux_image_mime(type_list: &str) -> Option<(&'static str, &'static str)> {
    for &(mime, filename) in LINUX_IMAGE_MIMES {
        if type_list.lines().any(|line| line.trim() == mime) {
            return Some((mime, filename));
        }
    }
    None
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_CLIPBOARD_SCRIPT: &str = "Add-Type -AssemblyName System.Windows.Forms; \
     Add-Type -AssemblyName System.Drawing; \
     if ([System.Windows.Forms.Clipboard]::ContainsImage()) { \
       $img = [System.Windows.Forms.Clipboard]::GetImage(); \
       if ($null -eq $img) { exit 1 }; \
       $img.Save($env:LOOM_CLIPBOARD_PATH, [System.Drawing.Imaging.ImageFormat]::Png); \
       Write-Output 'ok' \
     } else { Write-Output 'empty' }";

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(any(target_os = "macos", target_os = "windows", all(test, unix)))]
fn read_file_bounded(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "clipboard temporary file is not a regular file",
        ));
    }
    read_bounded(file, max_bytes)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn run_command_bounded(
    cmd: &mut std::process::Command,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let bytes = read_bounded(stdout, max_bytes)?;
    if bytes.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(Some(bytes));
    }
    let status = child.wait()?;
    if status.success() {
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
struct PrivateTempFile {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl PrivateTempFile {
    fn create(filename: &str) -> std::io::Result<Self> {
        use std::fs::{DirBuilder, OpenOptions};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let base = std::env::temp_dir();

        let mut last_err = None;
        for _ in 0..32 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = base.join(format!("loom-tui-clipboard-{pid}-{nanos:x}-{seq}"));
            let mut dir_builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dir_builder.mode(0o700);
            }
            match dir_builder.create(&dir) {
                Ok(()) => {
                    let path = dir.join(filename);
                    let mut opts = OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                    }
                    match opts.open(&path) {
                        Ok(_file) => return Ok(Self { dir, path }),
                        Err(err) => {
                            let _ = std::fs::remove_dir(&dir);
                            return Err(err);
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to create private temporary directory",
            )
        }))
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[cfg(target_os = "macos")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;

    if let Ok(Some(bytes)) =
        run_command_bounded(Command::new("pngpaste").arg("-"), MAX_ATTACHMENT_BYTES)
        && !bytes.is_empty()
    {
        return validate_image_bytes(bytes);
    }

    let tmp = PrivateTempFile::create("clipboard.png")
        .map_err(|error| format!("failed to create temporary clipboard file: {error}"))?;
    let script = "on run argv\n\
                  set outPath to item 1 of argv\n\
                  try\n\
                  set pngData to the clipboard as «class PNGf»\n\
                  set targetFile to open for access (POSIX file outPath) with write permission\n\
                  set eof targetFile to 0\n\
                  write pngData to targetFile\n\
                  close access targetFile\n\
                  return \"ok\"\n\
                  on error\n\
                  try\n\
                  close access (POSIX file outPath)\n\
                  end try\n\
                  return \"empty\"\n\
                  end try\n\
                  end run";
    let Some(stdout) = run_command_bounded(
        Command::new("osascript")
            .arg("-e")
            .arg(script)
            .arg("--")
            .arg(tmp.path()),
        MAX_METADATA_BYTES,
    )
    .map_err(|error| format!("failed to run osascript: {error}"))?
    else {
        return Ok(None);
    };
    let status_text = String::from_utf8_lossy(&stdout);
    if status_text.trim() != "ok" {
        return Ok(None);
    }
    let bytes = read_file_bounded(tmp.path(), MAX_ATTACHMENT_BYTES)
        .map_err(|error| format!("failed to read temporary clipboard image: {error}"))?;
    validate_image_bytes(bytes)
}

#[cfg(target_os = "linux")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;

    if let Ok(Some(types)) = run_command_bounded(
        Command::new("wl-paste").arg("--list-types"),
        MAX_METADATA_BYTES,
    ) {
        let list = String::from_utf8_lossy(&types);
        if let Some((mime, filename)) = select_linux_image_mime(&list) {
            let data = run_command_bounded(
                Command::new("wl-paste").args(["--no-newline", "--type", mime]),
                MAX_ATTACHMENT_BYTES,
            )
            .map_err(|error| format!("failed to run wl-paste: {error}"))?;
            if let Some(bytes) = data {
                return validate_typed_image_bytes(bytes, filename, mime);
            }
        }
    }

    if let Ok(Some(targets)) = run_command_bounded(
        Command::new("xclip").args(["-selection", "clipboard", "-t", "TARGETS", "-o"]),
        MAX_METADATA_BYTES,
    ) {
        let list = String::from_utf8_lossy(&targets);
        if let Some((mime, filename)) = select_linux_image_mime(&list) {
            let data = run_command_bounded(
                Command::new("xclip").args(["-selection", "clipboard", "-t", mime, "-o"]),
                MAX_ATTACHMENT_BYTES,
            )
            .map_err(|error| format!("failed to run xclip: {error}"))?;
            if let Some(bytes) = data {
                return validate_typed_image_bytes(bytes, filename, mime);
            }
        }
    }

    Ok(None)
}

#[cfg(target_os = "windows")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;

    let tmp = PrivateTempFile::create("clipboard.png")
        .map_err(|error| format!("failed to create temporary clipboard file: {error}"))?;
    let Some(stdout) = run_command_bounded(
        Command::new("powershell")
            .env("LOOM_CLIPBOARD_PATH", tmp.path())
            .args(["-NoProfile", "-Command", WINDOWS_CLIPBOARD_SCRIPT]),
        MAX_METADATA_BYTES,
    )
    .map_err(|error| format!("failed to run powershell: {error}"))?
    else {
        return Ok(None);
    };
    let status_text = String::from_utf8_lossy(&stdout);
    if status_text.trim() != "ok" {
        return Ok(None);
    }
    let bytes = read_file_bounded(tmp.path(), MAX_ATTACHMENT_BYTES)
        .map_err(|error| format!("failed to read temporary clipboard image: {error}"))?;
    validate_image_bytes(bytes)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_image_bytes_rejects_empty_and_oversized_payloads() {
        assert_eq!(validate_image_bytes(Vec::new()).unwrap(), None);
        let ok = validate_image_bytes(vec![0x89, 0x50, 0x4e, 0x47])
            .unwrap()
            .expect("image");
        assert_eq!(ok.name, "clipboard.png");
        assert_eq!(ok.media_type, "image/png");
        assert_eq!(ok.bytes, vec![0x89, 0x50, 0x4e, 0x47]);

        let err = validate_image_bytes(vec![0u8; MAX_ATTACHMENT_BYTES + 1]).unwrap_err();
        assert!(err.contains("exceeds maximum size"));
    }

    #[test]
    fn read_bounded_caps_input_at_limit_plus_one() {
        let oversized = vec![0x42u8; 256];
        let bounded = read_bounded(oversized.as_slice(), 64).unwrap();
        assert_eq!(bounded.len(), 65);

        let exact = vec![0x42u8; 64];
        let read_exact = read_bounded(exact.as_slice(), 64).unwrap();
        assert_eq!(read_exact.len(), 64);

        let small = vec![1u8, 2, 3];
        assert_eq!(read_bounded(small.as_slice(), 64).unwrap(), small);
    }

    #[test]
    fn private_temp_file_uses_private_permissions_and_cleans_up_on_drop() {
        let dir_path;
        let file_path;
        {
            let tmp = PrivateTempFile::create("clipboard.png").expect("create private temp");
            dir_path = tmp.dir.clone();
            file_path = tmp.path().to_path_buf();
            assert!(file_path.exists());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = std::fs::metadata(&dir_path).unwrap().permissions().mode() & 0o777;
                let file_mode = std::fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700, "temp dir mode was {dir_mode:#o}");
                assert_eq!(file_mode, 0o600, "temp file mode was {file_mode:#o}");
            }
        }
        assert!(!file_path.exists());
        assert!(!dir_path.exists());
    }

    #[test]
    fn linux_mime_selection_supports_common_formats_and_prefers_png() {
        assert_eq!(
            select_linux_image_mime("text/plain\nimage/webp\nimage/png\n"),
            Some(("image/png", "clipboard.png"))
        );
        assert_eq!(
            select_linux_image_mime("image/gif\nimage/jpeg\n"),
            Some(("image/jpeg", "clipboard.jpg"))
        );
        assert_eq!(
            select_linux_image_mime("text/html\nimage/webp\n"),
            Some(("image/webp", "clipboard.webp"))
        );
        assert_eq!(
            select_linux_image_mime("image/gif\n"),
            Some(("image/gif", "clipboard.gif"))
        );
        assert_eq!(select_linux_image_mime("text/plain\n"), None);
    }

    #[test]
    fn windows_clipboard_script_loads_system_drawing_and_guards_null_image() {
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("Add-Type -AssemblyName System.Drawing"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("if ($null -eq $img) { exit 1 }"));
    }

    #[cfg(unix)]
    #[test]
    fn read_file_bounded_rejects_symlink_and_fifo() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.bin");
        std::fs::write(&target, b"secret").expect("write target");
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(read_file_bounded(&link, 1024).is_err());

        let fifo = dir.path().join("pipe.bin");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).expect("cstr");
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let err = read_file_bounded(&fifo, 1024).expect_err("fifo must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
