//! Built-in local Markdown preview. Shares the chat renderer and never
//! sends the document to a model or requires a WASM/browser plugin.

use std::io::Read;
use std::path::Path;

#[cfg(test)]
use ratatui::text::Line;

const MAX_BYTES: u64 = 1024 * 1024;

#[cfg(test)]
fn load(path: &Path) -> Result<Vec<Line<'static>>, String> {
    load_source(path).map(|text| render(&text))
}

pub(crate) fn load_source(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_BYTES {
        return Err("Markdown preview is limited to 1 MiB".into());
    }
    let mut bytes = Vec::new();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Markdown preview is limited to 1 MiB".into());
    }
    let text =
        String::from_utf8(bytes).map_err(|_| "Markdown preview requires UTF-8 text".to_string())?;
    Ok(text)
}

#[cfg(test)]
fn render(text: &str) -> Vec<Line<'static>> {
    crate::render::markdown::render_document(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    #[test]
    fn preview_uses_markdown_styles_and_keeps_fences_local() {
        let lines = render("\u{feff}# 标题\r\n**重点**\n```rust\n**literal**\n```\n普通文字\n");
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        let find = |text: &str| lines.iter().find(|line| line.to_string() == text).unwrap();
        assert!(find("重点").spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(find("**literal**").spans[0].style.bg.is_some());
        assert!(find("普通文字").spans[0].style.bg.is_none());
        render("```\nunclosed");
        assert!(render("plain")[0].spans[0].style.bg.is_none());
    }

    #[test]
    fn preview_rejects_missing_nontext_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.md");
        assert!(load(&path).is_err());
        assert!(load(dir.path()).is_err());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(load(&path).unwrap_err().contains("UTF-8"));
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        assert!(load(&path).unwrap_err().contains("1 MiB"));
        std::fs::write(&path, "# 本地文件").unwrap();
        assert_eq!(load(&path).unwrap()[0].spans[0].content, "本地文件");
    }

    #[test]
    fn preview_strips_terminal_controls_and_expands_tabs() {
        let lines = render("a\u{1b}[31m\u{7}\tb");
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "a[31m    b");
    }
}
