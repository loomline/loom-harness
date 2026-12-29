//! Injectable attachment validation/processing hook and per-session ownership
//! tracking for committed attachment artifacts.

use std::collections::{HashMap, HashSet, VecDeque};

use loom_protocol::jsonrpc::RpcError;

/// Maximum tracked `(artifact_id, sha256)` ownership entries per registry.
pub const MAX_OWNED_ATTACHMENTS: usize = 4096;

/// Allowed MIME types accepted by [`DefaultAttachmentProcessor`].
pub const DEFAULT_ALLOWED_ATTACHMENT_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "application/pdf",
];

/// Output produced by [`AttachmentProcessor::process`] before blob storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedAttachment {
    /// Canonical media type to store and advertise in [`loom_protocol::AttachmentRef`].
    pub mime: String,
    /// Processed bytes written to the [`loom_artifacts::BlobStore`].
    pub bytes: Vec<u8>,
}

/// Host-injectable hook called during `attachment/commit` before writing the
/// assembled payload to the [`loom_artifacts::BlobStore`].
///
/// Hosts can replace this to sniff magic bytes, downscale/re-encode images,
/// allow additional domain MIME types, or reject malformed uploads.
pub trait AttachmentProcessor: Send + Sync {
    /// Validate and optionally transform an uploaded attachment payload.
    fn process(&self, mime: &str, bytes: Vec<u8>) -> Result<ProcessedAttachment, RpcError>;
}

/// Default processor enforcing supported provider MIME types
/// (`image/{png,jpeg,gif,webp}`, `application/pdf`) and basic header checks.
///
/// Rejects empty payloads, `application/octet-stream`, unsupported `File`
/// MIME types (such as `text/markdown` or `text/plain`), and spoofed headers
/// without depending on host tool crates.
#[derive(Debug, Clone, Default)]
pub struct DefaultAttachmentProcessor;

impl DefaultAttachmentProcessor {
    /// Create a new default attachment processor.
    pub fn new() -> Self {
        Self
    }
}

impl AttachmentProcessor for DefaultAttachmentProcessor {
    fn process(&self, mime: &str, bytes: Vec<u8>) -> Result<ProcessedAttachment, RpcError> {
        if bytes.is_empty() {
            return Err(RpcError::attachment_error("attachment must not be empty"));
        }
        let normalized = mime.trim().to_ascii_lowercase();
        if !DEFAULT_ALLOWED_ATTACHMENT_MIMES.contains(&normalized.as_str()) {
            return Err(RpcError::attachment_error(format!(
                "unsupported attachment media type: {mime}"
            )));
        }
        if !matches_magic_bytes(&normalized, &bytes) {
            return Err(RpcError::attachment_error(format!(
                "attachment content does not match declared media type {normalized}"
            )));
        }
        Ok(ProcessedAttachment {
            mime: normalized,
            bytes,
        })
    }
}

/// No-op processor that accepts any non-empty upload unchanged.
///
/// Intended for secondary hosts or tests that intentionally allow custom MIME
/// types or perform validation in their own backend.
#[derive(Debug, Clone, Default)]
pub struct PassthroughAttachmentProcessor;

impl AttachmentProcessor for PassthroughAttachmentProcessor {
    fn process(&self, mime: &str, bytes: Vec<u8>) -> Result<ProcessedAttachment, RpcError> {
        if bytes.is_empty() {
            return Err(RpcError::attachment_error("attachment must not be empty"));
        }
        Ok(ProcessedAttachment {
            mime: mime.to_string(),
            bytes,
        })
    }
}

/// Returns `true` when `bytes` starts with the standard magic header for `mime`.
pub fn matches_magic_bytes(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        _ => false,
    }
}

/// Tracks which sessions have committed each content-addressed
/// `(artifact_id, sha256)` pair so prompts cannot reference foreign blobs.
///
/// Multiple sessions may legitimately upload identical content-addressed
/// bytes, so each key maps to a set of owner session ids rather than a single
/// owner.
#[derive(Debug, Default)]
pub struct AttachmentOwnership {
    owners: HashMap<(String, String), HashSet<String>>,
    order: VecDeque<(String, String)>,
}

impl AttachmentOwnership {
    /// Record `owner_session_id` as an authorized owner of `(artifact_id, sha256)`.
    pub fn record(&mut self, artifact_id: String, sha256: String, owner_session_id: String) {
        let key = (artifact_id, sha256.to_ascii_lowercase());
        if let Some(existing) = self.owners.get_mut(&key) {
            existing.insert(owner_session_id);
            return;
        }
        while self.owners.len() >= MAX_OWNED_ATTACHMENTS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.owners.remove(&oldest);
        }
        let mut set = HashSet::new();
        set.insert(owner_session_id);
        self.order.push_back(key.clone());
        self.owners.insert(key, set);
    }

    /// Returns `true` when `(artifact_id, sha256)` was committed by
    /// `session_id` or its `parent_session_id`.
    pub fn is_authorized(
        &self,
        artifact_id: &str,
        sha256: &str,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> bool {
        let key = (artifact_id.to_string(), sha256.to_ascii_lowercase());
        let Some(owners) = self.owners.get(&key) else {
            return false;
        };
        owners.contains(session_id)
            || parent_session_id.is_some_and(|parent| owners.contains(parent))
    }

    /// Remove `session_id` from all ownership sets, dropping keys with no owners left.
    pub fn remove_session(&mut self, session_id: &str) {
        let mut emptied = false;
        self.owners.retain(|_, set| {
            set.remove(session_id);
            let keep = !set.is_empty();
            if !keep {
                emptied = true;
            }
            keep
        });
        if emptied {
            self.order.retain(|key| self.owners.contains_key(key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_processor_accepts_valid_images_and_pdf_and_rejects_others() {
        let proc = DefaultAttachmentProcessor::new();
        assert!(
            proc.process("image/png", b"\x89PNG\r\n\x1a\nrest".to_vec())
                .is_ok()
        );
        assert!(
            proc.process("image/jpeg", b"\xFF\xD8\xFF\xE0data".to_vec())
                .is_ok()
        );
        assert!(
            proc.process("image/gif", b"GIF89a\x01\x00".to_vec())
                .is_ok()
        );
        assert!(
            proc.process("image/webp", b"RIFF\x00\x00\x00\x00WEBPvp8".to_vec())
                .is_ok()
        );
        assert!(
            proc.process("application/pdf", b"%PDF-1.7\n%%EOF".to_vec())
                .is_ok()
        );

        assert!(proc.process("image/png", Vec::new()).is_err());
        assert!(proc.process("image/png", b"# markdown".to_vec()).is_err());
        assert!(
            proc.process("application/pdf", b"not a pdf".to_vec())
                .is_err()
        );
        assert!(
            proc.process("application/octet-stream", b"abc".to_vec())
                .is_err()
        );
        assert!(proc.process("text/markdown", b"# title".to_vec()).is_err());
        assert!(proc.process("text/plain", b"hello".to_vec()).is_err());
        assert!(proc.process("audio/mpeg", b"mp3".to_vec()).is_err());
        assert!(proc.process("video/mp4", b"mp4".to_vec()).is_err());
    }

    #[test]
    fn ownership_allows_owner_and_parent_and_isolates_foreign_sessions() {
        let mut map = AttachmentOwnership::default();
        let sha = "a".repeat(64);
        map.record("art-1".to_string(), sha.clone(), "parent-1".to_string());
        map.record("art-1".to_string(), sha.clone(), "other".to_string());

        assert!(map.is_authorized("art-1", &sha, "parent-1", None));
        assert!(map.is_authorized("art-1", &sha.to_uppercase(), "child-1", Some("parent-1")));
        assert!(!map.is_authorized("art-1", &sha, "stranger", None));
        assert!(!map.is_authorized("art-1", &sha, "stranger", Some("wrong-parent")));

        map.remove_session("parent-1");
        assert!(!map.is_authorized("art-1", &sha, "parent-1", None));
        assert!(map.is_authorized("art-1", &sha, "other", None));

        map.remove_session("other");
        assert!(!map.is_authorized("art-1", &sha, "other", None));
    }
}
