//! Inline terminal image protocol encoders (Kitty graphics and iTerm2 OSC 1337).
//!
//! Pure, zero-I/O helpers gated by [`CapabilityProfile::inline_images`].
//! Unsupported terminals (including SSH, multiplexers, and `TERM=dumb`) return
//! `None` so callers fall back seamlessly to half-block character logos.

use std::collections::HashMap;

use super::capability::InlineImageProtocol;
use super::output::encode_base64;

const KITTY_CHUNK_LEN: usize = 4096;
const KITTY_IMAGE_ID: u32 = 1;
/// First Kitty image id reserved for dynamic tool-result images (id 1 stays
/// reserved for the welcome logo).
pub const FIRST_DYNAMIC_KITTY_IMAGE_ID: u32 = 2;
/// Maximum id encodable in the 24-bit foreground color used by Kitty Unicode
/// placeholders.
const MAX_KITTY_IMAGE_ID: u32 = 0x00FF_FFFF;
/// Default maximum number of images retained in [`KittyImageCache`].
pub const DEFAULT_MAX_KITTY_IMAGES: usize = 32;
/// Default maximum encoded bytes retained in [`KittyImageCache`].
pub const DEFAULT_MAX_KITTY_BYTES: usize = 32 * 1024 * 1024;
/// Kitty combining diacritics table for row/column indices in Unicode
/// placeholders (`rowcolumn-diacritics.txt`, prefix 0..35).
const KITTY_DIACRITICS: &[char] = &[
    '\u{0305}', '\u{030d}', '\u{030e}', '\u{0310}', '\u{0312}', '\u{033d}', '\u{033e}', '\u{033f}',
    '\u{0346}', '\u{034a}', '\u{034b}', '\u{034c}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035b}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036a}', '\u{036b}', '\u{036c}', '\u{036d}', '\u{036e}', '\u{036f}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}',
];
/// Kitty Unicode placeholder code point (U+10EEEE).
const KITTY_PLACEHOLDER_CHAR: char = '\u{10eeee}';

/// Source pixel crop rectangle for partial Kitty placement when scrolled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCropRect {
    /// Left offset in source image pixels.
    pub x: u32,
    /// Top offset in source image pixels.
    pub y: u32,
    /// Width of the cropped source region in pixels.
    pub w: u32,
    /// Height of the cropped source region in pixels.
    pub h: u32,
}

/// Encode a PNG payload for upload under a caller-chosen Kitty image id.
///
/// When `virtual_tmux` is `true`, emits `a=T,U=1` with `c`/`r` so Kitty/Ghostty
/// bind the image to a tmux virtual Unicode placeholder instead of drawing at
/// the current cursor. Otherwise emits `a=t` (transmit only) so callers can
/// position and crop instances with [`encode_kitty_place`].
pub fn encode_kitty_upload(
    id: u32,
    png: &[u8],
    cols: u16,
    rows: u16,
    virtual_tmux: bool,
) -> Vec<u8> {
    if id == 0 || png.is_empty() || cols == 0 || rows == 0 {
        return Vec::new();
    }
    let b64 = encode_base64(png);
    let mut out = String::with_capacity(b64.len() + 128);
    let bytes = b64.as_bytes();
    let mut offset = 0usize;
    let mut first = true;
    while offset < bytes.len() {
        let end = (offset + KITTY_CHUNK_LEN).min(bytes.len());
        let more = u8::from(end < bytes.len());
        let chunk = &b64[offset..end];
        if first {
            if virtual_tmux {
                out.push_str(&format!(
                    "\x1b_Ga=T,U=1,f=100,i={id},c={cols},r={rows},q=2,m={more};{chunk}\x1b\\"
                ));
            } else {
                out.push_str(&format!(
                    "\x1b_Ga=t,f=100,i={id},q=2,m={more};{chunk}\x1b\\"
                ));
            }
            first = false;
        } else {
            out.push_str(&format!("\x1b_Gm={more};{chunk}\x1b\\"));
        }
        offset = end;
    }
    out.into_bytes()
}

/// Reuse an already-uploaded Kitty image via `a=p` without re-uploading bytes.
///
/// An optional [`ImageCropRect`] applies `x,y,w,h` source cropping for images
/// partially scrolled past a viewport edge. `C=1` keeps the cursor stationary.
pub fn encode_kitty_place(
    id: u32,
    placement_id: u32,
    cols: u16,
    rows: u16,
    crop: Option<ImageCropRect>,
) -> Vec<u8> {
    if id == 0 || cols == 0 || rows == 0 {
        return Vec::new();
    }
    let mut seq = format!("\x1b_Ga=p,i={id}");
    if placement_id != 0 {
        seq.push_str(&format!(",p={placement_id}"));
    }
    seq.push_str(&format!(",c={cols},r={rows}"));
    if let Some(rect) = crop
        && rect.w > 0
        && rect.h > 0
    {
        seq.push_str(&format!(
            ",x={},y={},w={},h={}",
            rect.x, rect.y, rect.w, rect.h
        ));
    }
    seq.push_str(",C=1,q=2\x1b\\");
    seq.into_bytes()
}

/// Delete an uploaded Kitty image and all of its placements by id.
pub fn encode_kitty_delete_by_id(id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

/// Delete a single Kitty placement while keeping the uploaded image data.
pub fn encode_kitty_delete_placement(id: u32, placement_id: u32) -> String {
    format!("\x1b_Ga=d,d=i,i={id},p={placement_id},q=2\x1b\\")
}

/// Build a grid of Kitty Unicode placeholder lines for tmux virtual placements.
///
/// Encodes the low 24 bits of `id` as the RGB foreground color and emits
/// `U+10EEEE` plus Kitty row/column combining diacritics per cell.
pub fn format_tmux_unicode_placeholder_grid(id: u32, cols: u16, rows: u16) -> Vec<String> {
    if id == 0 || cols == 0 || rows == 0 {
        return Vec::new();
    }
    let r = (id >> 16) & 0xFF;
    let g = (id >> 8) & 0xFF;
    let b = id & 0xFF;
    let prefix = format!("\x1b[38;2;{r};{g};{b}m");
    let mut lines = Vec::with_capacity(usize::from(rows));
    for row in 0..usize::from(rows) {
        let mut line = String::with_capacity(prefix.len() + usize::from(cols) * 8 + 8);
        line.push_str(&prefix);
        let row_diacritic = KITTY_DIACRITICS.get(row).copied();
        for col in 0..usize::from(cols) {
            line.push(KITTY_PLACEHOLDER_CHAR);
            if let Some(rd) = row_diacritic {
                line.push(rd);
                if let Some(cd) = KITTY_DIACRITICS.get(col).copied() {
                    line.push(cd);
                }
            }
        }
        line.push_str("\x1b[39m");
        lines.push(line);
    }
    lines
}

/// Result returned by [`KittyImageCache::get_or_insert`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyCacheLookup {
    /// Non-zero Kitty image id (`>= 2`, leaving id `1` for the welcome logo).
    pub id: u32,
    /// `true` when the image is already uploaded and can be reused via `a=p`.
    pub cache_hit: bool,
    /// Previously cached image ids evicted to stay within configured bounds.
    pub evicted_ids: Vec<u32>,
}

#[derive(Debug, Clone, Copy)]
struct KittyCacheEntry {
    id: u32,
    byte_len: usize,
    last_used: u64,
}

/// Bounded LRU tracker mapping content hashes to Kitty image ids.
///
/// IDs start at `2` (leaving id `1` for the welcome logo) and wrap within the
/// 24-bit Unicode-placeholder range while skipping any currently live id.
#[derive(Debug)]
pub struct KittyImageCache {
    max_images: usize,
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    next_id: u32,
    entries: HashMap<u64, KittyCacheEntry>,
}

impl KittyImageCache {
    /// Create a bounded cache enforcing `max_images` and `max_bytes`.
    pub fn new(max_images: usize, max_bytes: usize) -> Self {
        Self {
            max_images,
            max_bytes,
            total_bytes: 0,
            tick: 0,
            next_id: FIRST_DYNAMIC_KITTY_IMAGE_ID,
            entries: HashMap::new(),
        }
    }

    /// Create a cache with defaults (32 images, 32 MiB).
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MAX_KITTY_IMAGES, DEFAULT_MAX_KITTY_BYTES)
    }

    /// Look up or allocate a Kitty image id for `(content_hash, byte_len)`.
    ///
    /// Evicted ids are returned so the terminal layer can delete off-screen
    /// images with [`encode_kitty_delete_by_id`].
    pub fn get_or_insert(&mut self, content_hash: u64, byte_len: usize) -> KittyCacheLookup {
        let mut evicted_ids = Vec::new();
        if let Some(entry) = self.entries.get_mut(&content_hash) {
            if entry.byte_len == byte_len {
                self.tick = self.tick.wrapping_add(1);
                entry.last_used = self.tick;
                return KittyCacheLookup {
                    id: entry.id,
                    cache_hit: true,
                    evicted_ids,
                };
            }
            if let Some(old) = self.entries.remove(&content_hash) {
                self.total_bytes = self.total_bytes.saturating_sub(old.byte_len);
                evicted_ids.push(old.id);
            }
        }

        let id = self.allocate_id();
        if self.max_images == 0 || byte_len > self.max_bytes {
            // Preserve the total_bytes invariant by draining rather than
            // retaining an oversized entry.
            for (_, entry) in self.entries.drain() {
                evicted_ids.push(entry.id);
            }
            self.total_bytes = 0;
            return KittyCacheLookup {
                id,
                cache_hit: false,
                evicted_ids,
            };
        }

        while self.entries.len() >= self.max_images
            || self.total_bytes.saturating_add(byte_len) > self.max_bytes
        {
            let Some(victim_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len);
                evicted_ids.push(removed.id);
            }
        }

        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.entries.insert(
            content_hash,
            KittyCacheEntry {
                id,
                byte_len,
                last_used: self.tick,
            },
        );
        KittyCacheLookup {
            id,
            cache_hit: false,
            evicted_ids,
        }
    }

    /// Look up a cached image id and mark it recently used.
    pub fn get(&mut self, content_hash: u64) -> Option<u32> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(&content_hash)?;
        entry.last_used = tick;
        Some(entry.id)
    }

    /// Number of tracked uploaded images.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no uploaded images are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total tracked image bytes.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Remove all entries and return their Kitty ids for terminal deletion.
    pub fn drain_all(&mut self) -> Vec<u32> {
        self.total_bytes = 0;
        self.entries.drain().map(|(_, entry)| entry.id).collect()
    }

    fn allocate_id(&mut self) -> u32 {
        loop {
            let candidate = self.next_id;
            self.next_id = if candidate >= MAX_KITTY_IMAGE_ID {
                FIRST_DYNAMIC_KITTY_IMAGE_ID
            } else {
                candidate + 1
            };
            if !self.entries.values().any(|entry| entry.id == candidate) {
                return candidate;
            }
        }
    }
}

impl Default for KittyImageCache {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// Encode a PNG payload for display in `cols × rows` cells at the current cursor.
pub fn encode_inline_image(
    protocol: InlineImageProtocol,
    png: &[u8],
    cols: u16,
    rows: u16,
) -> Option<String> {
    if png.is_empty() || cols == 0 || rows == 0 {
        return None;
    }
    match protocol {
        InlineImageProtocol::None => None,
        InlineImageProtocol::Iterm2 => {
            let b64 = encode_base64(png);
            Some(format!(
                "\x1b]1337;File=inline=1;preserveAspectRatio=1;width={cols};height={rows}:{b64}\x07"
            ))
        }
        InlineImageProtocol::Kitty => {
            let b64 = encode_base64(png);
            let mut out = String::with_capacity(b64.len() + 128);
            let bytes = b64.as_bytes();
            let mut offset = 0usize;
            let mut first = true;
            while offset < bytes.len() {
                let end = (offset + KITTY_CHUNK_LEN).min(bytes.len());
                let more = u8::from(end < bytes.len());
                let chunk = &b64[offset..end];
                if first {
                    out.push_str(&format!(
                        "\x1b_Ga=T,f=100,i={KITTY_IMAGE_ID},c={cols},r={rows},q=2,m={more};{chunk}\x1b\\"
                    ));
                    first = false;
                } else {
                    out.push_str(&format!("\x1b_Gm={more};{chunk}\x1b\\"));
                }
                offset = end;
            }
            Some(out)
        }
    }
}

/// Escape sequence to clear a previously drawn welcome image, if supported.
pub fn encode_delete_image(protocol: InlineImageProtocol) -> Option<&'static str> {
    match protocol {
        InlineImageProtocol::Kitty => Some("\x1b_Ga=d,d=I,i=1,q=2\x1b\\"),
        InlineImageProtocol::Iterm2 | InlineImageProtocol::None => None,
    }
}

/// Wrap an inline image escape sequence with cursor save/move/restore (0-based `x`, `y`).
pub fn format_image_placement(
    protocol: InlineImageProtocol,
    png: &[u8],
    x: u16,
    y: u16,
    cols: u16,
    rows: u16,
) -> Option<Vec<u8>> {
    let payload = encode_inline_image(protocol, png, cols, rows)?;
    let row = y.saturating_add(1);
    let col = x.saturating_add(1);
    let mut bytes = Vec::with_capacity(payload.len() + 32);
    bytes.extend_from_slice(b"\x1b7");
    bytes.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    bytes.extend_from_slice(payload.as_bytes());
    bytes.extend_from_slice(b"\x1b8");
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_protocol_returns_no_sequence() {
        assert!(encode_inline_image(InlineImageProtocol::None, b"png", 12, 6).is_none());
        assert!(encode_delete_image(InlineImageProtocol::None).is_none());
    }

    #[test]
    fn iterm2_encodes_osc_1337_inline_png() {
        let seq = encode_inline_image(InlineImageProtocol::Iterm2, b"abc", 12, 6).unwrap();
        assert!(
            seq.starts_with("\x1b]1337;File=inline=1;preserveAspectRatio=1;width=12;height=6:")
        );
        assert!(seq.ends_with('\x07'));
        assert!(seq.contains("YWJj"));
    }

    #[test]
    fn kitty_chunks_large_payload_and_suppresses_ok_responses() {
        let big = vec![0x42u8; 5000];
        let seq = encode_inline_image(InlineImageProtocol::Kitty, &big, 12, 6).unwrap();
        assert!(seq.starts_with("\x1b_Ga=T,f=100,i=1,c=12,r=6,q=2,m=1;"));
        assert!(seq.contains("\x1b_Gm=0;"));
        assert!(seq.ends_with("\x1b\\"));
        assert!(encode_delete_image(InlineImageProtocol::Kitty).is_some());
    }

    #[test]
    fn placement_wraps_with_save_move_and_restore() {
        let bytes =
            format_image_placement(InlineImageProtocol::Iterm2, b"abc", 10, 4, 12, 6).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("\x1b7\x1b[5;11H"));
        assert!(text.ends_with("\x1b8"));
    }

    #[test]
    fn kitty_upload_chunks_and_supports_tmux_virtual_flag() {
        let payload = vec![0x55u8; 5000];
        let virtual_seq = String::from_utf8(encode_kitty_upload(7, &payload, 20, 8, true)).unwrap();
        assert!(virtual_seq.starts_with("\x1b_Ga=T,U=1,f=100,i=7,c=20,r=8,q=2,m=1;"));
        assert!(virtual_seq.contains("\x1b_Gm=0;"));
        assert!(virtual_seq.ends_with("\x1b\\"));

        let direct_seq = String::from_utf8(encode_kitty_upload(7, b"png", 10, 5, false)).unwrap();
        assert!(direct_seq.starts_with("\x1b_Ga=t,f=100,i=7,q=2,m=0;"));
        assert!(!direct_seq.contains("U=1"));
        assert!(encode_kitty_upload(0, b"png", 10, 5, false).is_empty());
        assert!(encode_kitty_upload(7, b"", 10, 5, false).is_empty());
    }

    #[test]
    fn kitty_place_and_delete_emit_reuse_crop_and_scoped_deletes() {
        let plain = String::from_utf8(encode_kitty_place(5, 9, 12, 6, None)).unwrap();
        assert_eq!(plain, "\x1b_Ga=p,i=5,p=9,c=12,r=6,C=1,q=2\x1b\\");

        let cropped = String::from_utf8(encode_kitty_place(
            5,
            9,
            12,
            3,
            Some(ImageCropRect {
                x: 0,
                y: 64,
                w: 120,
                h: 64,
            }),
        ))
        .unwrap();
        assert_eq!(
            cropped,
            "\x1b_Ga=p,i=5,p=9,c=12,r=3,x=0,y=64,w=120,h=64,C=1,q=2\x1b\\"
        );

        assert_eq!(encode_kitty_delete_by_id(5), "\x1b_Ga=d,d=I,i=5,q=2\x1b\\");
        assert_eq!(
            encode_kitty_delete_placement(5, 9),
            "\x1b_Ga=d,d=i,i=5,p=9,q=2\x1b\\"
        );
    }

    #[test]
    fn tmux_unicode_placeholder_grid_encodes_id_and_diacritics() {
        let id = 0x01_02_03;
        let rows = format_tmux_unicode_placeholder_grid(id, 2, 2);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("\x1b[38;2;1;2;3m"));
        assert!(rows[0].ends_with("\x1b[39m"));
        assert!(rows[0].contains("\u{10eeee}\u{0305}\u{0305}"));
        assert!(rows[0].contains("\u{10eeee}\u{0305}\u{030d}"));
        assert!(rows[1].contains("\u{10eeee}\u{030d}\u{0305}"));
        assert!(rows[1].contains("\u{10eeee}\u{030d}\u{030d}"));
        assert!(format_tmux_unicode_placeholder_grid(0, 2, 2).is_empty());
    }

    #[test]
    fn kitty_image_cache_reserves_welcome_id_and_evicts_lru() {
        let mut cache = KittyImageCache::new(2, 100);
        let first = cache.get_or_insert(10, 40);
        assert!(!first.cache_hit);
        assert_eq!(first.id, 2);
        assert!(first.evicted_ids.is_empty());

        let second = cache.get_or_insert(20, 40);
        assert!(!second.cache_hit);
        assert_eq!(second.id, 3);
        assert!(second.evicted_ids.is_empty());

        // Touch first so second is least recently used.
        let hit = cache.get_or_insert(10, 40);
        assert!(hit.cache_hit);
        assert_eq!(hit.id, first.id);

        let third = cache.get_or_insert(30, 40);
        assert!(!third.cache_hit);
        assert_eq!(third.evicted_ids, vec![second.id]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 80);

        // Hash collision with different byte_len replaces old id.
        let collision = cache.get_or_insert(10, 50);
        assert!(!collision.cache_hit);
        assert_eq!(collision.evicted_ids, vec![first.id]);
        assert!(cache.total_bytes() <= 100);

        let drained = cache.drain_all();
        assert_eq!(drained.len(), 2);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn kitty_image_cache_handles_oversized_entry_without_exceeding_cap() {
        let mut cache = KittyImageCache::new(4, 50);
        let a = cache.get_or_insert(1, 30);
        let big = cache.get_or_insert(2, 100);
        assert!(!big.cache_hit);
        assert_eq!(big.evicted_ids, vec![a.id]);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }
}
