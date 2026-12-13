//! Terminal summary cache (design §1.4).

use super::*;

// Summary cache (design §1.4)
// ---------------------------------------------------------------------------

/// `timeline-summary.json` payload: the summary plus the journal stamp it was
/// computed from. Local only; never uploaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryCache {
    pub v: u8,
    pub stamp: SourceStamp,
    pub summary: TimelineSummary,
}

/// Journal stamp right now (file length plus the `seq` of the last line).
pub fn stamp_of(dir: &Path) -> SourceStamp {
    let path = dir.join(FILE);
    let meta = fs::metadata(&path);
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mut stamp = SourceStamp {
        ident: meta.as_ref().map_or(0, ident_of),
        file_len: len,
        last_seq: 0,
    };
    if len == 0 {
        return stamp;
    }
    let Ok(mut file) = File::open(&path) else {
        return stamp;
    };
    let tail_start = len.saturating_sub(4096);
    if file.seek(SeekFrom::Start(tail_start)).is_err() {
        return stamp;
    }
    let mut buf = Vec::new();
    if file.take(4096).read_to_end(&mut buf).is_err() {
        return stamp;
    }
    for raw in buf.split(|b| *b == b'\n').rev() {
        if raw.is_empty() {
            continue;
        }
        if let Ok(line) = serde_json::from_slice::<TimelineLine>(raw) {
            stamp.last_seq = line.seq;
            break;
        }
    }
    stamp
}

/// Write the cache atomically, trimming detail until it fits 16 KiB.
pub fn save_summary(dir: &Path, cache: &SummaryCache) -> io::Result<()> {
    let mut cache = cache.clone();
    cache.v = VERSION;
    loop {
        let body = serde_json::to_string(&cache).map_err(io::Error::other)?;
        if body.len() <= SUMMARY_MAX {
            return crate::migration::publish(&dir.join(SUMMARY_FILE), &body, true);
        }
        let summary = &mut cache.summary;
        // Detail is dropped in this order; totals are never dropped.
        if summary.top.pop().is_some() {
            continue;
        }
        if summary.failed_tries.pop().is_some() {
            continue;
        }
        if !summary.jobs.is_empty() {
            summary.jobs.clear();
            continue;
        }
        if !summary.tools.batches.is_empty() {
            summary.tools.batches.clear();
            continue;
        }
        if summary.tools.groups.pop().is_some() {
            continue;
        }
        if summary.unknown.pop().is_some() {
            continue;
        }
        // Still too large: a summary this big is not written at all and the
        // reader recomputes from the journal.
        return Ok(());
    }
}

/// Read the cache; `None` when missing, unreadable or from another schema.
pub fn load_summary(dir: &Path) -> Option<SummaryCache> {
    let path = dir.join(SUMMARY_FILE);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > (SUMMARY_MAX as u64) * 2 {
        return None;
    }
    let body = fs::read(&path).ok()?;
    let cache = serde_json::from_slice::<SummaryCache>(&body).ok()?;
    (cache.v == VERSION).then_some(cache)
}

/// Summary for an archive directory: the cache when its stamp still matches
/// the journal, otherwise a recomputation from `timeline.jsonl` (which also
/// refreshes the cache). Falls back to [`legacy_summary`] for old archives.
pub fn summary(dir: &Path) -> Option<TimelineSummary> {
    let stamp = stamp_of(dir);
    if let Some(cache) = load_summary(dir) {
        if cache.stamp == stamp {
            return Some(cache.summary);
        }
    }
    let poll = TimelineReader::read_all(dir);
    if poll.lines.is_empty() {
        return legacy_summary(dir).or_else(|| {
            let mut empty = TimelineSummary {
                v: VERSION,
                data_quality: DataQuality::Partial,
                ..Default::default()
            };
            empty.unknown.push(UnknownMs {
                reason: UnknownReason::NoData,
                ms: 0,
            });
            Some(empty)
        });
    }
    let summary = aggregate(&poll.lines);
    let cache = SummaryCache {
        v: VERSION,
        stamp,
        summary: summary.clone(),
    };
    let _ = save_summary(dir, &cache);
    Some(summary)
}

/// Old archive: only `worker-timings.json` / `worktree-timings.json` exist.
/// Each total keeps its original meaning and no total is invented.
pub fn legacy_summary(dir: &Path) -> Option<TimelineSummary> {
    let timings = crate::agent::brief::LifecycleTimings::load(dir);
    if timings.is_empty() {
        return None;
    }
    Some(TimelineSummary {
        v: VERSION,
        data_quality: DataQuality::Legacy,
        legacy: Some(LegacyTotals {
            queue_ms: timings.queue_ms,
            execution_ms: timings.execution_ms,
            merge_ms: timings.merge_ms,
            premerge_verify_ms: timings.premerge_verify_ms,
            postbatch_verify_ms: timings.postbatch_verify_ms,
        }),
        ..TimelineSummary::default()
    })
}
