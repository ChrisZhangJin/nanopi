//! Best-effort, append-only compaction measurements (ISSUE #3).
//! One pass record per outcome, and at most one continuation record linked
//! by an opaque pass ID. A continuation measures the next user turn that
//! actually invokes an ordinary provider, including its tool rounds.

use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::agent::{context::Context, loop_::Provider};
use crate::event::{AgentEvent, Usage};
use crate::session::SessionEntry;
use tokio::sync::mpsc;

const DISPLAY_LIMIT: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompactionMetrics {
    pub id: String,
    pub trigger: String,
    pub timestamp: String,
    pub model: String,
    pub outcome: Outcome,
    pub reason: String,
    pub over_window: bool,
    pub compact_elapsed_ms: u64,
    pub summary: Option<SummaryMetrics>,
    pub checkpoint_complete: Option<bool>,
    pub replaced_raw_messages: Option<usize>,
    pub retention: Option<ConstraintRetention>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Committed,
    Skipped,
    Failed,
}

impl CompactionMetrics {
    pub fn new(trigger: &str, model: &str) -> Self {
        Self {
            id: crate::util::uuid::v7().to_string(),
            trigger: match trigger {
                "manual" | "threshold" | "resume" | "model-switch" | "idle" | "quit" => trigger,
                _ => "other",
            }
            .into(),
            model: model.into(),
            timestamp: crate::util::time::now_iso8601(),
            outcome: Outcome::Skipped,
            reason: String::new(),
            over_window: false,
            compact_elapsed_ms: 0,
            summary: None,
            checkpoint_complete: None,
            replaced_raw_messages: None,
            retention: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SummaryMetrics {
    pub model: String,
    pub provider_family: String,
    pub same_prefix_path: bool,
    pub summarize_elapsed_ms: u64,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ContinuationMetrics {
    pub model: String,
    pub elapsed_ms: u64,
    pub rounds: Vec<RoundMetrics>,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingContinuation {
    pub id: String,
    pub committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoundMetrics {
    pub prompt_chars: usize,
    pub elapsed_ms: u64,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConstraintRetention {
    pub exact: usize,
    pub explicit: usize,
}

/// Conservative, auditable subset: distinct, explicitly labelled lines in
/// the raw user messages that the checkpoint replaces. Match whole lines
/// verbatim (apart from Markdown bullet/number prefixes) in the unpinned
/// summary. This is not a semantic measure of all conversation constraints.
pub(crate) fn constraint_retention(
    entries: &[(u64, SessionEntry)],
    cut: u64,
    summary: &str,
) -> Option<ConstraintRetention> {
    fn item(line: &str) -> &str {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            return rest.trim();
        }
        line.split_once(". ")
            .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .map_or(line, |(_, rest)| rest.trim())
    }

    let mut explicit = BTreeSet::new();
    for (_, entry) in entries.iter().take_while(|(line, _)| *line < cut) {
        if let SessionEntry::Message { role, content, .. } = entry {
            if role == "user" {
                explicit.extend(content.lines().map(item).filter(|line| {
                    line.split_once(':').is_some_and(|(label, value)| {
                        !value.trim().is_empty()
                            && ["constraint", "requirement", "rejected", "open question"]
                                .iter()
                                .any(|tag| label.trim().eq_ignore_ascii_case(tag))
                    })
                }));
            }
        }
    }
    if explicit.is_empty() {
        return None;
    }
    let retained: BTreeSet<_> = summary.lines().map(item).collect();
    Some(ConstraintRetention {
        exact: explicit.intersection(&retained).count(),
        explicit: explicit.len(),
    })
}

pub(crate) fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

/// Adapters without token counters can return a default Usage. There is no
/// distinction between an unreported total and a reported all-zero total.
pub(crate) fn observed_usage(usage: &Usage) -> Option<Usage> {
    (usage.input_tokens != 0
        || usage.output_tokens != 0
        || usage.cache_read_tokens != 0
        || usage.cache_write_tokens != 0
        || usage.cache_sample.is_some())
    .then(|| usage.clone())
}

/// Observe the actual underlying call, including billable but unusable
/// summaries. An explicit prefix decline sent nothing and is not measured.
pub(crate) async fn summarize_append(
    metric: &mut Option<SummaryMetrics>,
    provider: &dyn Provider,
    model: &str,
    base: &Context,
    instruction: &str,
    tx: mpsc::Sender<AgentEvent>,
) -> Result<Option<Usage>, String> {
    let started = Instant::now();
    let result = provider.stream_prefix_append(base, instruction, tx).await;
    if !matches!(result, Ok(None)) {
        *metric = Some(SummaryMetrics {
            model: model.into(),
            provider_family: provider.id().into(),
            same_prefix_path: true,
            summarize_elapsed_ms: elapsed_ms(started),
            usage: result
                .as_ref()
                .ok()
                .and_then(|u| u.as_ref())
                .and_then(observed_usage),
        });
    }
    result
}

pub(crate) async fn summarize_independent(
    metric: &mut Option<SummaryMetrics>,
    provider: &dyn Provider,
    model: &str,
    context: &Context,
    tx: mpsc::Sender<AgentEvent>,
) -> Result<Usage, String> {
    let started = Instant::now();
    let result = provider.stream_turn(context, tx).await;
    *metric = Some(SummaryMetrics {
        model: model.into(),
        provider_family: provider.id().into(),
        same_prefix_path: false,
        summarize_elapsed_ms: elapsed_ms(started),
        usage: result.as_ref().ok().and_then(observed_usage),
    });
    result
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Record {
    Pass(CompactionMetrics),
    Continuation {
        id: String,
        metrics: ContinuationMetrics,
    },
}

pub(crate) fn metrics_path(home: &Path) -> PathBuf {
    home.join("compaction_metrics.jsonl")
}

fn append(path: &Path, record: &Record) -> std::io::Result<()> {
    // Leading newline isolates a possible partial record from a crashed writer.
    let mut bytes = vec![b'\n'];
    serde_json::to_writer(&mut bytes, record)?;
    bytes.push(b'\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(&bytes)
}

pub(crate) fn record_pass(path: Option<&Path>, row: CompactionMetrics) {
    if let Some(path) = path {
        let _ = append(path, &Record::Pass(row));
    }
}

pub(crate) fn record_continuation(path: Option<&Path>, id: String, metrics: ContinuationMetrics) {
    if let Some(path) = path {
        let _ = append(path, &Record::Continuation { id, metrics });
    }
}

pub(crate) fn read_rows(
    home: &Path,
    filter: Option<&str>,
) -> VecDeque<(CompactionMetrics, Option<ContinuationMetrics>)> {
    let mut rows = VecDeque::new();
    let Ok(file) = File::open(metrics_path(home)) else {
        return rows;
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        match serde_json::from_str::<Record>(&line) {
            Ok(Record::Pass(row)) if filter.is_none_or(|f| row.model.contains(f)) => {
                if rows.len() == DISPLAY_LIMIT {
                    rows.pop_front();
                }
                rows.push_back((row, None));
            }
            Ok(Record::Continuation { id, metrics }) => {
                if let Some((_, continuation)) = rows.iter_mut().rev().find(|(row, _)| row.id == id)
                {
                    *continuation = Some(metrics);
                }
            }
            _ => {}
        }
    }
    rows
}
