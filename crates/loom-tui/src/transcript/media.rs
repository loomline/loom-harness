//! Bounded transcript image references and decode cache for tool results.
//!
//! Tool results may attach Base64-encoded images or artifact references. This
//! module extracts those references without blocking rendering, queues artifact
//! fetches for the host runner (`artifact/read`), and caches decoded PNGs under
//! strict entry and byte caps with LRU eviction.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use loom_app_client::{ContentBlock, MediaKind, MediaSource};

use crate::term::sixel::{MAX_IMAGE_INPUT_BYTES, decode_image_bytes, encode_png};

/// Maximum Base64 payload bytes accepted before whitespace stripping or decode.
pub const MAX_BASE64_IMAGE_BYTES: usize = (MAX_IMAGE_INPUT_BYTES / 3 + 1) * 4 + 4096;

/// Default maximum number of decoded tool images retained in memory.
pub const DEFAULT_MAX_TOOL_IMAGES: usize = 64;
/// Default maximum encoded PNG bytes retained in [`TranscriptImageCache`].
pub const DEFAULT_MAX_TOOL_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum pixel width/height after downscaling.
pub const DEFAULT_MAX_TOOL_IMAGE_DIM: u32 = 1024;
/// Default maximum cell width when estimating inline display dimensions.
pub const DEFAULT_MAX_TOOL_IMAGE_COLS: u16 = 60;
/// Default maximum cell height when estimating inline display dimensions.
pub const DEFAULT_MAX_TOOL_IMAGE_ROWS: u16 = 20;

const CELL_PX_W: f64 = 8.0;
const CELL_PX_H: f64 = 16.0;

/// Backing source for an image attached to a tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolImageSource {
    /// Inline Base64-encoded image bytes.
    Base64 {
        /// MIME type reported by the tool result (e.g. `image/png`).
        media_type: String,
        /// Base64 payload string.
        data: String,
    },
    /// Content-addressed artifact stored by the server and fetched lazily.
    Artifact {
        /// Artifact id passed to `artifact/read`.
        artifact_ref: String,
        /// MIME type reported by the tool result.
        media_type: String,
    },
}

/// Extracted image attachment metadata associated with a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImageRef {
    /// Optional filename or caption supplied by the tool.
    pub name: Option<String>,
    /// Source locator for the image payload.
    pub source: ToolImageSource,
}

/// Decoded, downscaled PNG ready for terminal graphics encoders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedToolImage {
    /// PNG bytes (normalized from PNG/JPEG/GIF/WebP).
    pub png: Vec<u8>,
    /// Downscaled pixel width.
    pub width: u32,
    /// Downscaled pixel height.
    pub height: u32,
    /// Estimated terminal cell columns (assuming ~8x16 px cells).
    pub cols: u16,
    /// Estimated terminal cell rows (assuming ~8x16 px cells).
    pub rows: u16,
}

/// Extract renderable image references from tool-result content blocks.
///
/// Remote URLs are ignored because the terminal frontend never fetches
/// arbitrary network resources.
pub fn extract_tool_image_refs(content: &[ContentBlock]) -> Vec<ToolImageRef> {
    let mut out = Vec::new();
    for block in content {
        let ContentBlock::Media {
            kind: MediaKind::Image,
            media_type,
            source,
            name,
        } = block
        else {
            continue;
        };
        let tool_source = match source {
            MediaSource::Base64 { data }
                if !data.is_empty() && data.len() <= MAX_BASE64_IMAGE_BYTES =>
            {
                ToolImageSource::Base64 {
                    media_type: media_type.clone(),
                    data: data.clone(),
                }
            }
            MediaSource::Artifact(artifact) if !artifact.id.is_empty() => {
                ToolImageSource::Artifact {
                    artifact_ref: artifact.id.clone(),
                    media_type: media_type.clone(),
                }
            }
            MediaSource::Url { .. } | MediaSource::Base64 { .. } | MediaSource::Artifact(_) => {
                continue;
            }
        };
        out.push(ToolImageRef {
            name: name.clone(),
            source: tool_source,
        });
    }
    out
}

/// Estimate terminal cell dimensions preserving aspect ratio within bounds.
pub fn cell_size_for_pixels(width: u32, height: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    if width == 0 || height == 0 || max_cols == 0 || max_rows == 0 {
        return (0, 0);
    }
    let raw_cols = (width as f64) / CELL_PX_W;
    let raw_rows = (height as f64) / CELL_PX_H;
    let scale = (max_cols as f64 / raw_cols)
        .min(max_rows as f64 / raw_rows)
        .min(1.0);
    let cols = (raw_cols * scale).ceil().max(1.0).min(max_cols as f64) as u16;
    let rows = (raw_rows * scale).ceil().max(1.0).min(max_rows as f64) as u16;
    (cols, rows)
}

#[derive(Debug)]
struct CacheEntry {
    image: Arc<DecodedToolImage>,
    last_used: u64,
}

/// Bounded LRU cache of decoded tool images with lazy artifact fetch queuing.
#[derive(Debug)]
pub struct TranscriptImageCache {
    max_entries: usize,
    max_bytes: usize,
    max_dim: u32,
    total_bytes: usize,
    tick: u64,
    entries: HashMap<String, CacheEntry>,
    failed: HashSet<String>,
    pending_artifacts: VecDeque<String>,
    requested_artifacts: HashSet<String>,
}

impl TranscriptImageCache {
    /// Create a cache bounded by `max_entries` and `max_bytes` of PNG data.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            max_dim: DEFAULT_MAX_TOOL_IMAGE_DIM,
            total_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            failed: HashSet::new(),
            pending_artifacts: VecDeque::new(),
            requested_artifacts: HashSet::new(),
        }
    }

    /// Create a cache with the default bounds (64 entries, 16 MiB).
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MAX_TOOL_IMAGES, DEFAULT_MAX_TOOL_IMAGE_BYTES)
    }

    /// Override the maximum pixel dimension used when decoding/downscaling.
    pub fn set_max_dim(&mut self, max_dim: u32) {
        self.max_dim = max_dim.max(1);
    }

    /// Return a cached decoded image without decoding or queuing fetches.
    pub fn get_cached(&self, img_ref: &ToolImageRef) -> Option<Arc<DecodedToolImage>> {
        let key = cache_key(&img_ref.source);
        self.entries.get(&key).map(|entry| Arc::clone(&entry.image))
    }

    /// Resolve a tool image reference from cache, Base64 decode, or artifact queue.
    ///
    /// Base64 images are decoded synchronously and cached. Missing artifacts
    /// are enqueued once for [`Self::pending_artifact_fetches`] and return `None`
    /// until [`Self::insert_artifact_bytes`] supplies their payload.
    pub fn resolve(&mut self, img_ref: &ToolImageRef) -> Option<Arc<DecodedToolImage>> {
        let key = cache_key(&img_ref.source);
        if self.entries.contains_key(&key) {
            self.tick = self.tick.wrapping_add(1);
            let tick = self.tick;
            let entry = self.entries.get_mut(&key)?;
            entry.last_used = tick;
            return Some(Arc::clone(&entry.image));
        }
        if self.failed.contains(&key) {
            return None;
        }
        match &img_ref.source {
            ToolImageSource::Base64 { data, .. } => {
                let raw = decode_base64_payload(data);
                let Some(raw) = raw else {
                    self.record_failure(key);
                    return None;
                };
                let Some(decoded) = decode_and_normalize(&raw, self.max_dim) else {
                    self.record_failure(key);
                    return None;
                };
                self.insert_decoded(key, decoded)
            }
            ToolImageSource::Artifact { artifact_ref, .. } => {
                if self.requested_artifacts.insert(artifact_ref.clone()) {
                    self.pending_artifacts.push_back(artifact_ref.clone());
                }
                None
            }
        }
    }

    /// Decode and cache raw image bytes fetched for an artifact reference.
    pub fn insert_artifact_bytes(
        &mut self,
        artifact_ref: &str,
        bytes: &[u8],
    ) -> Option<Arc<DecodedToolImage>> {
        self.requested_artifacts.remove(artifact_ref);
        self.pending_artifacts.retain(|id| id != artifact_ref);
        let key = artifact_key(artifact_ref);
        let Some(decoded) = decode_and_normalize(bytes, self.max_dim) else {
            self.record_failure(key);
            return None;
        };
        self.failed.remove(&key);
        self.insert_decoded(key, decoded)
    }

    /// Mark an artifact fetch or decode as failed so it is not re-requested.
    pub fn mark_artifact_failed(&mut self, artifact_ref: &str) {
        self.requested_artifacts.remove(artifact_ref);
        self.pending_artifacts.retain(|id| id != artifact_ref);
        self.record_failure(artifact_key(artifact_ref));
    }

    /// Drain deduplicated artifact ids waiting for host `artifact/read` fetches.
    pub fn pending_artifact_fetches(&mut self) -> Vec<String> {
        self.pending_artifacts.drain(..).collect()
    }

    /// Number of decoded images currently cached.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the decode cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total encoded PNG bytes currently retained in the cache.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Clear all cached images, failure markers, and pending fetch requests.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.failed.clear();
        self.pending_artifacts.clear();
        self.requested_artifacts.clear();
        self.total_bytes = 0;
        self.tick = 0;
    }

    fn record_failure(&mut self, key: String) {
        let cap = self.max_entries.saturating_mul(4).max(256);
        if self.failed.len() >= cap {
            self.failed.clear();
        }
        self.failed.insert(key);
    }

    fn insert_decoded(
        &mut self,
        key: String,
        decoded: DecodedToolImage,
    ) -> Option<Arc<DecodedToolImage>> {
        let byte_len = decoded.png.len();
        if self.max_entries == 0 || byte_len > self.max_bytes {
            return None;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.image.png.len());
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(byte_len) > self.max_bytes
        {
            let Some(victim_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.image.png.len());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let arc = Arc::new(decoded);
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.entries.insert(
            key,
            CacheEntry {
                image: Arc::clone(&arc),
                last_used: self.tick,
            },
        );
        Some(arc)
    }
}

impl Default for TranscriptImageCache {
    fn default() -> Self {
        Self::with_defaults()
    }
}

fn artifact_key(artifact_ref: &str) -> String {
    format!("art:{artifact_ref}")
}

fn cache_key(source: &ToolImageSource) -> String {
    match source {
        ToolImageSource::Base64 { data, .. } => {
            let mut hasher = DefaultHasher::new();
            data.hash(&mut hasher);
            format!("b64:{:016x}:{}", hasher.finish(), data.len())
        }
        ToolImageSource::Artifact { artifact_ref, .. } => artifact_key(artifact_ref),
    }
}

fn decode_base64_payload(data: &str) -> Option<Vec<u8>> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_BASE64_IMAGE_BYTES {
        return None;
    }
    if let Ok(bytes) = BASE64_STANDARD.decode(trimmed) {
        return Some(bytes);
    }
    if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        let stripped: String = trimmed
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        return BASE64_STANDARD.decode(stripped).ok();
    }
    None
}

fn decode_and_normalize(bytes: &[u8], max_dim: u32) -> Option<DecodedToolImage> {
    let rgba = decode_image_bytes(bytes, max_dim)?;
    let (cols, rows) = cell_size_for_pixels(
        rgba.width,
        rgba.height,
        DEFAULT_MAX_TOOL_IMAGE_COLS,
        DEFAULT_MAX_TOOL_IMAGE_ROWS,
    );
    let png = encode_png(&rgba)?;
    Some(DecodedToolImage {
        png,
        width: rgba.width,
        height: rgba.height,
        cols,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use loom_app_client::ArtifactRef;
    use std::io::Cursor;

    fn make_png(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(
                    x,
                    y,
                    Rgba([
                        color[0] ^ (x as u8),
                        color[1] ^ (y as u8),
                        color[2],
                        color[3],
                    ]),
                );
            }
        }
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn base64_ref(name: &str, bytes: &[u8]) -> ToolImageRef {
        ToolImageRef {
            name: Some(name.to_string()),
            source: ToolImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: BASE64_STANDARD.encode(bytes),
            },
        }
    }

    fn artifact_ref_item(name: &str, id: &str) -> ToolImageRef {
        ToolImageRef {
            name: Some(name.to_string()),
            source: ToolImageSource::Artifact {
                artifact_ref: id.to_string(),
                media_type: "image/png".to_string(),
            },
        }
    }

    #[test]
    fn extract_tool_image_refs_keeps_base64_and_artifact_and_skips_url() {
        let content = vec![
            ContentBlock::Text {
                text: "chart".to_string(),
            },
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Base64 {
                    data: "YWJj".to_string(),
                },
                name: Some("a.png".to_string()),
            },
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/webp".to_string(),
                source: MediaSource::Artifact(ArtifactRef {
                    id: "deadbeef".to_string(),
                    location: "blobs/deadbeef".to_string(),
                    bytes: 42,
                    sha256: None,
                }),
                name: Some("b.webp".to_string()),
            },
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Url {
                    url: "https://example.com/x.png".to_string(),
                },
                name: None,
            },
            ContentBlock::Media {
                kind: MediaKind::Audio,
                media_type: "audio/wav".to_string(),
                source: MediaSource::Base64 {
                    data: "AAAA".to_string(),
                },
                name: Some("clip.wav".to_string()),
            },
        ];
        let refs = extract_tool_image_refs(&content);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].name.as_deref(), Some("a.png"));
        assert!(matches!(refs[0].source, ToolImageSource::Base64 { .. }));
        assert_eq!(refs[1].name.as_deref(), Some("b.webp"));
        assert!(matches!(
            &refs[1].source,
            ToolImageSource::Artifact { artifact_ref, .. } if artifact_ref == "deadbeef"
        ));
    }

    #[test]
    fn resolve_decodes_base64_and_caches_subsequent_lookups() {
        let mut cache = TranscriptImageCache::with_defaults();
        let img = base64_ref("plot.png", &make_png(32, 32, [10, 20, 30, 255]));
        let first = cache.resolve(&img).expect("decode should succeed");
        assert_eq!(first.width, 32);
        assert_eq!(first.height, 32);
        assert_eq!((first.cols, first.rows), (4, 2));
        let second = cache.resolve(&img).expect("cache hit should succeed");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), first.png.len());
    }

    #[test]
    fn artifact_fetches_are_deduplicated_and_resolved_on_insert() {
        let mut cache = TranscriptImageCache::with_defaults();
        let img = artifact_ref_item("shot.png", "art-1");
        assert!(cache.resolve(&img).is_none());
        assert!(cache.resolve(&img).is_none());
        assert_eq!(cache.pending_artifact_fetches(), vec!["art-1".to_string()]);
        assert!(cache.pending_artifact_fetches().is_empty());

        let decoded = cache
            .insert_artifact_bytes("art-1", &make_png(16, 32, [50, 60, 70, 255]))
            .expect("artifact decode should succeed");
        assert_eq!(decoded.width, 16);
        assert_eq!(decoded.height, 32);
        assert!(cache.resolve(&img).is_some());
    }

    #[test]
    fn cache_enforces_entry_cap_and_byte_cap_with_lru_eviction() {
        let p1 = make_png(24, 24, [1, 2, 3, 255]);
        let p2 = make_png(24, 24, [40, 50, 60, 255]);
        let p3 = make_png(24, 24, [100, 110, 120, 255]);
        let r1 = base64_ref("1.png", &p1);
        let r2 = base64_ref("2.png", &p2);
        let r3 = base64_ref("3.png", &p3);

        let mut cache = TranscriptImageCache::new(2, 1024 * 1024);
        let _ = cache.resolve(&r1).unwrap();
        let _ = cache.resolve(&r2).unwrap();
        // Touch r1 so r2 becomes least recently used.
        let _ = cache.resolve(&r1).unwrap();
        let _ = cache.resolve(&r3).unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.get_cached(&r1).is_some());
        assert!(cache.get_cached(&r2).is_none());
        assert!(cache.get_cached(&r3).is_some());

        // Byte-cap eviction: allow at most slightly more than one image.
        let one_len = cache.get_cached(&r1).unwrap().png.len();
        let mut byte_cache = TranscriptImageCache::new(64, one_len);
        let _ = byte_cache.resolve(&r1).unwrap();
        assert!(byte_cache.total_bytes() <= one_len);
        let _ = byte_cache.resolve(&r2);
        assert!(byte_cache.total_bytes() <= one_len);
        assert!(byte_cache.len() <= 1);
    }

    #[test]
    fn corrupt_base64_and_failed_artifacts_do_not_requeue() {
        let mut cache = TranscriptImageCache::with_defaults();
        let bad = ToolImageRef {
            name: Some("bad.png".to_string()),
            source: ToolImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "not-valid-base64!!!".to_string(),
            },
        };
        assert!(cache.resolve(&bad).is_none());
        assert!(cache.is_empty());

        let missing = artifact_ref_item("missing.png", "art-missing");
        assert!(cache.resolve(&missing).is_none());
        assert_eq!(cache.pending_artifact_fetches(), vec!["art-missing"]);
        cache.mark_artifact_failed("art-missing");
        assert!(cache.resolve(&missing).is_none());
        assert!(cache.pending_artifact_fetches().is_empty());
    }

    #[test]
    fn cell_size_preserves_aspect_ratio_within_caps() {
        assert_eq!(cell_size_for_pixels(160, 160, 60, 20), (20, 10));
        assert_eq!(cell_size_for_pixels(800, 800, 20, 20), (20, 10));
        assert_eq!(cell_size_for_pixels(0, 100, 20, 20), (0, 0));
    }

    #[test]
    fn render_image_placeholder_rows_reserves_slots_or_falls_back() {
        let images = vec![
            base64_ref("chart.png", b"abc"),
            ToolImageRef {
                name: None,
                source: ToolImageSource::Artifact {
                    artifact_ref: "art-9".to_string(),
                    media_type: "image/png".to_string(),
                },
            },
        ];

        let fallback = super::super::render_image_placeholder_rows(&images, 40, false);
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback[0].to_string(), "[image: chart.png]");
        assert_eq!(fallback[1].to_string(), "[image]");

        let reserved = super::super::render_image_placeholder_rows(&images, 20, true);
        let per_image = 1 + super::super::DEFAULT_INLINE_IMAGE_PLACEHOLDER_ROWS;
        assert_eq!(reserved.len(), 2 * per_image);
        assert_eq!(reserved[0].to_string(), "[image: chart.png]");
        assert_eq!(reserved[1].to_string(), " ".repeat(20));
        assert_eq!(reserved[per_image].to_string(), "[image]");
    }

    #[test]
    fn snapshot_tool_result_populates_transcript_tool_images() {
        use loom_app_client::{Message, SessionStatus};
        use loom_protocol::{SessionInfo, Snapshot, SnapshotMessage};

        let png = make_png(8, 8, [12, 34, 56, 255]);
        let b64 = BASE64_STANDARD.encode(&png);
        let msg = Message::tool_results(vec![ContentBlock::tool_result(
            "call-img",
            Some("screenshot".to_string()),
            vec![
                ContentBlock::Text {
                    text: "captured".to_string(),
                },
                ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: "image/png".to_string(),
                    source: MediaSource::Base64 { data: b64 },
                    name: Some("screen.png".to_string()),
                },
            ],
            false,
        )]);
        let snapshot = Snapshot {
            session_id: "s-media".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: vec![SnapshotMessage {
                entry_id: Some("e1".to_string()),
                message: msg,
            }],
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        };
        let mut transcript = super::super::Transcript::from_snapshot(&snapshot);
        assert_eq!(transcript.tool_images("call-img").len(), 1);
        assert_eq!(
            transcript.tool_images("call-img")[0].name.as_deref(),
            Some("screen.png")
        );
        let img_ref = transcript.tool_images("call-img")[0].clone();
        let decoded = transcript
            .image_cache_mut()
            .resolve(&img_ref)
            .expect("base64 tool image should decode");
        assert_eq!((decoded.width, decoded.height), (8, 8));
        assert!(transcript.tool_images("unknown").is_empty());
    }

    #[test]
    fn oversized_base64_payload_is_rejected_before_clone_or_decode() {
        let oversized = "A".repeat(MAX_BASE64_IMAGE_BYTES + 1);
        let content = vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Base64 {
                data: oversized.clone(),
            },
            name: Some("huge.png".to_string()),
        }];
        assert!(extract_tool_image_refs(&content).is_empty());
        assert!(decode_base64_payload(&oversized).is_none());

        let mut cache = TranscriptImageCache::with_defaults();
        let direct = ToolImageRef {
            name: Some("huge.png".to_string()),
            source: ToolImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: oversized,
            },
        };
        assert!(cache.resolve(&direct).is_none());
        assert!(cache.is_empty());
    }
}
