//! Inline terminal image protocol encoders (Kitty graphics and iTerm2 OSC 1337).
//!
//! Pure, zero-I/O helpers gated by [`CapabilityProfile::inline_images`].
//! Unsupported terminals (including SSH, multiplexers, and `TERM=dumb`) return
//! `None` so callers fall back seamlessly to half-block character logos.

use super::capability::InlineImageProtocol;
use super::output::encode_base64;

const KITTY_CHUNK_LEN: usize = 4096;
const KITTY_IMAGE_ID: u32 = 1;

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
}
