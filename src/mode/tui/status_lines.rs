use super::*;

/// Small status blocks for slash-command scrollback. Align short values,
/// but give long paths, IDs and diagnostics a full row (no truncation).
/// `insert_line` supplies the same grapheme-aware wrapping as chat.
pub(super) struct StatusBlock {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) width: usize,
    pub(super) label_width: usize,
    pub(super) field_indent: usize,
}

pub(super) const STATUS_DIM: Style = Style::new().fg(Color::DarkGray);

impl StatusBlock {
    pub(super) fn new(title: &'static str, width: usize, label_width: usize) -> Self {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        Self {
            lines: vec![Line::from(vec![
                Span::styled("◆ ", bold.fg(Color::Magenta)),
                Span::styled(title, bold),
            ])],
            ..Self::indented(width, label_width, 2)
        }
    }

    pub(super) fn indented(width: usize, label_width: usize, field_indent: usize) -> Self {
        Self {
            lines: Vec::new(),
            width,
            label_width,
            field_indent,
        }
    }

    pub(super) fn field(&mut self, label: &'static str, value: impl AsRef<str>) {
        self.field_styled(label, value.as_ref(), Style::default());
    }

    pub(super) fn muted(&mut self, label: &'static str, value: &str) {
        self.field_styled(label, value, STATUS_DIM);
    }

    pub(super) fn field_styled(&mut self, label: &'static str, value: &str, style: Style) {
        let value = agents_strip::sanitize(value);
        let label_width = self.label_width.max(label.len());
        let inline =
            label_width + self.field_indent + 2 + agents_strip::display_width(&value) <= self.width;
        let mut spans = vec![
            self.indent(self.field_indent),
            Span::styled(format!("{label}:"), Style::new().fg(Color::Magenta)),
        ];
        if inline {
            spans.push(Span::raw(" ".repeat(label_width - label.len() + 1)));
            spans.push(Span::styled(value, style));
            self.lines.push(Line::from(spans));
        } else {
            self.lines.push(Line::from(spans));
            self.row(self.field_indent + 2, &value, style);
        }
    }

    pub(super) fn group(&mut self, title: &'static str) {
        self.lines.push(Line::from(vec![
            self.indent(2),
            Span::styled(title, Style::new().fg(Color::Magenta)),
        ]));
    }

    // Drop padding rather than splitting a value that fits on its own.
    pub(super) fn row(&mut self, indent: usize, text: &str, style: Style) {
        let text = agents_strip::sanitize(text);
        let text_width = agents_strip::display_width(&text);
        let indent = if text_width <= self.width {
            indent.min(self.width - text_width)
        } else {
            indent.min(self.width.saturating_sub(16))
        };
        self.lines.push(Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(text, style),
        ]));
    }

    pub(super) fn indent(&self, columns: usize) -> Span<'static> {
        Span::raw(" ".repeat(columns.min(self.width.saturating_sub(12))))
    }
}

pub(super) fn status_width(term: &Term) -> usize {
    usize::from(term.size().map(|r| r.width).unwrap_or(80).max(1))
}

pub(super) fn print_status(term: &mut Term, lines: Vec<Line<'static>>) -> Result<()> {
    for line in lines {
        insert_line(term, line)?;
    }
    Ok(())
}

pub(super) fn sessions_status_lines(
    summary: &crate::session_gc::SessionSummary,
    rows: Vec<String>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Sessions", width, 9);
    block.field(
        "Stored",
        format!(
            "{} · {}",
            summary.count,
            crate::archive::format_bytes(summary.total_bytes)
        ),
    );
    block.field("Protected", summary.protected.to_string());
    block.muted(
        "Policy",
        &format!("keep {}, cap {}", summary.keep, summary.cap),
    );
    if rows.is_empty() {
        block.row(2, "No sessions on this machine yet.", STATUS_DIM);
    } else {
        block.group("Session list");
        for row in rows {
            block.row(4, &row, Style::default());
        }
    }
    block.lines
}

pub(super) fn memory_status_lines(
    status: &crate::memory::MemoryStatus,
    width: usize,
) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Memory", width, 11);
    block.field(
        "Entries",
        format!(
            "{} active · {} archived · {} in trash",
            status.active, status.archived, status.trash
        ),
    );
    block.field(
        "Disclosure",
        if status.full_disclosure {
            "full for this endpoint"
        } else {
            "general for this endpoint"
        },
    );
    block.field(
        "Daily notes",
        format!("{} waiting for /dream", status.pending_notes),
    );
    block.muted("Store", &status.root.to_string_lossy());
    if status.recent.is_empty() {
        block.row(
            2,
            "No library entries yet — ask nanopi to remember something, or run /dream.",
            STATUS_DIM,
        );
    } else {
        block.group(if status.active > status.recent.len() {
            "Recent entries (latest 30)"
        } else {
            "Recent entries"
        });
        for row in &status.recent {
            block.row(4, row, Style::default());
        }
    }
    block.lines
}

/// `/usage`'s main-model section: every account/model the main agent used
/// this run, repeated segments summed. Cache hit is hits over the input of
/// reporting calls, so it is never an average of per-segment percentages.
pub(super) fn main_usage_status_lines(
    endpoints: &[crate::event::EndpointUsage],
    width: usize,
) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Main model usage", width, 10);
    let used: Vec<_> = endpoints
        .iter()
        .filter(|e| {
            e.usage.input_tokens > 0 || e.usage.output_tokens > 0 || e.usage.cache_sample.is_some()
        })
        .collect();
    if used.is_empty() {
        block.row(2, "No main-model usage recorded for this run.", STATUS_DIM);
        return block.lines;
    }
    block.group("By account and model");
    for e in used {
        let u = &e.usage;
        let label =
            agents_strip::sanitize(&crate::worker_routing::model_label(&e.account, &e.model));
        block.row(4, &label, Style::new().add_modifier(Modifier::BOLD));
        let cache = crate::render::status_line::cache_hit_percent(u).map_or_else(
            || "cache hit n/a".to_string(),
            |pct| format!("cache hit {pct:.1}%"),
        );
        block.row(
            6,
            &format!(
                "input {} · output {} · cache read {} · cache write {} · {cache}",
                u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens,
            ),
            STATUS_DIM,
        );
    }
    block.lines
}

/// `/usage`'s balance section: one row per account with a balance status
/// (cache / `stats.db` only; a refresh runs in the background).
pub(super) fn balance_status_lines(home: &std::path::Path, width: usize) -> Vec<Line<'static>> {
    use crate::provider::balance;
    let Ok(store) = crate::account::AccountStore::load_in(home) else {
        return Vec::new();
    };
    let rows: Vec<_> = store
        .accounts()
        .keys()
        .filter_map(|id| balance::status_for(home, id))
        .collect();
    let mut block = StatusBlock::new("Balance", width, 10);
    if rows.is_empty() {
        block.row(
            2,
            "No account balance known yet (fetching in the background where supported).",
            STATUS_DIM,
        );
        return block.lines;
    }
    for s in rows {
        let (text, colour) = balance::balance_label(&s, s.stale);
        block.row(
            4,
            &format!("{}  {text}", s.account),
            Style::new().fg(colour),
        );
    }
    block.lines
}

pub(super) fn worker_usage_status_lines(
    usage: Option<&crate::agent_registry::WorkerUsage>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Worker usage", width, 10);
    let Some(usage) = usage else {
        block.row(2, "No worker usage recorded for this run.", STATUS_DIM);
        return block.lines;
    };
    block.field("Total", format!("{} tokens", usage.total));
    block.field(
        "Run budget",
        usage
            .run_remaining
            .map_or_else(|| "unlimited".into(), |n| format!("{n} tokens remaining")),
    );
    block.row(
        2,
        "Total counts input (including cache) and output.",
        STATUS_DIM,
    );
    let describe = |row: &crate::agent_registry::WorkerTokens| {
        format!(
            "input {} · output {} · cache read {} · cache write {}",
            row.input, row.output, row.cache_read, row.cache_write,
        )
    };
    if usage.accounts.is_empty() {
        block.row(2, "No worker usage recorded for this run.", STATUS_DIM);
    } else {
        block.group("By account and model");
        for account in &usage.accounts {
            block.row(
                4,
                &account.account,
                Style::new().add_modifier(Modifier::BOLD),
            );
            block.row(6, &describe(&account.total), STATUS_DIM);
            for (model, tokens) in &account.models {
                block.row(6, model, Style::default());
                block.row(8, &describe(tokens), STATUS_DIM);
            }
        }
    }
    if !usage.model_remaining.is_empty() {
        block.group("Model budgets");
        for (id, n) in &usage.model_remaining {
            block.row(4, id, Style::default());
            block.row(6, &format!("{n} tokens remaining"), STATUS_DIM);
        }
    }
    block.lines
}

pub(super) fn orchestrator_mode(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

pub(super) fn orchestrator_status_lines(enabled: bool, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Orchestrator", width, 4);
    block.field("Mode", orchestrator_mode(enabled));
    block.row(
        2,
        "/orchestrator on|off toggles it · /profile use|show for profiles and routing",
        STATUS_DIM,
    );
    block.lines
}

pub(super) fn orchestrator_toggle_lines(enabled: bool, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Orchestrator", width, 4);
    block.field("Mode", orchestrator_mode(enabled));
    block.row(2, "Takes effect from the next turn.", STATUS_DIM);
    block.lines
}
