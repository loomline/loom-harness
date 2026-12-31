use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::executor::block_on;

use loom_artifacts::{
    Artifact, BlobStore, ContextHandle, ContextHandleRef, DEFAULT_CONTEXT_READ_PAGE_BYTES,
    apply_output_budget, extract_context_handle_refs, parse_context_handle_ref, read_artifact_page,
    sha256_hex,
};
use loom_core::ArtifactRef;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::message::{ContentBlock, ContextTrust, MediaKind, MediaSource, Role, ToolResult};

#[derive(Default)]
struct ContentAddressedMemoryStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

impl ContentAddressedMemoryStore {
    fn corrupt(&self, id: &str, bad_bytes: Vec<u8>) {
        self.blobs.lock().unwrap().insert(id.to_string(), bad_bytes);
    }
}

#[async_trait]
impl BlobStore for ContentAddressedMemoryStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let id = sha256_hex(&bytes);
        let len = bytes.len();
        self.blobs.lock().unwrap().insert(id.clone(), bytes);
        Ok(ArtifactRef {
            id: id.clone(),
            location: format!("mem://{id}"),
            bytes: len,
            sha256: Some(id),
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let normalized = artifact.id.to_ascii_lowercase();
        let blobs = self.blobs.lock().unwrap();
        let bytes = blobs
            .get(&normalized)
            .ok_or_else(|| LoomError::new(ErrorKind::NotFound, "missing blob"))?;
        Ok(bytes.len() as u64)
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let normalized = artifact.id.to_ascii_lowercase();
        let blobs = self.blobs.lock().unwrap();
        let bytes = blobs
            .get(&normalized)
            .ok_or_else(|| LoomError::new(ErrorKind::NotFound, "missing blob"))?;
        let start = offset.min(bytes.len());
        let end = bytes.len().min(offset.saturating_add(limit));
        Ok(bytes[start..end].to_vec())
    }
}

#[test]
fn context_handle_canonical_ref_parse_and_extract() {
    let sha_upper = "AB".repeat(32);
    let sha_lower = sha_upper.to_ascii_lowercase();

    let artifact_handle = ContextHandle::Artifact {
        id: sha_upper.clone(),
        location: Some("mem://x".to_string()),
        bytes: 42,
        chars: Some(40),
        lines: Some(3),
        media_type: Some("text/plain".to_string()),
        source: Some("tool".to_string()),
        trust: Some(ContextTrust::Trusted),
        entry_id: Some("entry-1".to_string()),
    };
    assert_eq!(artifact_handle.canonical_ref(), format!("blob:{sha_lower}"));
    let roundtrip: ContextHandle =
        serde_json::from_value(serde_json::to_value(&artifact_handle).unwrap()).unwrap();
    assert_eq!(roundtrip, artifact_handle);

    let entry_handle = ContextHandle::SessionEntry {
        entry_id: "e-42".to_string(),
        role: Some(Role::Tool),
        bytes: Some(128),
        source: None,
        trust: Some(ContextTrust::Untrusted),
    };
    assert_eq!(entry_handle.canonical_ref(), "entry:e-42");

    assert_eq!(
        parse_context_handle_ref(&format!("blob:{sha_upper}")).unwrap(),
        ContextHandleRef::Blob(sha_lower.clone())
    );
    assert_eq!(
        parse_context_handle_ref("entry:msg-99").unwrap(),
        ContextHandleRef::SessionEntry("msg-99".to_string())
    );

    for invalid in [
        "",
        "blob:",
        "blob:1234",
        &format!("blob:{}z", "a".repeat(63)),
        &format!("blob:{}a", "a".repeat(64)),
        "entry:",
        "entry:bad id",
        "http://example.com",
    ] {
        assert!(
            parse_context_handle_ref(invalid).is_err(),
            "expected error for {invalid:?}"
        );
    }

    let text = format!(
        "See blob:{sha_upper} and entry:e-1. Duplicate blob:{sha_lower}, invalid blob:short, too long blob:{}0, trailing entry:v1.2).",
        "f".repeat(64)
    );
    let refs = extract_context_handle_refs(&text);
    assert_eq!(
        refs,
        vec![
            ContextHandleRef::Blob(sha_lower),
            ContextHandleRef::SessionEntry("e-1".to_string()),
            ContextHandleRef::SessionEntry("v1.2".to_string()),
        ]
    );
}

#[test]
fn apply_output_budget_normal_output_keeps_head_and_tail_with_blob_receipt() {
    let store = ContentAddressedMemoryStore::default();
    let payload = format!("HEAD_START_{}_TAIL_END", "m".repeat(500));
    let max_chars = 420;
    let out = block_on(apply_output_budget(
        ToolResult::text(payload.clone()),
        "call-ht",
        "read_log",
        max_chars,
        Some(&store),
    ));
    assert!(!out.is_error);
    let preview = match &out.content[0] {
        ContentBlock::Text { text } => text,
        other => panic!("expected text preview, got {other:?}"),
    };
    assert!(preview.starts_with("HEAD_START_"), "{preview}");
    assert!(
        preview.contains("\n... [middle omitted] ...\n"),
        "{preview}"
    );
    assert!(preview.ends_with("_TAIL_END"), "{preview}");

    let receipt = match &out.content[1] {
        ContentBlock::Text { text } => text,
        other => panic!("expected receipt block, got {other:?}"),
    };
    assert!(
        preview.chars().count() + receipt.chars().count() <= max_chars,
        "preview + receipt exceeded budget {max_chars}: {}",
        preview.chars().count() + receipt.chars().count()
    );
    let refs = extract_context_handle_refs(receipt);
    assert_eq!(
        refs.len(),
        1,
        "receipt must carry extractable blob handle: {receipt}"
    );
    let ContextHandleRef::Blob(blob_id) = &refs[0] else {
        panic!("expected blob handle, got {refs:?}");
    };
    assert!(receipt.contains(&format!(
        "full output stored as artifact {blob_id} at mem://{blob_id}"
    )));

    let page = block_on(read_artifact_page(
        &store,
        blob_id,
        0,
        DEFAULT_CONTEXT_READ_PAGE_BYTES,
    ))
    .unwrap();
    assert_eq!(page.content, payload);
    assert!(!page.has_more);
    assert_eq!(page.next_offset, None);
    assert_eq!(page.verified_sha256, *blob_id);
}

#[test]
fn apply_output_budget_error_output_prioritizes_trailing_root_cause() {
    let store = ContentAddressedMemoryStore::default();
    let mut lines = Vec::new();
    for i in 0..40 {
        lines.push(format!("noise line {i}: building crate module"));
    }
    lines.push("error[E0308]: mismatched types".to_string());
    lines.push("  --> src/main.rs:42:5".to_string());
    lines.push("ROOT_CAUSE_SENTINEL: expected usize, found &str".to_string());
    let payload = lines.join("\n");

    let max_chars = 480;
    let out = block_on(apply_output_budget(
        ToolResult::error(payload.clone()),
        "call-err",
        "check",
        max_chars,
        Some(&store),
    ));
    assert!(out.is_error);
    let preview = match &out.content[0] {
        ContentBlock::Text { text } => text,
        other => panic!("expected error preview, got {other:?}"),
    };
    assert!(
        preview.starts_with("... [earlier output omitted]\n"),
        "{preview}"
    );
    assert!(preview.contains("ROOT_CAUSE_SENTINEL"), "{preview}");
    assert!(!preview.contains("noise line 0"), "{preview}");

    let receipt = match &out.content[1] {
        ContentBlock::Text { text } => text,
        other => panic!("expected receipt block, got {other:?}"),
    };
    assert!(
        preview.chars().count() + receipt.chars().count() <= max_chars,
        "preview + receipt exceeded budget {max_chars}: {}",
        preview.chars().count() + receipt.chars().count()
    );
    let refs = extract_context_handle_refs(receipt);
    assert_eq!(refs.len(), 1);
    let ContextHandleRef::Blob(blob_id) = &refs[0] else {
        panic!("expected blob ref");
    };
    let page = block_on(read_artifact_page(&store, blob_id, 0, 0)).unwrap();
    assert_eq!(page.content, payload);
}

#[test]
fn read_artifact_page_paginates_utf8_and_fails_closed_on_digest_mismatch() {
    let store = ContentAddressedMemoryStore::default();
    let text = "αβγδεζηθικλμνξοπρστυφχψω😀🎉🚀";
    let artifact = Artifact {
        tool_call_id: "c1".to_string(),
        tool_name: "probe".to_string(),
        content: vec![
            ContentBlock::text(text),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Url {
                    url: "https://example.invalid/img.png".to_string(),
                },
                name: Some("plot.png".to_string()),
            },
        ],
    };
    let stored_ref = block_on(store.put(serde_json::to_vec(&artifact).unwrap())).unwrap();

    // Paginate with small 10-byte pages across multi-byte UTF-8 characters.
    let mut offset = 0usize;
    let mut reassembled = String::new();
    let mut pages = 0usize;
    loop {
        let page = block_on(read_artifact_page(&store, &stored_ref.id, offset, 10)).unwrap();
        assert_eq!(page.handle, format!("blob:{}", stored_ref.id));
        assert_eq!(page.verified_sha256, stored_ref.id);
        reassembled.push_str(&page.content);
        pages += 1;
        if let Some(next) = page.next_offset {
            assert!(page.has_more);
            assert!(next > offset, "pagination must always advance");
            offset = next;
        } else {
            assert!(!page.has_more);
            assert_eq!(reassembled.len(), page.total_bytes);
            break;
        }
    }
    assert!(pages > 3);
    assert!(reassembled.starts_with(text));
    assert!(reassembled.contains("plot.png"));

    // Plain UTF-8 text blob (not an Artifact JSON wrapper) works too.
    let raw_ref = block_on(store.put(b"plain utf-8 text payload".to_vec())).unwrap();
    let plain_page = block_on(read_artifact_page(&store, &raw_ref.id, 0, 100)).unwrap();
    assert_eq!(plain_page.content, "plain utf-8 text payload");
    assert!(!plain_page.has_more);

    // Tampered stored bytes fail closed with a digest mismatch error.
    store.corrupt(&raw_ref.id, b"tampered payload".to_vec());
    let err = block_on(read_artifact_page(&store, &raw_ref.id, 0, 100)).unwrap_err();
    assert!(
        err.message.contains("digest mismatch"),
        "expected digest mismatch error, got: {}",
        err.message
    );
}
