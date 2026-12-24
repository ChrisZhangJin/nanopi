use super::*;

/// Deterministic synthetic ids.
fn id(n: u8) -> Id {
    let mut bytes = [0u8; 16];
    bytes[0] = n;
    bytes[15] = n;
    Id(bytes)
}

/// Wait (bounded) until the writer thread wrote everything it accepted.
/// A single `flush` has a one-second ack budget, which a loaded test
/// machine can miss even though the lines are written a moment later.
fn drain_bounded(writer: &TimelineWriter) -> bool {
    for _ in 0..50 {
        if writer.flush() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Wait until the writer thread has written everything it accepted.
fn drain(writer: &TimelineWriter) {
    for _ in 0..500 {
        if writer.flush() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("writer did not drain");
}

fn write_journal(dir: &Path, lines: &[TimelineLine]) {
    let body: String = lines
        .iter()
        .map(|line| serde_json::to_string(line).expect("serialisable") + "\n")
        .collect();
    fs::write(dir.join(FILE), body).expect("journal written");
}

/// One `tool` span (begin + end) with a batch and call ordinal.
fn tool_span(
    proc: Id,
    seq: &mut u64,
    span_id: u32,
    batch: Option<u32>,
    call: Option<u32>,
    start: u64,
    end: u64,
    out: &mut Vec<TimelineLine>,
) {
    let ids = Ids {
        batch,
        call,
        ..Ids::default()
    };
    out.push(
        TimelineLine::new(Kind::Begin, proc, *seq, start)
            .span(span_id, Phase::Tool)
            .tool(ToolKind::Bash)
            .ids(ids),
    );
    *seq += 1;
    out.push(
        TimelineLine::new(Kind::End, proc, *seq, end)
            .span(span_id, Phase::Tool)
            .tool(ToolKind::Bash)
            .ids(ids)
            .outcome(Outcome::Ok)
            .from_mono(start),
    );
    *seq += 1;
}

// ---- T1: parallel batches -------------------------------------------

#[test]
fn t1_parallel_batch_wall_cumulative_and_critical_path() {
    let proc = id(1);
    let mut seq = 0;
    let mut lines = Vec::new();
    for (span_id, start, end) in [
        (0u32, 0u64, 10_000u64),
        (1, 2_000, 30_000),
        (2, 5_000, 12_000),
    ] {
        tool_span(
            proc,
            &mut seq,
            span_id,
            Some(1),
            Some(span_id + 1),
            start,
            end,
            &mut lines,
        );
    }
    let summary = aggregate(&lines);
    assert_eq!(summary.elapsed_ms, 30_000);
    assert_eq!(summary.wall.tool_ms, 30_000, "wall counts the overlap once");
    assert_eq!(summary.tools.cumulative_ms, 45_000);
    assert_eq!(summary.tools.overlap_ms, 15_000);
    assert_eq!(summary.unknown_ms, 0);
    assert_eq!(summary.tools.batches.len(), 1);
    let batch = &summary.tools.batches[0];
    assert_eq!(batch.spans, 3);
    assert_eq!(batch.wall_ms, 30_000);
    assert_eq!(batch.cumulative_ms, 45_000);
    assert_eq!(
        batch.critical_id,
        Some(1),
        "the tool that ends last is the critical path"
    );
    assert_eq!(batch.critical_ms, 28_000);
    assert!(summary.reconciled(), "{summary:?}");
}

// ---- T4: failed try, retry wait, then success -----------------------

#[test]
fn t4_failed_try_and_retry_wait_are_separate_from_the_successful_try() {
    let proc = id(1);
    let mut lines = Vec::new();
    let mut seq = 0u64;
    let request = Ids {
        req: Some(9),
        ..Ids::default()
    };
    let first = Ids {
        req: Some(9),
        try_: Some(0),
        ..Ids::default()
    };
    let second = Ids {
        req: Some(9),
        try_: Some(1),
        ..Ids::default()
    };
    lines.push(
        TimelineLine::new(Kind::Begin, proc, seq, 0)
            .span(0, Phase::Request)
            .ids(request),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::Begin, proc, seq, 0)
            .span(1, Phase::Headers)
            .ids(first),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::End, proc, seq, 60_000)
            .span(1, Phase::Headers)
            .ids(first)
            .outcome(Outcome::Timeout)
            .fields(Fields::failure(None, Some(Cause::NoHeaders)))
            .from_mono(0),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::Begin, proc, seq, 60_000)
            .span(2, Phase::RetryWait)
            .ids(first)
            .fields(Fields::wait(30_000)),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::End, proc, seq, 90_000)
            .span(2, Phase::RetryWait)
            .ids(first)
            .outcome(Outcome::Ok)
            .fields(Fields::wait(30_000))
            .from_mono(60_000),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::Begin, proc, seq, 90_000)
            .span(3, Phase::Headers)
            .ids(second),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::End, proc, seq, 95_000)
            .span(3, Phase::Headers)
            .ids(second)
            .outcome(Outcome::Ok)
            .from_mono(90_000),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::Begin, proc, seq, 95_000)
            .span(4, Phase::Body)
            .ids(second),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::End, proc, seq, 105_000)
            .span(4, Phase::Body)
            .ids(second)
            .outcome(Outcome::Ok)
            .fields(Fields {
                bytes: Some(48 * 1024),
                ..Fields::default()
            })
            .from_mono(95_000),
    );
    seq += 1;
    lines.push(
        TimelineLine::new(Kind::End, proc, seq, 105_000)
            .span(0, Phase::Request)
            .ids(request)
            .outcome(Outcome::Ok),
    );

    let summary = aggregate(&lines);
    assert_eq!(summary.elapsed_ms, 105_000);
    assert_eq!(
        summary.wall.headers_ms, 65_000,
        "both tries take header time"
    );
    assert_eq!(summary.wall.retry_wait_ms, 30_000);
    assert_eq!(summary.wall.body_ms, 10_000);
    assert_eq!(summary.requests.headers_failed_ms, 60_000);
    assert_eq!(summary.requests.headers_ok_ms, 5_000);
    assert_eq!(summary.counts.retries, 1);
    assert_eq!(summary.failed_tries.len(), 1);
    let failed = &summary.failed_tries[0];
    assert_eq!((failed.req, failed.try_), (9, 0));
    assert_eq!(failed.headers_ms, 60_000);
    assert_eq!(failed.wait_ms, 30_000);
    assert_eq!(failed.cause, Some(Cause::NoHeaders));
    assert!(summary.reconciled(), "{summary:?}");
}

// ---- T5: unclosed retry wait in an old process ----------------------

#[test]
fn t5_unclosed_span_stops_at_proc_exit_and_the_next_process_is_accounted() {
    let supervisor = id(9);
    let a = id(1);
    let b = id(2);
    let dispatch = id(7);
    let mut lines = Vec::new();
    lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .dispatch(dispatch)
            .target(a),
    );
    lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
    lines.push(
        TimelineLine::new(Kind::Begin, a, 3, 1_000)
            .span(0, Phase::RetryWait)
            .ids(Ids {
                req: Some(4),
                try_: Some(0),
                ..Ids::default()
            })
            .fields(Fields::failure(Some(429), None)),
    );
    lines.push(
        TimelineLine::new(Kind::ProcExit, supervisor, 4, 2_000)
            .dispatch(dispatch)
            .target(a)
            .outcome(Outcome::Interrupted),
    );
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 5, 2_000)
            .dispatch(dispatch)
            .target(b)
            .ids(Ids {
                cont: Some(1),
                ..Ids::default()
            }),
    );
    lines.push(TimelineLine::new(Kind::Boot, b, 6, 2_100));
    let mut child_seq = 7u64;
    tool_span(b, &mut child_seq, 0, None, None, 2_100, 5_100, &mut lines);
    lines.push(
        TimelineLine::new(Kind::ProcExit, supervisor, 9, 6_000)
            .dispatch(dispatch)
            .target(b)
            .outcome(Outcome::Ok),
    );
    lines.push(
        TimelineLine::new(Kind::RunEnd, supervisor, 10, 6_000)
            .dispatch(dispatch)
            .outcome(Outcome::Ok),
    );

    let summary = aggregate(&lines);
    assert_eq!(summary.elapsed_ms, 6_000);
    assert_eq!(summary.wall.retry_wait_ms, 1_000, "cut at proc_exit");
    assert_eq!(summary.wall.tool_ms, 3_000);
    let retry = summary
        .top
        .iter()
        .find(|t| t.ph == Phase::RetryWait)
        .expect("retry span kept");
    assert!(!retry.closed, "unclosed spans are marked");
    assert_eq!(retry.outcome, Some(Outcome::Interrupted));
    assert_eq!(retry.ms, 1_000);
    assert_eq!(summary.counts.procs, 2);
    assert_eq!(summary.counts.continuations, 1);
    assert!(summary.reconciled(), "{summary:?}");
}

// ---- T6: crashed process, torn last line ---------------------------

#[test]
fn t6_crash_is_cut_at_proc_exit_and_the_rest_is_crash_gap() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = id(9);
    let a = id(1);
    let dispatch = id(7);
    let mut lines = Vec::new();
    lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .dispatch(dispatch)
            .target(a),
    );
    lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
    lines.push(
        TimelineLine::new(Kind::Begin, a, 3, 1_000)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    lines.push(
        TimelineLine::new(Kind::ProcExit, supervisor, 4, 5_000)
            .dispatch(dispatch)
            .target(a)
            .outcome(Outcome::Interrupted),
    );
    lines.push(
        TimelineLine::new(Kind::RunEnd, supervisor, 5, 6_000)
            .dispatch(dispatch)
            .outcome(Outcome::Error),
    );

    // A torn last line on disk must not upset the reader either.
    let mut body: String = lines
        .iter()
        .map(|line| serde_json::to_string(line).unwrap() + "\n")
        .collect();
    body.push_str("{\"v\":1,\"seq\":6,\"proc\":\"00");
    fs::write(dir.path().join(FILE), body).unwrap();

    let read = read_lines(dir.path());
    assert_eq!(read.len(), 6, "the half line is skipped");
    let summary = aggregate(&read);
    assert_eq!(summary.elapsed_ms, 6_000);
    assert_eq!(summary.wall.tool_ms, 4_000);
    let tool = summary
        .top
        .iter()
        .find(|t| t.ph == Phase::Tool)
        .expect("tool span");
    assert!(!tool.closed);
    let crash = summary
        .unknown
        .iter()
        .find(|u| u.reason == UnknownReason::CrashGap)
        .expect("run after the crash is unknown");
    assert_eq!(crash.ms, 1_000);
    assert!(summary.reconciled(), "{summary:?}");
}

// ---- T9: wall clock regression -------------------------------------

#[test]
fn t9_clock_jump_is_unknown_and_never_produces_negative_durations() {
    let supervisor = id(9);
    let a = id(1);
    let dispatch = id(7);
    let mut lines = Vec::new();
    const BASE: u64 = 10_000_000;
    lines.push(
        TimelineLine::new(Kind::RunStart, supervisor, 0, 0)
            .at(BASE)
            .dispatch(dispatch),
    );
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .at(BASE)
            .dispatch(dispatch)
            .target(a),
    );
    lines.push(TimelineLine::new(Kind::Boot, a, 2, 0).at(BASE));
    lines.push(
        TimelineLine::new(Kind::Begin, a, 3, 1_000)
            .at(BASE + 1_000)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    lines.push(
        TimelineLine::new(Kind::End, a, 4, 2_000)
            .at(BASE + 2_000)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash)
            .outcome(Outcome::Ok)
            .from_mono(1_000),
    );
    // The wall clock jumps back an hour while the monotone clock advances.
    lines.push(
        TimelineLine::new(Kind::Progress, a, 5, 3_000)
            .at(BASE + 2_000 - 3_600_000)
            .span(0, Phase::Tool),
    );
    lines.push(
        TimelineLine::new(Kind::RunEnd, supervisor, 6, 5_000)
            .at(BASE + 5_000)
            .dispatch(dispatch)
            .outcome(Outcome::Ok),
    );

    let summary = aggregate(&lines);
    assert_eq!(summary.counts.clock_jumps, 1);
    assert_eq!(
        summary.wall.tool_ms, 1_000,
        "durations use the monotone clock"
    );
    let jump = summary
        .unknown
        .iter()
        .find(|u| u.reason == UnknownReason::ClockJump)
        .expect("clock jump window");
    assert!(jump.ms > 0);
    for span in &summary.top {
        assert!(span.to_ms >= span.from_ms);
    }
    assert!(summary.reconciled(), "{summary:?}");
    assert_eq!(summary.data_quality, DataQuality::Partial);
}

// ---- T11: cap and a non-blocking producer --------------------------

#[test]
fn t11_cap_stops_detail_keeps_essential_spans_and_never_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let caps = Caps {
        soft: 4096,
        hard: 16 * 1024,
        reserve: 2048,
    };
    let writer = TimelineWriter::for_tests(dir.path(), caps);
    assert!(writer.active());
    let mut first = true;
    for turn in 0..400u32 {
        let ids = Ids {
            turn: Some(turn % 7),
            ..Ids::default()
        };
        let tool = writer.span(Phase::Tool, ids, Some(ToolKind::Bash));
        if first {
            writer.progress(
                &tool,
                Fields {
                    out_bytes: Some(1024),
                    ..Fields::default()
                },
            );
            first = false;
        }
        let exec = writer.span(Phase::Exec, ids, Some(ToolKind::Bash));
        exec.end(
            Outcome::Ok,
            Fields {
                out_bytes: Some(512),
                ..Fields::default()
            },
        );
        tool.end(
            Outcome::Ok,
            Fields {
                out_bytes: Some(2048),
                ..Fields::default()
            },
        );
        // Keep the 1024-line queue from filling: only the cap may skip.
        if turn % 16 == 0 {
            drain(&writer);
        }
    }
    drain(&writer);

    let body = fs::read(dir.path().join(FILE)).unwrap();
    let text = String::from_utf8(body.clone()).unwrap();
    let lines: Vec<TimelineLine> = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        body.len() as u64 <= caps.hard + MAX_LINE as u64,
        "journal stays under the cap: {}",
        body.len()
    );
    let marker = lines
        .iter()
        .position(|line| line.k == Kind::CapReached)
        .expect("cap_reached marker is written");
    assert!(
        lines[marker + 1..]
            .iter()
            .all(|line| line.k != Kind::Progress),
        "no progress samples after the cap"
    );
    assert!(
        lines[marker + 1..]
            .iter()
            .any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Tool)),
        "important begin lines survive"
    );
    assert!(
        lines[marker + 1..]
            .iter()
            .any(|line| line.k == Kind::End && line.ph == Some(Phase::Tool)),
        "important end lines survive"
    );
    assert!(
        !lines[marker + 1..]
            .iter()
            .any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Exec)),
        "low priority begin lines stop"
    );
    // Finding 9: cap skips are not losses.
    assert!(writer.cap_rejected() > 0, "the cap skipped detail lines");
    assert_eq!(writer.dropped(), 0, "a cap skip is not a queue/disk drop");
    assert_eq!(
        lines
            .iter()
            .filter_map(|line| line.dropped)
            .max()
            .unwrap_or(0),
        0
    );
    assert!(
        !aggregate(&lines)
            .unknown
            .iter()
            .any(|u| u.reason == UnknownReason::Dropped),
        "cap skips never become an `unknown: dropped` reason"
    );
    let mut seqs: Vec<u64> = lines.iter().map(|line| line.seq).collect();
    let written = seqs.len();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(
        seqs.len(),
        written,
        "written lines are never deleted or duplicated"
    );
}

/// Finding 2: inside the reserve zone the terminal records the reserve
/// exists for are admitted even though they carry no `ph`.
#[test]
fn t11_reserve_zone_admits_terminal_records_without_a_phase() {
    let caps = Caps {
        soft: 4096,
        hard: 16 * 1024,
        reserve: 2048,
    };
    let near = caps.hard - caps.reserve + 10;
    let p = id(1);
    for k in [Kind::RunEnd, Kind::ProcExit, Kind::Recovered] {
        let line = TimelineLine::new(k, p, 0, 0);
        assert!(line.ph.is_none());
        assert!(
            admit(near, true, true, &line, &caps),
            "{k:?} admitted in the reserve zone"
        );
    }
    let cap = TimelineLine::new(Kind::CapReached, p, 0, 0);
    assert!(
        admit(near, true, false, &cap, &caps),
        "cap marker admitted once"
    );
    assert!(!admit(near, true, true, &cap, &caps), "but only once");
    let important_end = TimelineLine::new(Kind::End, p, 0, 0).span(1, Phase::Tool);
    assert!(admit(near, true, true, &important_end, &caps));
    let minor_end = TimelineLine::new(Kind::End, p, 0, 0).span(1, Phase::Exec);
    assert!(
        !admit(near, true, true, &minor_end, &caps),
        "low priority end stays out"
    );
    let begin = TimelineLine::new(Kind::Begin, p, 0, 0).span(1, Phase::Tool);
    assert!(
        !admit(near, true, true, &begin, &caps),
        "no new begin in the reserve"
    );
    assert!(
        !admit(
            caps.hard,
            true,
            true,
            &TimelineLine::new(Kind::RunEnd, p, 0, 0),
            &caps
        ),
        "hard cap is absolute"
    );

    // End to end: a run whose journal is in the reserve still ends.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(FILE),
        vec![b'\n'; usize::try_from(near).unwrap()],
    )
    .unwrap();
    let writer = TimelineWriter::for_tests(dir.path(), caps);
    let dispatch = writer.begin_run();
    let child = Id::random();
    writer.proc_exit(dispatch, child, Outcome::Ok, None);
    writer.end_run(dispatch, Outcome::Ok);
    drain(&writer);
    let lines = read_lines(dir.path());
    assert!(
        lines.iter().any(|l| l.k == Kind::ProcExit),
        "proc_exit survives the reserve: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.k == Kind::RunEnd),
        "run_end survives the reserve: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.k == Kind::RunStart),
        "run_start is not terminal"
    );
}

#[test]
fn t11_full_queue_drops_instead_of_blocking_the_producer() {
    let dir = tempfile::tempdir().unwrap();
    let writer = TimelineWriter::for_tests(dir.path(), Caps::default());
    // Hold the sidecar lock: the writer thread cannot drain the queue.
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.path().join(LOCK))
        .unwrap();
    lock.lock().expect("lock file");
    let started = Instant::now();
    for bytes in 0..3000u64 {
        let span = writer.span(Phase::Tool, Ids::default(), Some(ToolKind::Bash));
        span.end(
            Outcome::Ok,
            Fields {
                out_bytes: Some(bytes),
                ..Fields::default()
            },
        );
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "producer blocked for {elapsed:?}"
    );
    assert!(
        writer.dropped() > 0,
        "a full queue drops instead of blocking"
    );
    drop(lock);
    let path = dir.path().join(FILE);
    let mut lines = Vec::new();
    for _ in 0..300 {
        let _ = writer.flush();
        lines = read_lines(dir.path());
        if !lines.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!lines.is_empty(), "queued lines are still written");
    assert!(path.exists());
    assert!(
        lines
            .iter()
            .filter_map(|line| line.dropped)
            .max()
            .unwrap_or(0)
            > 0,
        "the dropped count reaches the journal"
    );
}

// ---- T12: reader offsets -------------------------------------------

#[test]
fn t12_reader_reads_only_new_complete_lines() {
    let dir = tempfile::tempdir().unwrap();
    let proc = id(1);
    let path = dir.path().join(FILE);
    let boot = TimelineLine::new(Kind::Boot, proc, 1, 0);
    let begin = TimelineLine::new(Kind::Begin, proc, 2, 10).span(0, Phase::Tool);
    let end = TimelineLine::new(Kind::End, proc, 3, 20)
        .span(0, Phase::Tool)
        .outcome(Outcome::Ok);
    let end_text = serde_json::to_string(&end).unwrap();
    let head = format!(
        "{}\n{}\n{}",
        serde_json::to_string(&boot).unwrap(),
        serde_json::to_string(&begin).unwrap(),
        &end_text[..end_text.len() / 2]
    );
    fs::write(&path, head).unwrap();

    let mut reader = TimelineReader::new(dir.path());
    let first = reader.poll();
    assert_eq!(first.lines.len(), 2, "the half line waits");
    assert_eq!(reader.stamp().last_seq, 2);
    assert!(!first.reset);

    let mut more = end_text[end_text.len() / 2..].to_string();
    more.push('\n');
    more.push_str(&serde_json::to_string(&TimelineLine::new(Kind::Boot, proc, 4, 30)).unwrap());
    more.push('\n');
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(more.as_bytes())
        .unwrap();
    let second = reader.poll();
    assert_eq!(second.lines.len(), 2, "no duplicate, no loss");
    assert_eq!((second.lines[0].seq, second.lines[1].seq), (3, 4));
    assert_eq!(second.skipped, 0);

    // A bad line is skipped, not fatal.
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"not json\n")
        .unwrap();
    let third = reader.poll();
    assert_eq!(third.skipped, 1);
    assert!(third.lines.is_empty());

    // Truncation restarts the read from the beginning.
    fs::write(
        &path,
        format!("{}\n", serde_json::to_string(&boot).unwrap()),
    )
    .unwrap();
    let fourth = reader.poll();
    assert!(fourth.reset);
    assert_eq!(fourth.lines.len(), 1);
    assert_eq!(fourth.lines[0].seq, 1);
}

// ---- T13: summary cache --------------------------------------------

#[test]
fn t13_summary_cache_is_byte_identical_and_recomputed_on_a_stamp_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let proc = id(1);
    let mut seq = 0;
    let mut lines = Vec::new();
    tool_span(proc, &mut seq, 0, Some(1), Some(1), 0, 10_000, &mut lines);
    write_journal(dir.path(), &lines);

    let first = summary(dir.path()).expect("summary");
    let recomputed = aggregate(&read_lines(dir.path()));
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&recomputed).unwrap(),
        "cache equals a fresh computation"
    );
    let cache = load_summary(dir.path()).expect("cache written");
    assert_eq!(cache.stamp, stamp_of(dir.path()));
    assert!(fs::metadata(dir.path().join(SUMMARY_FILE)).unwrap().len() <= SUMMARY_MAX as u64);

    // A new line invalidates the stamp, so the summary is recomputed.
    tool_span(
        proc,
        &mut seq,
        1,
        Some(1),
        Some(2),
        10_000,
        25_000,
        &mut lines,
    );
    write_journal(dir.path(), &lines);
    let second = summary(dir.path()).expect("summary");
    assert_ne!(
        second.elapsed_ms, first.elapsed_ms,
        "stale cache is not reused"
    );
    assert_eq!(
        serde_json::to_string(&second).unwrap(),
        serde_json::to_string(&aggregate(&read_lines(dir.path()))).unwrap()
    );

    // A cache with a wrong stamp is ignored as well.
    let mut poisoned = load_summary(dir.path()).expect("cache");
    poisoned.stamp.file_len += 1;
    save_summary(dir.path(), &poisoned).expect("cache rewritten");
    let third = summary(dir.path()).expect("summary");
    assert_eq!(
        serde_json::to_string(&third).unwrap(),
        serde_json::to_string(&aggregate(&read_lines(dir.path()))).unwrap()
    );
}

#[test]
fn t13_legacy_archive_keeps_its_own_semantics() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("worker-timings.json"),
        r#"{"queue_ms":4200,"execution_ms":58000}"#,
    )
    .unwrap();
    let legacy = legacy_summary(dir.path()).expect("legacy summary");
    assert_eq!(legacy.data_quality, DataQuality::Legacy);
    let totals = legacy.legacy.expect("totals");
    assert_eq!(totals.queue_ms, Some(4200));
    assert_eq!(totals.execution_ms, Some(58_000));
    assert_eq!(legacy.elapsed_ms, 0, "no total is invented");
    assert_eq!(legacy.wall.total_ms(), 0, "no phase is fabricated");
    let from_summary = summary(dir.path()).expect("summary falls back");
    assert_eq!(from_summary.data_quality, DataQuality::Legacy);
}

// ---- T15: property test --------------------------------------------

/// xorshift64: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        Self(0x9E37_79B9_7F4A_7C15)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn upto(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

#[test]
fn t15_wall_plus_unknown_always_equals_elapsed() {
    const PHASES: [Phase; 10] = [
        Phase::Tool,
        Phase::Headers,
        Phase::Body,
        Phase::RetryWait,
        Phase::Pause,
        Phase::Compact,
        Phase::Startup,
        Phase::Queue,
        Phase::Merge,
        Phase::Verify,
    ];
    let mut rng = Rng::new();
    for round in 0..60 {
        let supervisor = id(9);
        let dispatch = id(7);
        let mut seq = 0u64;
        let mut lines = Vec::new();
        lines.push(TimelineLine::new(Kind::RunStart, supervisor, seq, 0).dispatch(dispatch));
        seq += 1;
        let window = 60_000 + rng.upto(60_000);
        let mut cursor = 1_000 + rng.upto(2_000);
        let children = 1 + rng.upto(3);
        for child_index in 0..children {
            let child = id(2 + u8::try_from(child_index).unwrap_or(0));
            lines.push(
                TimelineLine::new(Kind::ProcStart, supervisor, seq, cursor)
                    .dispatch(dispatch)
                    .target(child)
                    .ids(Ids {
                        cont: Some(u32::try_from(child_index).unwrap_or(0)),
                        ..Ids::default()
                    }),
            );
            seq += 1;
            lines.push(TimelineLine::new(Kind::Boot, child, seq, cursor));
            seq += 1;
            let spans = 1 + rng.upto(6);
            for span_id in 0..spans {
                let start = cursor + rng.upto(window);
                let length = 100 + rng.upto(15_000);
                let phase = PHASES[usize::try_from(rng.upto(PHASES.len() as u64)).unwrap_or(0)];
                let span_id = u32::try_from(span_id).unwrap_or(0);
                lines.push(
                    TimelineLine::new(Kind::Begin, child, seq, start)
                        .span(span_id, phase)
                        .ids(Ids {
                            turn: Some(u32::try_from(round).unwrap_or(0)),
                            ..Ids::default()
                        }),
                );
                seq += 1;
                if rng.upto(10) > 0 {
                    lines.push(
                        TimelineLine::new(Kind::End, child, seq, start + length)
                            .span(span_id, phase)
                            .outcome(Outcome::Ok)
                            .from_mono(start),
                    );
                    seq += 1;
                }
            }
            cursor += window / 2 + rng.upto(window / 2).max(1);
            if rng.upto(3) > 0 {
                let outcome = if rng.upto(4) == 0 {
                    Outcome::Interrupted
                } else {
                    Outcome::Ok
                };
                lines.push(
                    TimelineLine::new(Kind::ProcExit, supervisor, seq, cursor)
                        .dispatch(dispatch)
                        .target(child)
                        .outcome(outcome),
                );
                seq += 1;
            }
        }
        let end = cursor + 1_000 + rng.upto(5_000);
        lines.push(
            TimelineLine::new(Kind::RunEnd, supervisor, seq, end)
                .dispatch(dispatch)
                .outcome(Outcome::Ok),
        );
        // Order must not matter: shuffle deterministically.
        for i in (1..lines.len()).rev() {
            let j = usize::try_from(rng.upto(u64::try_from(i).unwrap_or(0) + 1)).unwrap_or(0);
            lines.swap(i, j);
        }
        let summary = aggregate(&lines);
        assert!(summary.reconciled(), "round {round}: {summary:?}");
        assert_eq!(
            summary.wall.total_ms() + summary.unknown_ms,
            summary.elapsed_ms
        );
        assert_eq!(
            summary.elapsed_ms, end,
            "run_start..run_end is the elapsed span"
        );
        assert!(summary.unknown_ms <= summary.elapsed_ms);
    }
}

// ---- T16 / T18: live view ------------------------------------------

fn live_fixture_with_tool_after_success() -> Vec<TimelineLine> {
    let proc = id(1);
    let mut lines = Vec::new();
    lines.push(TimelineLine::new(Kind::Boot, proc, 0, 0));
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 1, 100)
            .span(0, Phase::Request)
            .ids(Ids {
                req: Some(9),
                ..Ids::default()
            }),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 2, 100)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            }),
    );
    lines.push(
        TimelineLine::new(Kind::End, proc, 3, 5_000)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .outcome(Outcome::Error)
            .fields(Fields::failure(Some(429), None))
            .from_mono(100),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 4, 5_000)
            .span(2, Phase::RetryWait)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .fields(Fields {
                wait_ms: Some(20_000),
                status: Some(429),
                ..Fields::default()
            }),
    );
    lines.push(
        TimelineLine::new(Kind::End, proc, 5, 25_000)
            .span(2, Phase::RetryWait)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .outcome(Outcome::Ok)
            .from_mono(5_000),
    );
    lines.push(
        TimelineLine::new(Kind::Recovered, proc, 6, 26_000).ids(Ids {
            req: Some(9),
            try_: Some(1),
            ..Ids::default()
        }),
    );
    lines.push(
        TimelineLine::new(Kind::End, proc, 7, 30_000)
            .span(0, Phase::Request)
            .ids(Ids {
                req: Some(9),
                ..Ids::default()
            })
            .outcome(Outcome::Ok)
            .from_mono(100),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 8, 30_000)
            .span(3, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    lines
}

#[test]
fn t16_a_successful_try_clears_the_retry_marker_immediately() {
    let lines = live_fixture_with_tool_after_success();
    // 9.5 minutes later the tool is still running.
    let view = live_view(&lines, 570_000);
    assert_eq!(view.state, LiveState::Tool);
    assert!(
        view.retry.is_none(),
        "the retry marker is gone after success"
    );
    assert!(!view.provider_unavailable());
    assert_eq!(view.active.len(), 1);
    assert_eq!(view.active[0].ph, Phase::Tool);
    assert!(view.quiet_ms >= 540_000);
    assert_eq!(view.liveness, Liveness::Alive);
    assert_eq!(
        view.data_quality,
        DataQuality::Partial,
        "the tool span is still open"
    );

    // Without the success record (and without the request ending) the same
    // journal does show the marker.
    let mut stale = lines.clone();
    stale.retain(|line| {
        line.k != Kind::Recovered && !(line.k == Kind::End && line.ph == Some(Phase::Request))
    });
    let stale_view = live_view(&stale, 30_500);
    let retry = stale_view.retry.expect("stale retry marker is visible");
    assert_eq!(retry.status, Some(429));
    assert_eq!(retry.req, 9);
}

#[test]
fn t18_a_retry_from_an_exited_process_is_not_shown() {
    let supervisor = id(9);
    let a = id(1);
    let b = id(2);
    let dispatch = id(7);
    let mut lines = Vec::new();
    lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .dispatch(dispatch)
            .target(a),
    );
    lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
    lines.push(
        TimelineLine::new(Kind::Begin, a, 3, 1_000)
            .span(0, Phase::RetryWait)
            .ids(Ids {
                req: Some(3),
                try_: Some(0),
                ..Ids::default()
            })
            .fields(Fields::failure(Some(429), None)),
    );
    lines.push(
        TimelineLine::new(Kind::ProcExit, supervisor, 4, 5_000)
            .dispatch(dispatch)
            .target(a)
            .outcome(Outcome::Interrupted),
    );
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 5, 5_000)
            .dispatch(dispatch)
            .target(b)
            .ids(Ids {
                cont: Some(1),
                ..Ids::default()
            }),
    );
    lines.push(TimelineLine::new(Kind::Boot, b, 6, 5_100));
    lines.push(
        TimelineLine::new(Kind::Begin, b, 7, 5_100)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
    );

    let view = live_view(&lines, 60_000);
    assert_eq!(view.proc, Some(b));
    assert_eq!(view.state, LiveState::Tool);
    assert!(
        view.retry.is_none(),
        "an exited process cannot keep the strip retrying"
    );
    assert!(!view.provider_unavailable());
}

#[test]
fn live_view_reports_no_data_without_lines() {
    let view = live_view(&[], 0);
    assert_eq!(view.state, LiveState::NoData);
    assert_eq!(view.liveness, Liveness::Unknown);
    assert!(view.retry.is_none());
}

// ---- privacy --------------------------------------------------------

/// Every key a serialised line may ever contain: all of them are enums,
/// numbers or random ids, so no free text can be carried by this API.
const ALLOWED_KEYS: &[&str] = &[
    "v",
    "seq",
    "proc",
    "at",
    "mono",
    "k",
    "dispatch",
    "target_proc",
    "attempt",
    "cont",
    "id",
    "parent",
    "turn",
    "batch",
    "req",
    "try",
    "call",
    "job",
    "corr",
    "ph",
    "tool",
    "outcome",
    "status",
    "cause",
    "exit_code",
    "bytes",
    "out_bytes",
    "ttfb_ms",
    "quiet_ms",
    "wait_ms",
    "from_mono",
    "dropped",
    "anchor_mono",
    "in_tok",
    "out_tok",
    "cache_read_tok",
    "cache_write_tok",
];

#[test]
fn privacy_lines_carry_no_free_text() {
    let dir = tempfile::tempdir().unwrap();
    let writer = TimelineWriter::for_tests(dir.path(), Caps::default());
    let secret =
        ToolKind::from_tool_name("sk-SECRET https://u:p@h /home/x/secret.txt toolu_SECRET");
    assert_eq!(secret, ToolKind::External);
    assert_eq!(ToolKind::from_tool_name("mcp__hidden__tool"), ToolKind::Mcp);
    assert_eq!(
        ToolKind::from_tool_name("session_recall"),
        ToolKind::SessionRecall
    );
    assert_eq!(ToolKind::from_tool_name("bash"), ToolKind::Bash);
    assert_eq!(ToolKind::from_tool_name("job_wait"), ToolKind::JobWait);
    let span = writer.span(
        Phase::Tool,
        Ids {
            req: Some(1),
            try_: Some(0),
            ..Ids::default()
        },
        Some(secret),
    );
    span.end(
        Outcome::Error,
        Fields::failure(Some(429), Some(Cause::ConnectionReset)),
    );
    writer.recovered(1, 1);
    writer.boot();
    assert!(writer.flush());

    let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
    for needle in ["SECRET", "u:p@h", "/home/x", "toolu_", "https://"] {
        assert!(!raw.contains(needle), "{needle} reached the journal: {raw}");
    }
    for line in raw.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        for key in value.as_object().unwrap().keys() {
            assert!(
                ALLOWED_KEYS.contains(&key.as_str()),
                "unexpected field {key}"
            );
        }
    }
}

// ---- writer integration --------------------------------------------

#[test]
fn writer_records_lifecycle_and_live_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let child = id(3);
    let writer = TimelineWriter::for_dir(dir.path());
    assert!(writer.active());
    let dispatch = writer.begin_run();
    writer.proc_start(dispatch, child, 1, 0);
    let queue = writer.span(Phase::Queue, Ids::default().with_dispatch(dispatch), None);
    queue.end(Outcome::Ok, Fields::default());
    let child_writer = TimelineWriter::for_dir(dir.path());
    child_writer.boot();
    let span = child_writer.span(
        Phase::Tool,
        Ids::default().with_tool_call(1, 1),
        Some(ToolKind::Bash),
    );
    assert!(span.active());
    span.end(
        Outcome::Ok,
        Fields {
            out_bytes: Some(4096),
            ..Fields::default()
        },
    );
    writer.proc_exit(dispatch, child, Outcome::Ok, Some(0));
    writer.end_run(dispatch, Outcome::Ok);
    writer.flush();
    child_writer.flush();

    let lines = read_lines(dir.path());
    assert!(lines
        .iter()
        .any(|line| line.k == Kind::RunStart && line.dispatch == Some(dispatch)));
    assert!(lines
        .iter()
        .any(|line| line.k == Kind::ProcStart && line.target_proc == Some(child)));
    assert!(lines.iter().any(|line| line.k == Kind::Boot));
    assert!(lines
        .iter()
        .any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Tool)));
    assert!(lines
        .iter()
        .any(|line| line.k == Kind::End && line.ph == Some(Phase::Tool)));
    let mut seqs: Vec<u64> = lines
        .iter()
        .filter(|l| l.proc == child)
        .map(|l| l.seq)
        .collect();
    let count = seqs.len();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), count, "seq is unique per writer");

    let summary = aggregate(&lines);
    assert_eq!(summary.dispatch, Some(dispatch));
    assert_eq!(summary.counts.tools, 1);
    assert!(summary.elapsed_ms > 0 || summary.reconciled());
}

/// Finding 4: a child's snapshot is on the child's clock. Its heartbeat
/// age is projected through the reducer's axes, a snapshot from another
/// process (or an unplaceable one) never overwrites the projected value,
/// and the supervisor's writer never publishes `timeline.live`.
#[test]
fn live_snapshot_heartbeat_is_not_computed_across_clock_axes() {
    const UPTIME: u64 = 3_600_000;
    const WALL: u64 = 1_700_000_000_000;
    let sup = id(9);
    let child = id(1);
    let d = id(7);
    let lines = vec![
        TimelineLine::new(Kind::RunStart, sup, 0, UPTIME)
            .at(WALL)
            .dispatch(d),
        TimelineLine::new(Kind::ProcStart, sup, 1, UPTIME + 100)
            .at(WALL + 100)
            .dispatch(d)
            .target(child),
        TimelineLine::new(Kind::Boot, child, 0, 0).at(WALL + 100),
        TimelineLine::new(Kind::Begin, child, 1, 1_000)
            .at(WALL + 1_100)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
    ];
    let now = UPTIME + 100 + 40_000;
    let mut view = live_view(&lines, now);
    assert_eq!(view.heartbeat_age_ms, 39_000, "{view:?}");
    let snapshot = |proc: Id, mono: u64| LiveSnapshot {
        v: VERSION,
        proc,
        seq: 9,
        at: WALL + 100 + mono,
        mono,
        dispatch: Some(d),
        attempt: None,
        cont: None,
        active: Vec::new(),
        counters: LiveCounters::default(),
    };
    let projection = Projection::new(&lines);
    // The child's 15 s heartbeat at its mono 30 000 = supervisor 3 630 100.
    view.apply_snapshot(&snapshot(child, 30_000), &projection, now);
    assert_eq!(
        view.heartbeat_age_ms, 10_000,
        "projected onto the supervisor axis"
    );
    // A snapshot written by another process never inflates or replaces it.
    view.apply_snapshot(&snapshot(sup, 5), &projection, now);
    assert_eq!(view.heartbeat_age_ms, 10_000);
    let stranger = id(3);
    view.apply_snapshot(&snapshot(stranger, 5), &projection, now);
    assert_eq!(view.heartbeat_age_ms, 10_000);
    // An older child snapshot cannot make the heartbeat look older.
    view.apply_snapshot(&snapshot(child, 2_000), &projection, now);
    assert_eq!(view.heartbeat_age_ms, 10_000);

    // Only the worker's own writer owns the live file.
    let dir = tempfile::tempdir().unwrap();
    let supervisor = TimelineWriter::start(dir.path().to_path_buf());
    let dispatch = supervisor.begin_run();
    supervisor.proc_start(dispatch, child, 1, 0);
    drain(&supervisor);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !dir.path().join(LIVE_FILE).exists(),
        "the supervisor never publishes timeline.live"
    );
    let worker = TimelineWriter::start_seeded(
        dir.path().to_path_buf(),
        Caps::default(),
        Some((Some(child), Some(dispatch))),
        true,
    );
    worker.boot();
    drain(&worker);
    // Generous: the publish happens on the writer thread, which a
    // loaded test machine can delay well past a second.
    for _ in 0..500 {
        if dir.path().join(LIVE_FILE).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let text =
        fs::read_to_string(dir.path().join(LIVE_FILE)).expect("the worker publishes the snapshot");
    let snap: LiveSnapshot = serde_json::from_str(&text).unwrap();
    assert_eq!(snap.proc, child, "the snapshot is the child's");
}

/// Finding 17: `anchor_mono` places a child exactly on the supervisor's
/// axis (relative to the supervisor's own anchor, so the axis stays the
/// supervisor's `mono`), and an anchor from another boot is ignored in
/// favour of the wall-clock fallback.
#[test]
fn anchor_mono_places_a_child_relative_to_the_supervisor() {
    let sup = id(9);
    let child = id(1);
    let d = id(7);
    // Supervisor: mono 3 600 000 ↔ shared 10 000 000. Child booted
    // 100 ms after proc_start: its mono 0 ↔ shared 10 000 100. The wall
    // clock is deliberately 2 s off for the child (NTP step) — the
    // anchor wins.
    let mut sup_start = TimelineLine::new(Kind::RunStart, sup, 0, 3_600_000)
        .at(1_000_000)
        .dispatch(d);
    sup_start.anchor_mono = Some(10_000_000);
    let mut boot = TimelineLine::new(Kind::Boot, child, 0, 0).at(1_000_000 + 100 + 2_000);
    boot.anchor_mono = Some(10_000_100);
    let lines = vec![
        sup_start.clone(),
        TimelineLine::new(Kind::ProcStart, sup, 1, 3_600_000)
            .at(1_000_000)
            .dispatch(d)
            .target(child),
        boot.clone(),
    ];
    let p = Projection::new(&lines);
    assert_eq!(
        p.mono(sup, 3_600_000),
        Some(3_600_000),
        "the supervisor axis is unchanged"
    );
    assert_eq!(
        p.mono(child, 0),
        Some(3_600_100),
        "exact placement from the shared clock"
    );

    // Another boot: the shared clock restarted, so the anchor is far
    // from the wall estimate and the wall fallback is used instead.
    let mut stale = boot;
    stale.anchor_mono = Some(5);
    let lines = vec![
        sup_start,
        TimelineLine::new(Kind::ProcStart, sup, 1, 3_600_000)
            .at(1_000_000)
            .dispatch(d)
            .target(child),
        stale,
    ];
    let p = Projection::new(&lines);
    assert_eq!(
        p.mono(child, 0),
        Some(3_600_000 + 2_100),
        "wall-clock fallback"
    );
}

/// Finding 13: a steady trickle of lines republishes `timeline.live` at
/// most once per LIVE_INTERVAL, not once per burst.
#[test]
fn live_snapshot_is_throttled_to_the_live_interval() {
    let dir = tempfile::tempdir().unwrap();
    let worker =
        TimelineWriter::start_seeded(dir.path().to_path_buf(), Caps::default(), None, true);
    worker.boot();
    let started = Instant::now();
    // ~1.2 s of one span every 20 ms: ~60 separate bursts.
    while started.elapsed() < Duration::from_millis(1200) {
        let span = worker.span(Phase::Tool, Ids::default(), Some(ToolKind::Read));
        span.end(Outcome::Ok, Fields::default());
        std::thread::sleep(Duration::from_millis(20));
    }
    drain(&worker);
    let writes = worker
        .inner
        .as_ref()
        .unwrap()
        .live_writes
        .load(Ordering::Relaxed);
    assert!(writes >= 1, "the snapshot is still published");
    assert!(
        writes <= 3,
        "at most one replace per second of trickle, got {writes}"
    );
}

/// Findings 11 and 28: sealing a torn tail takes the sidecar lock and
/// appends, so a concurrent writer holding the lock is never clobbered;
/// every record goes out with its newline.
#[test]
fn seal_torn_tail_waits_for_the_lock_and_appends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE);
    fs::write(&path, b"{\"half\":").unwrap();
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.path().join(LOCK))
        .unwrap();
    lock.lock().unwrap();
    let sealer = {
        let path = path.clone();
        std::thread::spawn(move || seal_torn_tail(&path))
    };
    std::thread::sleep(Duration::from_millis(100));
    // While we hold the lock the other "process" completes its line.
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"1}\n").unwrap();
    drop(f);
    assert!(!sealer.is_finished(), "the seal waits for the lock");
    drop(lock);
    sealer.join().unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        b"{\"half\":1}\n",
        "nothing was clobbered or added"
    );

    // A torn tail with nobody writing gets exactly one newline at the end.
    fs::write(&path, b"{\"a\":1}\n{\"torn").unwrap();
    seal_torn_tail(&path);
    assert_eq!(fs::read(&path).unwrap(), b"{\"a\":1}\n{\"torn\n");

    // Records written by the writer always end in a newline.
    let writer = TimelineWriter::start(dir.path().to_path_buf());
    writer.boot();
    drain(&writer);
    let body = fs::read(&path).unwrap();
    assert_eq!(body.last(), Some(&b'\n'));
}

/// Finding 14: a cached `for_dir` writer whose run ended and that no
/// caller still holds evicts itself (its thread exits), and a later
/// lookup starts afresh. A writer someone still holds is never evicted.
#[test]
fn idle_for_dir_writer_evicts_itself_after_run_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let writer = TimelineWriter::for_dir(&path);
    let weak = Arc::downgrade(writer.inner.as_ref().unwrap());
    let d = writer.begin_run();
    writer.end_run(d, Outcome::Ok);
    drain(&writer);
    // Held by a caller well past the quiet period: still cached.
    std::thread::sleep(EVICT_AFTER_END * 4);
    assert!(
        dir_writers().contains_key(&path),
        "a live handle pins the writer"
    );
    drop(writer);
    let mut gone = false;
    for _ in 0..300 {
        if weak.upgrade().is_none() {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(gone, "the unused writer's thread exited and released it");
    assert!(!dir_writers().contains_key(&path));
    let again = TimelineWriter::for_dir(&path);
    assert!(again.active());
    // Same process identity, seq continues: a late merge span stays on the
    // axis the first `run_start` placed.
    again
        .span(Phase::Merge, Ids::default().with_dispatch(d), None)
        .end(Outcome::Ok, Fields::default());
    drain(&again);
    let lines = read_lines(dir.path());
    assert!(
        lines.iter().any(|l| l.k == Kind::RunEnd),
        "the tail was written"
    );
    let procs: HashSet<Id> = lines.iter().map(|l| l.proc).collect();
    assert_eq!(
        procs.len(),
        1,
        "one supervisor identity across the eviction"
    );
    let mut seqs: Vec<u64> = lines.iter().map(|l| l.seq).collect();
    let n = seqs.len();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), n, "(proc, seq) stays unique");
}

/// Finding 22: `request_drain` never blocks, even with the lock held
/// by another process; `flush_async` waits on the blocking pool.
#[test]
fn request_drain_does_not_wait_for_a_locked_writer() {
    let dir = tempfile::tempdir().unwrap();
    let writer = TimelineWriter::start(dir.path().to_path_buf());
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.path().join(LOCK))
        .unwrap();
    lock.lock().unwrap();
    writer.begin_run();
    let t = Instant::now();
    writer.request_drain();
    assert!(t.elapsed() < Duration::from_millis(100));
    drop(lock);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert!(rt.block_on(writer.flush_async()));
    assert!(read_lines(dir.path()).iter().any(|l| l.k == Kind::RunStart));
}

/// Finding 15: without `run_end`, coverage is the last trusted timestamp
/// minus t0 — an observed lower bound, not the whole window.
#[test]
fn coverage_is_the_last_trusted_time_without_run_end() {
    let sup = id(9);
    let a = id(1);
    let d = id(7);
    let mut lines = vec![
        TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
        TimelineLine::new(Kind::ProcStart, sup, 1, 100)
            .dispatch(d)
            .target(a),
        TimelineLine::new(Kind::Boot, a, 2, 100),
    ];
    let mut seq = 3;
    tool_span(a, &mut seq, 0, None, None, 1_000, 4_000, &mut lines);
    lines.push(TimelineLine::new(Kind::Progress, sup, seq, 9_000));
    let summary = aggregate(&lines);
    assert_eq!(summary.elapsed_ms, 9_000);
    assert_eq!(
        summary.coverage_ms, 9_000,
        "the supervisor's last line is trusted"
    );
    assert!(summary.reconciled());

    // Drop the supervisor tail. `a`'s wall clock then steps back while its
    // monotone clock advances: a conflicted child's lines do not count.
    lines.pop();
    lines.push(TimelineLine::new(Kind::Progress, a, seq, 8_000).at(0));
    let summary = aggregate(&lines);
    assert_eq!(summary.elapsed_ms, 8_000);
    assert!(summary.coverage_ms < summary.elapsed_ms, "{summary:?}");
    assert_eq!(
        summary.coverage_ms, 100,
        "only the supervisor's lines remain trusted"
    );

    // With run_end the cut is the whole window.
    lines.push(
        TimelineLine::new(Kind::RunEnd, sup, seq + 1, 10_000)
            .dispatch(d)
            .outcome(Outcome::Ok),
    );
    let summary = aggregate(&lines);
    assert_eq!(summary.coverage_ms, summary.elapsed_ms);
}

/// Finding 27: an errored child the supervisor restarts in the same
/// dispatch (auto-continue) leaves a `between_procs` gap, not a crash.
#[test]
fn auto_continue_gap_is_between_procs_not_crash_gap() {
    let sup = id(9);
    let a = id(1);
    let b = id(2);
    let d = id(7);
    let lines = vec![
        TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
        TimelineLine::new(Kind::ProcStart, sup, 1, 0)
            .dispatch(d)
            .target(a),
        TimelineLine::new(Kind::Boot, a, 0, 0),
        TimelineLine::new(Kind::ProcExit, sup, 2, 2_000)
            .dispatch(d)
            .target(a)
            .outcome(Outcome::Error),
        TimelineLine::new(Kind::ProcStart, sup, 3, 5_000)
            .dispatch(d)
            .target(b)
            .ids(Ids {
                cont: Some(1),
                ..Ids::default()
            }),
        TimelineLine::new(Kind::Boot, b, 0, 5_000),
        TimelineLine::new(Kind::ProcExit, sup, 4, 7_000)
            .dispatch(d)
            .target(b)
            .outcome(Outcome::Ok),
        TimelineLine::new(Kind::RunEnd, sup, 5, 7_000)
            .dispatch(d)
            .outcome(Outcome::Ok),
    ];
    let summary = aggregate(&lines);
    assert!(summary.reconciled(), "{summary:?}");
    assert!(
        !summary
            .unknown
            .iter()
            .any(|u| u.reason == UnknownReason::CrashGap),
        "{summary:?}"
    );
    let between = summary
        .unknown
        .iter()
        .find(|u| u.reason == UnknownReason::BetweenProcs)
        .expect("between_procs gap");
    assert_eq!(between.ms, 3_000);

    // Without a restart, an errored exit still leaves a crash gap.
    let mut crashed = lines[..4].to_vec();
    crashed.push(
        TimelineLine::new(Kind::RunEnd, sup, 5, 7_000)
            .dispatch(d)
            .outcome(Outcome::Error),
    );
    let summary = aggregate(&crashed);
    assert!(
        summary
            .unknown
            .iter()
            .any(|u| u.reason == UnknownReason::CrashGap && u.ms == 5_000),
        "{summary:?}"
    );
}

#[test]
fn inactive_writer_is_a_cheap_no_op() {
    let writer = TimelineWriter::default();
    assert!(!writer.active());
    assert_eq!(writer.next_req(), 0);
    assert_eq!(writer.next_turn(), 0);
    let span = writer.span(Phase::Tool, Ids::default(), None);
    assert!(!span.active());
    span.end(Outcome::Ok, Fields::default());
    assert!(writer.flush(), "an inactive writer is trivially drained");
    assert_eq!(writer.dropped(), 0);
}

#[test]
fn tool_name_mapping_covers_the_fixed_enum() {
    for (name, expected) in [
        ("bash", ToolKind::Bash),
        ("read", ToolKind::Read),
        ("write", ToolKind::Write),
        ("edit", ToolKind::Edit),
        ("find", ToolKind::Find),
        ("grep", ToolKind::Grep),
        ("ls", ToolKind::Ls),
        ("agent", ToolKind::Agent),
        ("job_start", ToolKind::JobStart),
        ("job_output", ToolKind::JobOutput),
        ("job_wait", ToolKind::JobWait),
        ("job_cancel", ToolKind::JobCancel),
        ("job_list", ToolKind::JobList),
        ("mcp__server__tool", ToolKind::Mcp),
        ("plugin.thing", ToolKind::External),
    ] {
        assert_eq!(ToolKind::from_tool_name(name), expected, "{name}");
    }
    assert_eq!(ToolKind::Bash.label(), "bash");
}

/// The completed-request marker is cleared on read and ignores `req 0`
/// (outside a worker), so the loop can only name a request that
/// completed during the round it observed.
#[test]
fn completed_request_marker_is_take_once() {
    let _ = take_completed_request();
    request_completed(0);
    assert_eq!(take_completed_request(), None);
    request_completed(4);
    request_completed(5);
    assert_eq!(take_completed_request(), Some(5));
    assert_eq!(take_completed_request(), None);
}

#[test]
fn request_ids_allocate_req_once_and_try_per_attempt() {
    let request = RequestIds { req: 9, try_: 0 };
    assert_eq!(request.ids().req, Some(9));
    assert_eq!(request.ids().try_, Some(0));
    let mut request = request;
    let second = request.retry();
    assert_eq!((second.req, second.try_), (Some(9), Some(1)));
    assert_eq!(request.try_, 1);
    let scoped = request.with(Ids::new().with_turn(3));
    assert_eq!(
        (scoped.req, scoped.try_, scoped.turn),
        (Some(9), Some(1), Some(3))
    );
}

// ---- end-to-end through the hook API (child process + supervisor) ----

/// Set in the re-executed child only, so one `#[test]` can play both the
/// worker (hooks through `global()`, which adopts `PROC_ENV` /
/// `DISPATCH_ENV`) and the supervisor (`for_dir`).
const CHILD_SIDE: &str = "NANOPI_TIMELINE_TEST_CHILD";

/// A synthetic worker turn written exactly as the hook points write it:
/// `boot` → `turn` → one request with a failed try, a retry wait and a
/// successful retry → one `bash` tool (with an `exec` child and output
/// progress) → one `read` tool that fails.
fn hook_sequence() {
    let millis = |n: u64| std::thread::sleep(Duration::from_millis(n));
    boot();
    let turn = next_turn();
    let turn_ids = Ids::new().with_turn(turn);
    let turn_span = span(Phase::Turn, turn_ids);

    // ── provider: one request, two tries ─────────────────────────
    let mut request = RequestIds::next();
    let request_span = span(Phase::Request, request.with(turn_ids));
    // try 0: headers arrived, but the response was a 429.
    let failed_headers = span(Phase::Headers, request.with(turn_ids));
    millis(5);
    failed_headers.end(
        Outcome::Ok,
        Fields {
            status: Some(429),
            ..Fields::default()
        },
    );
    // The retry wait carries the failing try's diagnostic (exactly what
    // `provider::timeline::retry_wait` writes).
    let wait = span(Phase::RetryWait, request.with(turn_ids));
    millis(10);
    wait.end(
        Outcome::Ok,
        Fields {
            wait_ms: Some(10),
            status: Some(429),
            ..Fields::default()
        },
    );
    request.retry();
    // try 1: headers, body with progress, and the request recovered.
    let headers = span(Phase::Headers, request.with(turn_ids));
    millis(5);
    headers.end(
        Outcome::Ok,
        Fields {
            status: Some(200),
            ..Fields::default()
        },
    );
    let body = span(Phase::Body, request.with(turn_ids));
    millis(15);
    progress(
        &body,
        Fields {
            bytes: Some(48 * 1024),
            ..Fields::default()
        },
    );
    body.end(
        Outcome::Ok,
        Fields {
            bytes: Some(48 * 1024),
            ..Fields::default()
        },
    );
    recovered(request.req, request.try_);
    request_span.ok();

    // ── agent loop: one batch, two tools ─────────────────────────
    let batch = next_batch();
    let bash_ids = Ids::new()
        .with_turn(turn)
        .with_tool_call(next_call(), batch);
    let bash = span_tool(Phase::Tool, bash_ids, ToolKind::Bash);
    let exec = span_tool(Phase::Exec, bash_ids, ToolKind::Bash);
    millis(20);
    progress(
        &bash,
        Fields {
            out_bytes: Some(1024),
            ..Fields::default()
        },
    );
    exec.ok();
    bash.end(
        Outcome::Ok,
        Fields {
            out_bytes: Some(1024),
            ..Fields::default()
        },
    );

    let read_ids = Ids::new()
        .with_turn(turn)
        .with_tool_call(next_call(), batch);
    let read = span_tool(Phase::Tool, read_ids, ToolKind::Read);
    millis(5);
    read.failed(Fields::default());
    millis(5);
    turn_span.ok();
    assert!(
        drain_bounded(&TimelineWriter::global()),
        "child writer drained"
    );
}

/// Two processes, one journal: the supervisor's `run_start` / `queue` /
/// `startup` / `proc_start` / `proc_exit` / `run_end` around a child that
/// writes through the hook API. The reducer must reconcile the result.
#[test]
fn hooks_provider_and_tool_sequence_aggregates_and_reconciles() {
    if std::env::var_os(CHILD_SIDE).is_some() {
        hook_sequence();
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let supervisor = TimelineWriter::for_dir(dir.path());
    let dispatch = supervisor.begin_run();

    // Queue: the permit wait before the child exists.
    let queue_from = mono_now();
    std::thread::sleep(Duration::from_millis(5));
    let ids = Ids::new().with_dispatch(dispatch);
    supervisor.complete_span(
        Phase::Queue,
        ids,
        queue_from,
        mono_now(),
        Outcome::Ok,
        Fields::default(),
    );

    let child = Id::random();
    // The supervisor writes the process boundary before spawning, exactly
    // as `run_body` does.
    supervisor.proc_start(dispatch, child, 1, 0);
    let startup_from = mono_now();
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "agent::worker_timeline::tests::hooks_provider_and_tool_sequence_aggregates_and_reconciles", "--nocapture"])
        .env(DIR_ENV, dir.path())
        .env(CHILD_SIDE, "1")
        .env(PROC_ENV, child.to_hex())
        .env(DISPATCH_ENV, dispatch.to_hex())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("child runs");
    assert!(
        status.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    // The child adopted the identity the supervisor handed over, so the
    // `proc_start`/`proc_exit` pair is the child's own key.
    supervisor.complete_span(
        Phase::Startup,
        ids,
        startup_from,
        mono_now(),
        Outcome::Ok,
        Fields::default(),
    );
    let merge_from = mono_now();
    std::thread::sleep(Duration::from_millis(5));
    supervisor.complete_span(
        Phase::Merge,
        ids,
        merge_from,
        mono_now(),
        Outcome::Ok,
        Fields::default(),
    );
    supervisor.proc_exit(dispatch, child, Outcome::Ok, Some(0));
    supervisor.end_run(dispatch, Outcome::Ok);
    assert!(drain_bounded(&supervisor), "supervisor writer drained");

    let lines = read_lines(dir.path());
    let summary = aggregate(&lines);

    // Reconciled: every millisecond of the dispatch is a bucket or unknown.
    assert!(summary.reconciled(), "{summary:?}");
    assert_eq!(
        summary.wall.total_ms() + summary.unknown_ms,
        summary.elapsed_ms
    );
    assert_eq!(summary.elapsed_ms, summary.coverage_ms);
    assert_eq!(summary.data_quality, DataQuality::Complete, "{summary:?}");
    assert_eq!(summary.counts.dropped, 0);

    // Both sides of one execution landed in the same dispatch.
    assert_eq!(summary.dispatch, Some(dispatch));
    assert_eq!(summary.counts.procs, 1, "one child process");
    assert!(
        lines.iter().any(|l| l.proc == child && l.k == Kind::Boot),
        "child adopted PROC_ENV"
    );
    let strays: Vec<&TimelineLine> = lines
        .iter()
        .filter(|l| l.k != Kind::RunStart && l.k != Kind::RunEnd && l.dispatch != Some(dispatch))
        .collect();
    assert!(
        strays.is_empty(),
        "every line belongs to the dispatch: {strays:#?}"
    );

    // The provider sequence is split exactly as the design's buckets are.
    assert!(summary.wall.headers_ms > 0, "{summary:?}");
    assert!(summary.wall.body_ms > 0, "{summary:?}");
    assert!(summary.wall.retry_wait_ms >= 10, "{summary:?}");
    assert_eq!(summary.counts.requests, 1);
    assert_eq!(summary.counts.retries, 1);
    assert_eq!(summary.failed_tries.len(), 1);
    assert_eq!(summary.failed_tries[0].status, Some(429));
    assert!(summary.failed_tries[0].wait_ms >= 10);

    // ... and the tools.
    assert_eq!(summary.counts.tools, 2);
    assert_eq!(summary.counts.turns, 1);
    assert!(summary.wall.tool_ms >= 25, "{summary:?}");
    assert!(summary.tools.cumulative_ms >= summary.wall.tool_ms);
    assert_eq!(summary.tools.groups.len(), 2);
    assert!(summary
        .tools
        .groups
        .iter()
        .any(|g| g.tool == ToolKind::Bash && g.spans == 1));
    assert!(summary
        .tools
        .groups
        .iter()
        .any(|g| g.tool == ToolKind::Read));
    assert_eq!(
        summary.tools.batches.len(),
        1,
        "one batch number for the batch"
    );
    let bash = summary
        .top
        .iter()
        .find(|t| t.tool == Some(ToolKind::Bash))
        .expect("the bash tool is among the longest spans");
    assert_eq!(bash.call, Some(1));
    assert_eq!(bash.batch, Some(1));
    assert_eq!(bash.out_bytes, Some(1024));

    // Supervisor stages are accounted, not unknown.
    assert!(summary.wall.queue_ms > 0, "{summary:?}");
    assert!(summary.wall.merge_ms > 0, "{summary:?}");

    // The summary cache round-trips and matches the recomputation.
    let cached = crate::agent::worker_timeline::summary(dir.path()).expect("summary written");
    assert_eq!(cached.elapsed_ms, summary.elapsed_ms);
    assert_eq!(cached.wall, summary.wall);
}

#[test]
fn ids_round_trip_as_hex() {
    let id = Id::random();
    let hex = id.to_hex();
    assert_eq!(hex.len(), 32);
    assert_eq!(Id::from_hex(&hex), Some(id));
    assert_eq!(Id::from_hex("zz"), None);
    assert_ne!(id, Id::random());
    assert_eq!(id.short().len(), 4);
}

// ---- post-end id amend (job_* tool spans) ---------------------------

/// The real order a `job_start` then a `job_wait` write: the tool span
/// ends, then `amend_ids` re-writes `begin` for the same id with the job
/// link. Optionally a second job that never ends.
fn post_end_amend_fixture(with_open_job: bool) -> (Vec<TimelineLine>, Id, Id) {
    let proc = id(1);
    let job = id(0x2a);
    let corr = id(0x2b);
    let link = Ids {
        job: Some(job),
        corr: Some(corr),
        ..Ids::default()
    };
    let mut lines = vec![
        TimelineLine::new(Kind::Boot, proc, 0, 0),
        TimelineLine::new(Kind::Begin, proc, 1, 1_000)
            .span(90, Phase::Tool)
            .tool(ToolKind::JobStart)
            .ids(Ids::new().with_tool_call(1, 1)),
        TimelineLine::new(Kind::Begin, proc, 2, 1_100)
            .span(91, Phase::Job)
            .ids(link),
        TimelineLine::new(Kind::End, proc, 3, 1_200)
            .span(90, Phase::Tool)
            .tool(ToolKind::JobStart)
            .outcome(Outcome::Ok)
            .from_mono(1_000),
        TimelineLine::new(Kind::Begin, proc, 4, 1_200)
            .span(90, Phase::Tool)
            .ids(link),
        TimelineLine::new(Kind::Begin, proc, 5, 2_000)
            .span(92, Phase::Tool)
            .tool(ToolKind::JobWait)
            .ids(Ids::new().with_tool_call(2, 2)),
        TimelineLine::new(Kind::End, proc, 6, 5_000)
            .span(91, Phase::Job)
            .ids(link)
            .outcome(Outcome::Ok)
            .from_mono(1_100),
        TimelineLine::new(Kind::End, proc, 7, 5_000)
            .span(92, Phase::Tool)
            .tool(ToolKind::JobWait)
            .outcome(Outcome::Ok)
            .from_mono(2_000),
        TimelineLine::new(Kind::Begin, proc, 8, 5_000)
            .span(92, Phase::Tool)
            .ids(link),
    ];
    if with_open_job {
        let open = Ids {
            job: Some(id(0x3a)),
            corr: Some(id(0x3b)),
            ..Ids::default()
        };
        lines.push(
            TimelineLine::new(Kind::Begin, proc, 9, 6_000)
                .span(93, Phase::Job)
                .ids(open),
        );
    }
    (lines, job, corr)
}

#[test]
fn post_end_amend_does_not_reopen_the_span_in_the_live_track() {
    let (lines, _, _) = post_end_amend_fixture(true);
    let mut track = LiveTrack::default();
    for line in &lines {
        track.observe(line);
    }
    let open: Vec<(u32, Phase)> = track.spans.values().map(|s| (s.id, s.ph)).collect();
    assert_eq!(
        open,
        vec![(93, Phase::Job)],
        "only the job that never ended is live"
    );
    assert_eq!(
        track.counters.tools, 2,
        "an amend is not counted as a new tool call"
    );
    assert_eq!(track.counters.jobs, 2);
    // A re-`begin` while the span is still open still merges (no reset).
    let mut track = LiveTrack::default();
    track.observe(&lines[1]);
    track.observe(
        &TimelineLine::new(Kind::Begin, id(1), 9, 1_050)
            .span(90, Phase::Tool)
            .ids(Ids::new().with_job(id(4), id(5))),
    );
    assert_eq!(track.spans[&90].tool, Some(ToolKind::JobStart));
    assert_eq!(track.spans[&90].since_ms, 1_000);
}

#[test]
fn post_end_amend_merges_the_job_link_into_the_closed_span_on_rebuild() {
    let (lines, job, corr) = post_end_amend_fixture(true);
    let axes = axes(&lines);
    let all = recs(&lines, &axes);
    let spans = rebuild(&all);
    for tool_id in [90u32, 92] {
        let matching: Vec<&Span> = spans.iter().filter(|s| s.id == tool_id).collect();
        assert_eq!(matching.len(), 1, "span {tool_id} is not duplicated");
        let span = matching[0];
        assert!(
            span.closed && span.end.is_some(),
            "span {tool_id} stays closed"
        );
        assert_eq!(span.ph, Phase::Tool);
        assert_eq!(
            (span.job, span.corr),
            (Some(job), Some(corr)),
            "job link kept on {tool_id}"
        );
        assert!(span.tool.is_some(), "the tool label survives the amend");
        assert!(span.call.is_some());
    }
    assert_eq!(
        spans.iter().find(|s| s.id == 90).unwrap().start,
        1_000,
        "original start kept"
    );
    let open: Vec<u32> = spans
        .iter()
        .filter(|s| s.end.is_none())
        .map(|s| s.id)
        .collect();
    assert_eq!(open, vec![93], "only the never-ended job stays open");

    // The live view derived from the journal agrees, 6 minutes later.
    let view = live_view(&lines, 6_000 + 6 * 60_000);
    let active: Vec<(u32, Phase)> = view.active.iter().map(|s| (s.id, s.ph)).collect();
    assert_eq!(active, vec![(93, Phase::Job)], "{:?}", view.active);
    // The aggregate counts each tool once.
    assert_eq!(aggregate(&lines).counts.tools, 2);
}

// ---- system-one fields -----------------------------------------------

#[test]
fn request_end_carries_token_usage_and_tool_end_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let writer = TimelineWriter::for_tests(dir.path(), Caps::default());
    let usage = crate::event::Usage {
        input_tokens: 1200,
        output_tokens: 80,
        cache_read_tokens: 1000,
        cache_write_tokens: 0,
        cache_sample: None,
    };
    writer
        .span(Phase::Request, Ids::default().with_request(1, 0), None)
        .end(Outcome::Ok, Fields::usage(&usage));
    writer
        .span(
            Phase::Tool,
            Ids::default().with_tool_call(1, 1),
            Some(ToolKind::Bash),
        )
        .end(
            Outcome::Error,
            Fields {
                exit_code: Some(2),
                ..Fields::default()
            },
        );
    assert!(drain_bounded(&writer));

    let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
    let ends: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|v| v["k"] == "end")
        .collect();
    let req = ends.iter().find(|v| v["ph"] == "request").unwrap();
    assert_eq!(req["in_tok"], 1200);
    assert_eq!(req["out_tok"], 80);
    assert_eq!(req["cache_read_tok"], 1000);
    assert!(req.get("cache_write_tok").is_none(), "zero is not written");
    let tool = ends.iter().find(|v| v["ph"] == "tool").unwrap();
    assert_eq!(tool["exit_code"], 2);
    assert!(tool.get("in_tok").is_none());

    let lines = read_lines(dir.path());
    let req = lines
        .iter()
        .find(|l| l.k == Kind::End && l.ph == Some(Phase::Request))
        .unwrap();
    assert_eq!(req.in_tok, Some(1200));
    assert_eq!(req.cache_write_tok, None);
}

#[test]
fn old_lines_without_token_fields_still_parse() {
    let old = r#"{"v":1,"seq":3,"proc":"00000000000000000000000000000001","at":5,"mono":5,"k":"end","id":0,"ph":"request","req":1,"outcome":"ok"}"#;
    let line: TimelineLine = serde_json::from_str(old).unwrap();
    assert_eq!(line.in_tok, None);
    assert_eq!(line.out_tok, None);
    assert_eq!(line.exit_code, None);
    let back = serde_json::to_string(&line).unwrap();
    assert!(!back.contains("_tok"));
}

/// Exit must not cut a snapshot replace in half: once `close_within`
/// returns, `timeline.live` is in place and is never rewritten.
#[test]
fn close_finishes_the_snapshot_and_leaves_no_temporary_file() {
    let dir = tempfile::tempdir().unwrap();
    let worker =
        TimelineWriter::start_seeded(dir.path().to_path_buf(), Caps::default(), None, true);
    worker.boot();
    assert!(worker.close_within(Duration::from_secs(10)));
    assert!(dir.path().join(LIVE_FILE).exists());
    let writes = || {
        let inner = worker.inner.as_ref().unwrap();
        inner.live_writes.load(Ordering::Relaxed)
    };
    let before = writes();
    std::thread::sleep(Duration::from_millis(1100));
    worker.boot();
    drain(&worker);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(writes(), before);
    for entry in fs::read_dir(dir.path()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(!name.ends_with(".tmp"), "{name}");
    }
}
