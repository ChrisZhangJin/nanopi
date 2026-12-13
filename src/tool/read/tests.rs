use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-read-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[tokio::test]
async fn oversized_utf8_first_line_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("minified.txt"), "你".repeat(1024 * 1024)).unwrap();
    let out = ReadTool
        .execute(
            json!({"path": "minified.txt", "limit": 1}),
            &ToolContext {
                cwd: dir.path().to_path_buf(),
            },
        )
        .await
        .unwrap();
    assert!(out.content.len() <= DEFAULT_MAX_BYTES + 256);
    assert!(
        !out.content.contains('\u{fffd}'),
        "a byte limit must not corrupt UTF-8"
    );
    assert!(out.content.contains("line 1 truncated (byte limit hit)"));
    assert!(
        !out.content.contains("offset=1"),
        "line paging cannot recover a partial first line"
    );
    assert_eq!(out.metadata.unwrap()["truncated"], true);
}

#[test]
fn long_lines_are_scanned_with_bounded_buffers() {
    let mut page = TextPage::new(1, Some(1));
    let chunk = [b'x'; 8192];
    for _ in 0..1024 {
        page.push(&chunk).unwrap();
        assert!(page.line.len() <= DEFAULT_MAX_BYTES + 1);
        assert!(page.output.len() <= DEFAULT_MAX_BYTES);
    }
    page.push(b"\r\nsecond\r\nthird").unwrap();
    page.finish().unwrap();
    assert_eq!(page.output, "second\n");
    assert_eq!(page.total, 3);
}

#[test]
fn chunk_boundaries_preserve_lines_and_utf8() {
    for bytes in ["a\r\n你好\n\nend".as_bytes(), b"a\n", b"", b"\n", b"tail\r"] {
        let source = std::str::from_utf8(bytes).unwrap();
        let mut page = TextPage::new(0, None);
        for chunk in bytes.chunks(1) {
            page.push(chunk).unwrap();
        }
        page.finish().unwrap();
        assert_eq!(page.total, source.lines().count());
        assert_eq!(
            page.output,
            source.lines().map(|s| format!("{s}\n")).collect::<String>()
        );
    }
    let mut invalid = TextPage::new(100, Some(0));
    assert!(
        invalid.push(b"valid\n\xff").is_err(),
        "even skipped bytes must be validated"
    );
    let mut incomplete = TextPage::new(0, None);
    incomplete.push(b"\xe4\xbd").unwrap();
    assert!(incomplete.finish().is_err());
}

#[tokio::test]
async fn paged_read_stamps_bytes_beyond_the_returned_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paged.txt");
    let mut text = "first\n".to_owned();
    text.push_str(&"x\n".repeat(50_000));
    std::fs::write(&path, &text).unwrap();
    let out = ReadTool
        .execute(
            json!({"path": "paged.txt", "limit": 1}),
            &ToolContext {
                cwd: dir.path().to_path_buf(),
            },
        )
        .await
        .unwrap();
    assert_eq!(out.content, "first\n");
    assert_eq!(out.metadata.unwrap()["lines"], 50_001);
    assert!(crate::tool::file_state::global().check(&path).is_ok());
    let last = text.len() - 2;
    text.replace_range(last..last + 1, "y");
    std::fs::write(&path, text).unwrap();
    assert!(crate::tool::file_state::global().check(&path).is_err());
}

#[tokio::test]
async fn extreme_offset_and_limit_do_not_overflow() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("small.txt"), "a\nb").unwrap();
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
    };
    let out = ReadTool
        .execute(
            json!({"path": "small.txt", "offset": u64::MAX, "limit": u64::MAX}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.content.is_empty());
    let out = ReadTool
        .execute(
            json!({"path": "small.txt", "offset": 1, "limit": u64::MAX}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(out.content, "b\n");
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_is_rejected_without_waiting_for_a_writer() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pipe");
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a valid NUL-terminated path in our tempdir.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        ReadTool.execute(
            json!({"path": "pipe"}),
            &ToolContext {
                cwd: dir.path().to_path_buf(),
            },
        ),
    )
    .await
    .expect("FIFO open must not block");
    assert!(out.unwrap_err().to_string().contains("not a regular file"));
}

#[tokio::test]
async fn reads_full_file() {
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "line1\nline2\nline3\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = ReadTool
        .execute(json!({"path": "hello.txt"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("line2"));
    assert!(!out.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The whole-file version token (§3): present on every text read,
/// stable across reads, changes when the bytes change, and the same
/// for a paged read as for a full one — it describes the whole file.
#[tokio::test]
async fn metadata_carries_a_whole_file_version_token() {
    let dir = tmp();
    std::fs::write(dir.join("v.txt"), "a\nb\nc\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };

    let full = ReadTool
        .execute(json!({"path": "v.txt"}), &ctx)
        .await
        .unwrap();
    let v1 = full
        .metadata
        .as_ref()
        .and_then(|m| m["version"].as_str())
        .expect("text reads carry a version token")
        .to_string();
    assert!(v1.contains(':'), "token is \"<hash>:<len>\": {v1}");

    // Paged read: same token, because the token is about the file.
    let page = ReadTool
        .execute(json!({"path": "v.txt", "offset": 1, "limit": 1}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        page.metadata.as_ref().and_then(|m| m["version"].as_str()),
        Some(v1.as_str()),
        "a partial read still reports the whole-file version"
    );

    // Changed bytes → changed token.
    std::fs::write(dir.join("v.txt"), "a\nb\nc!\n").unwrap();
    let v2 = ReadTool
        .execute(json!({"path": "v.txt"}), &ctx)
        .await
        .unwrap()
        .metadata
        .unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(v1, v2, "a content change must move the version token");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reads_with_offset_and_limit() {
    let dir = tmp();
    let body = (1..=10)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("lines.txt"), &body).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    // offset=2 (0-indexed → start at line3), limit=3 → lines 3,4,5
    let out = ReadTool
        .execute(json!({"path": "lines.txt", "offset": 2, "limit": 3}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("line3"));
    assert!(out.content.contains("line4"));
    assert!(out.content.contains("line5"));
    assert!(!out.content.contains("line6"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file with more than `DEFAULT_MAX_LINES` lines is capped by
/// default — no `limit` needed to trigger it — and the tail carries
/// a continuation note with the next `offset` to use.
#[tokio::test]
async fn caps_large_file_by_default_line_limit() {
    let dir = tmp();
    let body = (1..=(DEFAULT_MAX_LINES + 500))
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("big.txt"), &body).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = ReadTool
        .execute(json!({"path": "big.txt"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("line1\n"));
    assert!(out.content.contains(&format!("line{DEFAULT_MAX_LINES}")));
    assert!(
        !out.content
            .contains(&format!("line{}", DEFAULT_MAX_LINES + 1)),
        "expected truncation before line {}",
        DEFAULT_MAX_LINES + 1
    );
    assert!(
        out.content.contains("line limit hit"),
        "got {:?}",
        out.content
    );
    assert!(out.content.contains(&format!("offset={DEFAULT_MAX_LINES}")));
    assert_eq!(
        out.metadata.as_ref().and_then(|m| m["truncated"].as_bool()),
        Some(true)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Many short lines that together exceed the byte budget are capped
/// even though they're well under the line-count cap.
#[tokio::test]
async fn caps_large_file_by_default_byte_limit() {
    let dir = tmp();
    // 2000 lines of 100 chars each = ~200KB, well over the 50KB
    // default byte cap but under the 2000-line cap.
    let line = "x".repeat(100);
    let body = std::iter::repeat(line.as_str())
        .take(2000)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("wide.txt"), &body).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = ReadTool
        .execute(json!({"path": "wide.txt"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.len() < body.len());
    assert!(
        out.content.contains("byte limit hit"),
        "got tail of {:?}",
        &out.content[out.content.len().saturating_sub(120)..]
    );
    assert_eq!(
        out.metadata.as_ref().and_then(|m| m["truncated"].as_bool()),
        Some(true)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A small file well under both caps is returned untouched, with no
/// continuation note appended.
#[tokio::test]
async fn small_file_is_not_truncated() {
    let dir = tmp();
    std::fs::write(dir.join("small.txt"), "a\nb\nc\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = ReadTool
        .execute(json!({"path": "small.txt"}), &ctx)
        .await
        .unwrap();
    assert!(!out.content.contains("limit hit"));
    assert_eq!(
        out.metadata.as_ref().and_then(|m| m["truncated"].as_bool()),
        Some(false)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_file_is_error() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = ReadTool.execute(json!({"path": "nope.txt"}), &ctx).await;
    assert!(r.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PNG file (magic bytes + IHDR) is detected and returned as a
/// base64 image attachment rather than being treated as text.
#[tokio::test]
async fn reads_png_as_image_attachment() {
    let dir = tmp();
    let mut png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.extend_from_slice(&[0, 0, 0, 13]); // IHDR length
    png_bytes.extend_from_slice(b"IHDR");
    png_bytes.extend_from_slice(&[0; 13]); // fake IHDR body
    std::fs::write(dir.join("pic.png"), &png_bytes).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = ReadTool
        .execute(json!({"path": "pic.png"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("image/png"), "got {:?}", out.content);
    assert_eq!(out.images.len(), 1);
    assert_eq!(out.images[0].media_type, "image/png");
    assert!(!out.images[0].data_base64.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// An image over the size cap errors out with a clear message
/// rather than blindly base64-encoding and letting Anthropic 400.
#[tokio::test]
async fn rejects_image_over_size_cap() {
    let dir = tmp();
    // JPEG magic + huge zero body.
    let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0];
    jpg.extend_from_slice(&vec![0u8; 4_000_000]);
    std::fs::write(dir.join("huge.jpg"), &jpg).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = ReadTool.execute(json!({"path": "huge.jpg"}), &ctx).await;
    assert!(r.is_err());
    let msg = format!("{:?}", r.err().unwrap());
    assert!(msg.to_lowercase().contains("image too large"), "got {msg}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.9.2 relaxed the cwd sandbox on read to match PI / Claude
/// Code, so the model can pull SKILL.md files under `~/.nanopi/`
/// even when the session's cwd is a project directory. Absolute
/// path pointing outside cwd now succeeds if the file is readable.
#[tokio::test]
async fn absolute_path_outside_cwd_is_allowed() {
    let cwd = tmp();
    let other = tmp();
    let outside = other.join("skill.md");
    std::fs::write(&outside, "---\nname: x\n---\nbody\n").unwrap();
    let ctx = ToolContext { cwd: cwd.clone() };
    let out = ReadTool
        .execute(json!({"path": outside.display().to_string()}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("body"));
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&other);
}
