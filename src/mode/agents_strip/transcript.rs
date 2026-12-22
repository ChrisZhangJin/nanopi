use super::*;

/// Body text after the front-matter block: the first non-blank line.
pub(super) fn body_first_line(brief: &str) -> Option<String> {
    let mut lines = brief.lines();
    let first = lines.next()?;
    if first.trim_end() != "---" {
        // No front matter block; treat whole content as body.
        return brief
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(String::from);
    }
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            break;
        }
    }
    for line in lines {
        let t = line.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

/// The complete lines in the last [`TRANSCRIPT_TAIL_BYTES`] of `path`
/// (T-05-02: never reads more than the capped tail), plus whether the file
/// was longer than that window. A missing or unreadable file yields no
/// lines. The first line is dropped when the window starts mid-file (it is
/// a fragment) and a final line without its newline is dropped (it may be
/// half-written); invalid UTF-8 (a window that split a multi-byte char, a
/// garbled file) is replaced rather than discarding everything.
pub(crate) fn read_tail_lines(path: &std::path::Path) -> (Vec<String>, bool) {
    let (lines, cut) = tail_with_offsets(path);
    (lines.into_iter().map(|(_, text)| text).collect(), cut)
}

pub(super) fn tail_with_offsets(path: &std::path::Path) -> (Vec<(u64, String)>, bool) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (Vec::new(), false);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (Vec::new(), false);
    };
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), false);
    }
    let mut bytes = Vec::new();
    if file
        .take(TRANSCRIPT_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
        && bytes.is_empty()
    {
        return (Vec::new(), false);
    }
    let mut offset = start;
    let lines = bytes
        .split_inclusive(|b| *b == b'\n')
        .enumerate()
        .filter_map(|(i, line)| {
            let pos = offset;
            offset += line.len() as u64;
            if (i == 0 && start > 0) || !line.ends_with(b"\n") {
                return None;
            }
            let text = String::from_utf8_lossy(line);
            let text = text.trim();
            (!text.is_empty()).then(|| (pos, text.to_owned()))
        })
        .collect();
    (lines, start > 0)
}

/// Most bytes [`count_tool_calls`] reads per refresh; a backlog (an agent
/// first seen mid-run) is caught up over a few refreshes.
pub(super) const CALL_SCAN_CHUNK: u64 = 1024 * 1024;

/// Count `tool_call` lines in the complete lines appended after byte
/// `from`; returns the count and the offset just past the last complete
/// line scanned (a half-written last line is left for the next scan).
pub(super) fn count_tool_calls(path: &std::path::Path, from: u64) -> (usize, u64) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (0, from);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (0, from);
    };
    if len <= from || file.seek(SeekFrom::Start(from)).is_err() {
        return (0, from);
    }
    let mut bytes = Vec::new();
    if file.take(CALL_SCAN_CHUNK).read_to_end(&mut bytes).is_err() {
        return (0, from);
    }
    let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
        // One line longer than the chunk: skip it rather than stall.
        return (
            0,
            if bytes.len() as u64 >= CALL_SCAN_CHUNK {
                from + bytes.len() as u64
            } else {
                from
            },
        );
    };
    let calls = bytes[..end]
        .split(|b| *b == b'\n')
        .filter(|line| line.windows(18).any(|w| w == b"\"type\":\"tool_call\""))
        .count();
    (calls, from + end as u64 + 1)
}

/// The `cwd` of the transcript `session` line starting at byte `at`.
/// The worker's working directory from its transcript `session` line, for
/// the watchdog baseline's repo scope (design §3.2). `None` when absent.
pub(crate) fn worker_cwd(path: &std::path::Path) -> Option<String> {
    session_cwd(path, 0)
}

pub(super) fn session_cwd(path: &std::path::Path, at: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes).ok()?;
    let line = bytes.split(|b| *b == b'\n').next()?;
    let v: serde_json::Value = serde_json::from_slice(line).ok()?;
    (v["type"] == "session")
        .then(|| v["cwd"].as_str().map(display_safe))
        .flatten()
        .filter(|c| !c.is_empty())
}

#[derive(Debug, Clone)]
pub(super) struct PendingTool {
    pub(super) label: String,
    pub(super) started: Option<Instant>,
}

/// The run's live phase, derived from the newest meaningful transcript
/// entry of the current attempt.
#[derive(Debug, Clone, Default)]
pub(super) enum Phase {
    /// A tool call is in flight.
    InFlight(PendingTool),
    /// Nothing pending; the newest entry is a tool result, so the model is
    /// thinking about its next step. `label` summarizes the finished call.
    AfterResult { label: String, at: Option<Instant> },
    /// The newest entry is an assistant message.
    Replying,
    /// No live entries yet.
    #[default]
    Starting,
}

pub(super) fn arg_str<'a>(args: Option<&'a serde_json::Value>, key: &str) -> Option<&'a str> {
    args?.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

/// `path` relative to `cwd` when it lies under it.
pub(super) fn relative_path(path: &str, cwd: Option<&str>) -> String {
    if let Some(cwd) = cwd
        .map(|c| c.trim_end_matches('/'))
        .filter(|c| !c.is_empty())
    {
        if path == cwd {
            return ".".into();
        }
        if let Some(rest) = path.strip_prefix(cwd).and_then(|r| r.strip_prefix('/')) {
            if !rest.is_empty() {
                return rest.to_owned();
            }
        }
    }
    path.to_owned()
}

/// Upper bound on the label length kept in memory; callers clip to width.
pub(super) const SUMMARY_MAX_WIDTH: usize = 200;

/// One helper for both live status and scrollback history: the tool and
/// its most useful argument, sanitized and redacted.
pub(super) fn tool_summary(
    tool: &str,
    args: Option<&serde_json::Value>,
    cwd: Option<&str>,
) -> String {
    let safe = |s: &str| redact(&display_safe(s));
    let name = truncate_to_width(&display_safe(tool), 40);
    let name = if name.is_empty() {
        "tool".to_owned()
    } else {
        name
    };
    let path = |key: &str| arg_str(args, key).map(|p| safe(&relative_path(&display_safe(p), cwd)));
    let text = match tool {
        "bash" => match arg_str(args, "command")
            .map(command_summary)
            .filter(|c| !c.is_empty())
        {
            Some(cmd) => format!("$ {cmd}"),
            None => "bash".to_owned(),
        },
        "read" | "edit" | "write" | "ls" => match path("path") {
            Some(p) => format!("{name} {p}"),
            None => name,
        },
        "grep" | "find" => {
            let mut s = name;
            if let Some(pattern) = arg_str(args, "pattern").map(safe) {
                s.push_str(&format!(" {pattern}"));
            }
            if let Some(p) = path("path").filter(|p| p != ".") {
                s.push_str(&format!(" in {p}"));
            }
            s
        }
        _ => match ["description", "label"]
            .iter()
            .find_map(|k| arg_str(args, k))
            .map(safe)
        {
            Some(d) => format!("{name} · {d}"),
            None => name,
        },
    };
    clip_ellipsis(&text, SUMMARY_MAX_WIDTH)
}

/// Read at most the last [`TRANSCRIPT_TAIL_BYTES`] of `path` and return the
/// last [`ACTIVITY_LINES`] formatted `tool_call` entries. Malformed or
/// partial trailing lines are ignored; a missing file yields no activity.
/// Also returns the last [`ACTIVITY_LINES`] completed calls (a `tool_call`
/// paired by id with its `tool_result`), oldest first, with `ok = false`
/// when the result has `is_error: true`.
pub(super) type Recent = Vec<(String, bool)>;
pub(super) fn tail_activity(
    path: &std::path::Path,
    attempt: Option<u64>,
    cwd: Option<&str>,
    now: Instant,
) -> (Vec<String>, Recent, Phase) {
    let (lines, _) = tail_with_offsets(path);
    let wall_now = chrono::Utc::now();
    let stamp_of = |v: &serde_json::Value| {
        v["timestamp"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .and_then(|stamp| wall_now.signed_duration_since(stamp).to_std().ok())
            .and_then(|age| now.checked_sub(age))
    };
    let mut pending = Vec::<(String, PendingTool)>::new();
    // Every live call seen so far (id → summary), to label a later result.
    let mut calls = Vec::<(String, String)>::new();
    let mut last = Phase::Starting;
    let mut out = Vec::new();
    // Every call seen (id → summary), live or not, for the completed trail.
    let mut seen = Vec::<(String, String)>::new();
    let mut done: Recent = Vec::new();
    for (pos, line) in lines {
        let live = attempt.is_some_and(|start| pos >= start);
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            if live {
                pending.clear();
            }
            continue;
        };
        let typ = v["type"].as_str();
        if typ == Some("tool_result") {
            let found = v["tool_call_id"]
                .as_str()
                .and_then(|id| seen.iter().rposition(|(c, _)| c == id));
            if let Some(i) = found {
                let (_, label) = seen.remove(i);
                done.push((label, v["is_error"].as_bool() != Some(true)));
                if done.len() > ACTIVITY_LINES {
                    done.remove(0);
                }
            }
        }
        if live && typ == Some("tool_result") {
            let id = v["tool_call_id"].as_str();
            if let Some(id) = id {
                pending.retain(|(p, _)| *p != id);
            }
            let label = id
                .and_then(|id| calls.iter().rev().find(|(c, _)| c == id))
                .map(|(_, l)| l.clone())
                .or_else(|| v["tool_name"].as_str().map(|n| tool_summary(n, None, cwd)))
                .unwrap_or_else(|| "tool".to_string());
            last = Phase::AfterResult {
                label,
                at: stamp_of(&v),
            };
        }
        if live && matches!(typ, Some("message" | "session" | "compaction")) {
            pending.clear();
            match typ {
                Some("message") => {
                    let role = v["role"].as_str().or_else(|| v["message"]["role"].as_str());
                    if role != Some("user") {
                        last = Phase::Replying;
                    }
                }
                Some("session") => last = Phase::Starting,
                _ => {}
            }
        }
        if typ != Some("tool_call") {
            continue;
        }
        let tool_name = v["tool_name"].as_str().unwrap_or("tool");
        let summary = tool_summary(tool_name, v.get("arguments"), cwd);
        if let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) {
            seen.retain(|(c, _)| c != id);
            seen.push((id.to_owned(), summary.clone()));
            if seen.len() > 256 {
                seen.remove(0);
            }
        }
        if live {
            if let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) {
                let started = stamp_of(&v);
                pending.retain(|(p, _)| *p != id);
                pending.push((
                    id.to_owned(),
                    PendingTool {
                        label: summary.clone(),
                        started,
                    },
                ));
                calls.push((id.to_owned(), summary.clone()));
                if calls.len() > 256 {
                    calls.remove(0);
                }
            }
        }
        out.push(summary);
    }

    let n = out.len();
    if n > ACTIVITY_LINES {
        out = out.split_off(n - ACTIVITY_LINES);
    }
    let phase = match pending.pop() {
        Some((_, tool)) => Phase::InFlight(tool),
        None => last,
    };
    (out, done, phase)
}
