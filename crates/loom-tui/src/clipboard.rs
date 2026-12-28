//! Injectable clipboard image reader for terminal image paste (`Ctrl+V`).
//!
//! Uses lightweight platform commands rather than native clipboard crates, and
//! stays replaceable or disableable through [`crate::RunOptions`].

use loom_app_client::MAX_ATTACHMENT_BYTES;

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

fn validate_image_bytes(bytes: Vec<u8>) -> Result<Option<ClipboardImage>, String> {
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
        name: "clipboard.png".to_string(),
        media_type: "image/png".to_string(),
        bytes,
    }))
}

#[cfg(target_os = "macos")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    if let Ok(output) = Command::new("pngpaste").arg("-").output()
        && output.status.success()
        && !output.stdout.is_empty()
    {
        return validate_image_bytes(output.stdout);
    }

    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "loom-tui-clipboard-{}-{id}.png",
        std::process::id()
    ));
    let path_str = tmp
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let script = format!(
        "try\n\
         set pngData to the clipboard as «class PNGf»\n\
         set targetFile to open for access (POSIX file \"{path_str}\") with write permission\n\
         set eof targetFile to 0\n\
         write pngData to targetFile\n\
         close access targetFile\n\
         return \"ok\"\n\
         on error\n\
         try\n\
         close access (POSIX file \"{path_str}\")\n\
         end try\n\
         return \"empty\"\n\
         end try"
    );
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|error| format!("failed to run osascript: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || stdout.trim() != "ok" {
        let _ = std::fs::remove_file(&tmp);
        return Ok(None);
    }
    let bytes = std::fs::read(&tmp)
        .map_err(|error| format!("failed to read temporary clipboard image: {error}"));
    let _ = std::fs::remove_file(&tmp);
    validate_image_bytes(bytes?)
}

#[cfg(target_os = "linux")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;

    if let Ok(types) = Command::new("wl-paste").arg("--list-types").output()
        && types.status.success()
    {
        let list = String::from_utf8_lossy(&types.stdout);
        if list.lines().any(|line| line.trim() == "image/png") {
            let data = Command::new("wl-paste")
                .args(["--no-newline", "--type", "image/png"])
                .output()
                .map_err(|error| format!("failed to run wl-paste: {error}"))?;
            if data.status.success() {
                return validate_image_bytes(data.stdout);
            }
        }
        return Ok(None);
    }

    if let Ok(targets) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .output()
        && targets.status.success()
    {
        let list = String::from_utf8_lossy(&targets.stdout);
        if list.lines().any(|line| line.trim() == "image/png") {
            let data = Command::new("xclip")
                .args(["-selection", "clipboard", "-t", "image/png", "-o"])
                .output()
                .map_err(|error| format!("failed to run xclip: {error}"))?;
            if data.status.success() {
                return validate_image_bytes(data.stdout);
            }
        }
    }

    Ok(None)
}

#[cfg(target_os = "windows")]
fn read_system_clipboard_image() -> Result<Option<ClipboardImage>, String> {
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "loom-tui-clipboard-{}-{id}.png",
        std::process::id()
    ));
    let escaped = tmp.to_string_lossy().replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         if ([System.Windows.Forms.Clipboard]::ContainsImage()) {{ \
           $img = [System.Windows.Forms.Clipboard]::GetImage(); \
           $img.Save('{escaped}', [System.Drawing.Imaging.ImageFormat]::Png); \
           Write-Output 'ok' \
         }} else {{ Write-Output 'empty' }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .map_err(|error| format!("failed to run powershell: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || stdout.trim() != "ok" {
        let _ = std::fs::remove_file(&tmp);
        return Ok(None);
    }
    let bytes = std::fs::read(&tmp)
        .map_err(|error| format!("failed to read temporary clipboard image: {error}"));
    let _ = std::fs::remove_file(&tmp);
    validate_image_bytes(bytes?)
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
}
