//! Regression tests for `CodingAttachmentProcessor` wiring and accurate
//! `BackendCapabilities::media` advertisement in `loom-coding-agent`.

use std::io::Cursor;

use image::{ImageBuffer, ImageFormat, Rgba};
use loom_app_server::AttachmentProcessor;
use loom_coding_agent::attachments::CodingAttachmentProcessor;
use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::app_server::app_server_components;
use loom_core::MediaKind;

fn encode_solid_png(width: u32, height: u32) -> Vec<u8> {
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(width, height, Rgba([10, 120, 220, 255]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

#[test]
fn coding_app_server_advertises_only_image_and_file_media_and_normalizes_images() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server_config, _factory) =
        app_server_components(dir.path().to_path_buf(), Config::default());
    assert_eq!(
        server_config.capabilities.media,
        vec![MediaKind::Image, MediaKind::File]
    );

    let processor = CodingAttachmentProcessor::new();
    // Corrupt PNG rejected.
    assert!(
        processor
            .process("image/png", b"# markdown".to_vec())
            .is_err()
    );
    // Unsupported MIME rejected.
    assert!(
        processor
            .process("text/markdown", b"# hi".to_vec())
            .is_err()
    );
    assert!(processor.process("audio/mpeg", b"mp3".to_vec()).is_err());
    // Spoofed PDF rejected; real PDF accepted.
    assert!(
        processor
            .process("application/pdf", b"nope".to_vec())
            .is_err()
    );
    assert!(
        processor
            .process("application/pdf", b"%PDF-1.4\n%%EOF".to_vec())
            .is_ok()
    );

    // Oversized dimensions (>2048px) are downscaled through process_image_bytes.
    let big_png = encode_solid_png(2400, 1200);
    let processed = processor
        .process("image/png", big_png)
        .expect("process oversized png");
    let decoded = image::load_from_memory(&processed.bytes).expect("decode normalized image");
    assert!(decoded.width() <= 2048 && decoded.height() <= 2048);
}
