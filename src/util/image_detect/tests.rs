use super::*;

#[test]
fn detects_png_with_ihdr() {
    // Minimal valid PNG header: sig + length + "IHDR".
    let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(&[0, 0, 0, 13]); // IHDR length = 13
    bytes.extend_from_slice(b"IHDR");
    assert_eq!(detect_media_type(&bytes), Some("image/png"));
}

#[test]
fn rejects_png_signature_with_wrong_chunk() {
    let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(&[0, 0, 0, 8]);
    bytes.extend_from_slice(b"acTL"); // animated PNG chunk
    assert!(detect_media_type(&bytes).is_none());
}

#[test]
fn detects_jpeg() {
    let bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    assert_eq!(detect_media_type(&bytes), Some("image/jpeg"));
}

#[test]
fn rejects_jpeg_ls() {
    // JPEG-LS: 0xFF 0xD8 0xFF 0xF7 — Anthropic doesn't accept it.
    let bytes = vec![0xFF, 0xD8, 0xFF, 0xF7];
    assert!(detect_media_type(&bytes).is_none());
}

#[test]
fn detects_gif_both_versions() {
    assert_eq!(detect_media_type(b"GIF87a...."), Some("image/gif"));
    assert_eq!(detect_media_type(b"GIF89a...."), Some("image/gif"));
}

#[test]
fn detects_webp() {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 100]); // size
    bytes.extend_from_slice(b"WEBP");
    assert_eq!(detect_media_type(&bytes), Some("image/webp"));
}

#[test]
fn rejects_non_image_bytes() {
    assert!(detect_media_type(b"just some text").is_none());
    assert!(detect_media_type(b"").is_none());
    assert!(detect_media_type(&[0x00; 20]).is_none());
}

#[test]
fn magic_bytes_beat_extension() {
    // A "png" file that's actually a JPEG in disguise → JPEG.
    let bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    assert_eq!(detect_media_type(&bytes), Some("image/jpeg"));
}
