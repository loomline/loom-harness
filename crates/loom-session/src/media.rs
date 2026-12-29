use loom_core::{ContentBlock, MediaKind, MediaSource, Message};

/// Default high-water hysteresis slack added on top of `max_context_images`
/// before batch-evicting older images back down to `max_context_images`.
pub const DEFAULT_MEDIA_HYSTERESIS_SLACK: usize = 3;

/// Counts image media blocks in a projected transcript, including images nested
/// inside tool results. Only `MediaKind::Image` is budgeted; other media kinds
/// pass through untouched.
pub fn count_context_media(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| count_image_blocks(&message.content))
        .sum()
}

fn count_image_blocks(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult { content, .. } => count_image_blocks(content),
            ContentBlock::Media {
                kind: MediaKind::Image,
                ..
            } => 1,
            _ => 0,
        })
        .sum()
}

/// Base64 decoded byte length estimate: 3 output bytes per 4 input chars is
/// exact for well-formed base64 with optional `=` padding.
fn base64_decoded_len(data: &str) -> usize {
    let unpadded = data.trim_end_matches('=');
    (unpadded.len() * 3) / 4
}

fn placeholder(media_type: &str, source: &MediaSource) -> String {
    let (bytes, ref_id) = match source {
        MediaSource::Artifact(artifact) => (artifact.bytes, artifact.id.as_str()),
        MediaSource::Base64 { data } => (base64_decoded_len(data), "inline"),
        MediaSource::Url { url } => (0, url.as_str()),
    };
    format!("[image omitted: {media_type} {bytes} bytes; ref {ref_id}]")
}

fn replace_images(blocks: &mut [ContentBlock], to_remove: &mut usize) -> usize {
    let mut replaced = 0;
    for block in blocks.iter_mut() {
        match block {
            ContentBlock::ToolResult { content, .. } => {
                replaced += replace_images(content, to_remove);
            }
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type,
                source,
                ..
            } if *to_remove > 0 => {
                let text = placeholder(media_type, source);
                *block = ContentBlock::Text { text };
                *to_remove -= 1;
                replaced += 1;
            }
            _ => {}
        }
    }
    replaced
}

/// Caps the number of image media blocks in a projected transcript by replacing
/// the oldest images beyond `max_images` with a text placeholder. Operates on a
/// projected/cloned message list so the session log never loses media; the
/// newest `max_images` images are kept in chronological order (nested
/// tool-result content included). Returns the number of blocks replaced.
pub fn limit_context_media(messages: &mut [Message], max_images: usize) -> usize {
    limit_context_media_with_hysteresis(messages, max_images, 0, 0, true)
}

/// Caps image media blocks using batch hysteresis so appending individual
/// images past `max_images` does not mutate the cached prefix on every turn.
///
/// - When `max_images == 0`, all images are omitted immediately (no slack, no
///   underflow).
/// - Let `clamped_prev = prev_omitted.min(total_images)` and
///   `active_images = total_images - clamped_prev`.
/// - When `active_images > max_images.saturating_add(slack)` OR
///   (`force_evict_to_target && active_images > max_images`), batch-evicts down
///   to `max_images` (`target_omitted = total_images - max_images`).
/// - Otherwise keeps `clamped_prev` frozen so previously sent prefixes stay
///   byte-identical and previously omitted images are not restored mid-epoch.
///
/// Returns the total number of oldest image blocks omitted.
pub fn limit_context_media_with_hysteresis(
    messages: &mut [Message],
    max_images: usize,
    slack: usize,
    prev_omitted: usize,
    force_evict_to_target: bool,
) -> usize {
    let total = count_context_media(messages);
    if total == 0 {
        return 0;
    }
    let target_omitted = if max_images == 0 {
        total
    } else {
        let clamped_prev = prev_omitted.min(total);
        let active = total.saturating_sub(clamped_prev);
        let high_water = max_images.saturating_add(slack);
        if active > high_water || (force_evict_to_target && active > max_images) {
            total.saturating_sub(max_images)
        } else {
            clamped_prev
        }
    };
    if target_omitted == 0 {
        return 0;
    }
    let mut to_remove = target_omitted;
    let mut replaced = 0;
    for message in messages.iter_mut() {
        replaced += replace_images(&mut message.content, &mut to_remove);
    }
    replaced
}
