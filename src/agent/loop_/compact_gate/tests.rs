//! Offline regressions: distinguish actual requests from an append decline.

use std::sync::{Arc, Mutex};

use super::*;
use crate::agent::build::SkillLoadPolicy;
use crate::agent::compact::PRIOR_SUMMARY_PREFIX;
use crate::agent::permission::PermissionGate;
use crate::agent::prompt_override::PromptOverrides;
use crate::event::FinishReason;
use crate::session::{self, SessionEntry};
use crate::tool::ToolRegistry;

const WIDE: &str = "qwen3-omni-flash";
const SMALL: &str = "qwen2-5-math-72b-instruct";
const PROMPT: &str = "ordinary request";
const SUMMARY: &str = "## Constraints & Preferences\n- Constraint: fixture-only sentinel";
use crate::agent::compact_metrics::{self as metrics, Outcome};
type Calls = Arc<Mutex<Vec<&'static str>>>;

struct Fake {
    calls: Calls,
    append: Option<bool>,
    window: Option<u32>,
    fail_summary: bool,
    /// Serialized message lists of every request, as the provider saw them.
    seen: Arc<Mutex<Vec<String>>>,
    /// Hold the summary request until notified (idle-yield regression).
    hold: Option<Arc<tokio::sync::Notify>>,
}

impl Fake {
    fn new(calls: &Calls, model: &str) -> Self {
        Self {
            calls: calls.clone(),
            append: None,
            window: crate::models::context_window(model),
            fail_summary: false,
            seen: Default::default(),
            hold: None,
        }
    }
}

async fn reply(tx: mpsc::Sender<AgentEvent>, text: &str) -> Usage {
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
        cache_read_tokens: 4,
        cache_sample: Some(crate::event::CacheSample { hits: 4, input: 10 }),
        ..Default::default()
    };
    tx.send(AgentEvent::TextDelta {
        content_index: 0,
        text: text.into(),
    })
    .await
    .unwrap();
    tx.send(AgentEvent::Done {
        finish_reason: FinishReason::Stop,
        usage: usage.clone(),
    })
    .await
    .unwrap();
    usage
}

#[async_trait::async_trait]
impl Provider for Fake {
    fn id(&self) -> &'static str {
        "gate-fake"
    }

    async fn stream_prefix_append(
        &self,
        base: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        let Some(succeed) = self.append else {
            return Ok(None);
        };
        assert!(!exceeds(
            base.estimate_chars() + instruction.len(),
            self.window
        ));
        self.calls.lock().unwrap().push("old-append");
        assert_eq!(base.system.as_deref(), Some("old system"));
        assert_eq!(base.messages.len(), 2);
        if !succeed {
            return Err("sent append failed".into());
        }
        Ok(Some(reply(tx, SUMMARY).await))
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        assert!(
            !exceeds(ctx.estimate_chars(), self.window),
            "sent a known oversized request"
        );
        self.seen
            .lock()
            .unwrap()
            .push(serde_json::to_string(&ctx.messages).unwrap());
        if ctx.flatten_range(0, ctx.messages.len()).contains(PROMPT) {
            self.calls.lock().unwrap().push("ordinary");
            return Ok(reply(tx, "answer").await);
        }
        self.calls.lock().unwrap().push("summary");
        if let Some(hold) = &self.hold {
            hold.notified().await;
        }
        if self.fail_summary {
            return Err("sent summary failed".into());
        }
        Ok(reply(tx, SUMMARY).await)
    }
}

fn session_fixture(
    head: usize,
    tail: usize,
    calls: &Calls,
    resume: bool,
) -> (Agent, crate::ScratchPath) {
    let dir = crate::ScratchPath::dir("nanopi-gate-");
    let path = dir.join("session.jsonl");
    session::open_or_create_at(&path, &dir, "", "").unwrap();
    for (role, content) in [
        (
            "user",
            format!("Constraint: fixture-only sentinel\n{}", "x".repeat(head)),
        ),
        ("assistant", "y".repeat(tail)),
    ] {
        session::append_entry(
            &path,
            &SessionEntry::Message {
                id: crate::util::uuid::v7().to_string(),
                timestamp: crate::util::time::now_iso8601(),
                role: role.into(),
                content,
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
    let mut agent = Agent::load_session(&path, &dir).unwrap();
    if resume {
        hydrate(&mut agent, Fake::new(calls, WIDE));
    } else {
        agent.provider = Box::new(Fake::new(calls, WIDE));
        agent.model = WIDE.into();
    }
    agent.compact_gate.metrics_path = Some(metrics::metrics_path(&dir));
    // Fixtures are far below the default size gate; tests of the gate
    // itself set their own threshold.
    agent.compact_gate.resume_min_tokens = Some(0);
    (agent, dir)
}

fn hydrate(agent: &mut Agent, fake: Fake) {
    agent.set_system_base("old system".into());
    agent.hydrate_resumed(
        Box::new(fake),
        ToolRegistry::standard(),
        PermissionGate::from_cli(false, None),
        Default::default(),
        WIDE.into(),
        String::new(),
        String::new(),
        SkillLoadPolicy {
            no_discovery: true,
            ..Default::default()
        },
        true,
        PromptOverrides::default(),
        &[],
    );
}

fn switch(agent: &mut Agent, model: &str, fake: Fake) {
    let old = std::mem::replace(&mut agent.provider, Box::new(fake));
    agent.compact_gate.arm_model_switch(
        ("account", &agent.model),
        ("account", model),
        old,
        &agent.context,
    );
    agent.model = model.into();
}

fn snapshot(agent: &Agent) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(&agent.session_path).unwrap(),
        serde_json::to_vec(&agent.context.messages).unwrap(),
    )
}

fn checkpoints(agent: &Agent) -> usize {
    session::read_session(&agent.session_path)
        .unwrap()
        .1
        .iter()
        .filter(|e| matches!(e, SessionEntry::Checkpoint { .. }))
        .count()
}

async fn check(agent: &mut Agent) -> Result<Eligibility, AgentError> {
    let mut gate = std::mem::take(&mut agent.compact_gate);
    let result = gate.check(agent, PROMPT, None).await;
    agent.compact_gate = gate;
    result
}

async fn turn(agent: &mut Agent) -> Result<String, AgentError> {
    let (tx, mut rx) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let result = agent.run_turn(PROMPT, &tx, None, None).await;
    drop(tx);
    drain.await.unwrap();
    result
}

fn tail() -> usize {
    KEEP_RECENT_TOKENS * CHARS_PER_TOKEN_ESTIMATE
}

#[tokio::test]
async fn short_resume_does_not_send_or_write() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(12, 16, &calls, true);
    let before = snapshot(&agent);
    assert_eq!(
        check(&mut agent).await.unwrap(),
        Eligibility::Skipped { reason: "short" }
    );
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(snapshot(&agent), before);
    let rows = metrics::read_rows(&_dir, None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0.outcome, Outcome::Skipped);
    assert_eq!(rows[0].0.reason, "short");
    assert!(rows[0].0.summary.is_none());
    assert!(rows[0].1.is_none());
}

#[tokio::test]
async fn long_resume_summarizes_once_before_the_first_turn() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["summary", "ordinary"]);
    assert_eq!(checkpoints(&agent), 1);
    let rows = metrics::read_rows(&_dir, None);
    assert_eq!(rows.len(), 1);
    let (pass, next) = &rows[0];
    assert_eq!(pass.outcome, Outcome::Committed);
    assert_eq!(
        pass.retention,
        Some(metrics::ConstraintRetention {
            exact: 1,
            explicit: 1
        })
    );
    let summary = pass.summary.as_ref().unwrap();
    assert!(!summary.same_prefix_path);
    assert_eq!(summary.usage.as_ref().unwrap().input_tokens, 10);
    let next = next.as_ref().unwrap();
    assert_eq!(next.rounds.len(), 1);
    assert!(next.rounds[0].prompt_chars > PROMPT.len());
    assert_eq!(
        next.rounds[0]
            .usage
            .as_ref()
            .unwrap()
            .cache_sample
            .unwrap()
            .hits,
        4
    );
    assert!(!std::fs::read_to_string(metrics::metrics_path(&_dir))
        .unwrap()
        .contains("fixture-only sentinel"));
    let display = crate::stats::compaction_lines(Some(&_dir), None).join("\n");
    assert!(display.contains("40.0% (4/10 hit, 6 miss)"));
    assert!(display.contains("Total: in=20 out=4 tokens"));
    assert!(display.contains("Retained explicit labels (exact lines): 1/1"));
}

#[tokio::test]
async fn repeated_resume_without_growth_is_request_free_after_reload() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
    assert!(matches!(
        check(&mut agent).await.unwrap(),
        Eligibility::Committed { .. }
    ));
    let mut reloaded = Agent::load_session(&agent.session_path, &agent.cwd).unwrap();
    hydrate(&mut reloaded, Fake::new(&calls, WIDE));
    reloaded.compact_gate.resume_min_tokens = Some(0);
    let before = snapshot(&reloaded);
    assert_eq!(
        check(&mut reloaded).await.unwrap(),
        Eligibility::Skipped {
            reason: "no-growth"
        }
    );
    assert_eq!(*calls.lock().unwrap(), ["summary"]);
    assert_eq!(snapshot(&reloaded), before);
}

#[tokio::test]
async fn overlapping_resume_and_switch_use_old_prefix_once() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
    hydrate(
        &mut agent,
        Fake {
            append: Some(true),
            ..Fake::new(&calls, WIDE)
        },
    );
    switch(&mut agent, "qwen-max", Fake::new(&calls, "qwen-max"));
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["old-append", "ordinary"]);
    assert_eq!(checkpoints(&agent), 1);
    let rows = metrics::read_rows(&_dir, None);
    assert_eq!(rows.len(), 1);
    let summary = rows[0].0.summary.as_ref().unwrap();
    assert!(summary.same_prefix_path);
    assert_eq!(summary.model, WIDE);
    assert_eq!(rows[0].1.as_ref().unwrap().model, "qwen-max");
}

#[tokio::test]
async fn same_model_or_worker_only_changes_do_not_arm_the_gate() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, false);
    // Worker refreshes can replace tools/system, but never apply a new
    // orchestrator endpoint. Same-endpoint reselection is also inert.
    agent.set_system_base("new worker roster".into());
    switch(&mut agent, WIDE, Fake::new(&calls, WIDE));
    assert!(!agent.compact_gate.is_pending());
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["ordinary"]);
    assert_eq!(checkpoints(&agent), 0);
}

#[tokio::test]
async fn sent_append_failure_preserves_history_and_never_falls_back_or_retries() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
    hydrate(
        &mut agent,
        Fake {
            append: Some(false),
            ..Fake::new(&calls, WIDE)
        },
    );
    switch(&mut agent, "qwen-max", Fake::new(&calls, "qwen-max"));
    let before = snapshot(&agent);
    assert_eq!(
        check(&mut agent).await.unwrap(),
        Eligibility::Failed {
            reason: "attempt-failed"
        }
    );
    agent.compact_gate.arm_resume();
    assert_eq!(
        check(&mut agent).await.unwrap(),
        Eligibility::Skipped {
            reason: "already-checked"
        }
    );
    assert_eq!(*calls.lock().unwrap(), ["old-append"]);
    assert_eq!(snapshot(&agent), before);
    let rows = metrics::read_rows(&_dir, None);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0.outcome, Outcome::Failed);
    assert_eq!(rows[0].0.reason, "attempt-failed");
    assert!(rows[0].0.summary.as_ref().unwrap().usage.is_none());
    assert_eq!(rows[1].0.outcome, Outcome::Skipped);
}

#[tokio::test]
async fn failed_summary_and_oversized_tail_block_turn_without_truncation() {
    for fail_summary in [false, true] {
        let calls = Calls::default();
        let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
        switch(
            &mut agent,
            SMALL,
            Fake {
                fail_summary,
                ..Fake::new(&calls, SMALL)
            },
        );
        let before = snapshot(&agent);
        for _ in 0..2 {
            assert!(matches!(
                turn(&mut agent).await,
                Err(AgentError::OverWindow {
                    window: Some(4096),
                    ..
                })
            ));
        }
        assert_eq!(*calls.lock().unwrap(), ["summary"]);
        let rows = metrics::read_rows(&_dir, None);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|(row, next)| row.over_window && next.is_none()));
        if fail_summary {
            assert_eq!(snapshot(&agent), before);
        } else {
            assert_eq!(checkpoints(&agent), 1);
            assert!(agent
                .context
                .flatten_range(0, 1)
                .contains(PRIOR_SUMMARY_PREFIX));
            assert!(agent
                .context
                .flatten_range(1, 2)
                .contains(&"y".repeat(tail())));
            assert!(std::fs::read(&agent.session_path)
                .unwrap()
                .starts_with(&before.0));
        }
    }
}

#[tokio::test]
async fn oversized_summary_prompt_is_not_sent() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(tail(), tail(), &calls, true);
    switch(&mut agent, SMALL, Fake::new(&calls, SMALL));
    let before = snapshot(&agent);
    assert!(matches!(
        turn(&mut agent).await,
        Err(AgentError::OverWindow { .. })
    ));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(snapshot(&agent), before);
}

// ── ISSUE #5: idle compaction ────────────────────────────────────────

/// Above the in-turn threshold of `WIDE` (65 536 window, 16 384 reserve),
/// with a legal boundary and a head whose summary request still fits.
const IDLE_HEAD: usize = 130_000;

fn idle_fixture(calls: &Calls) -> (Agent, crate::ScratchPath) {
    session_fixture(IDLE_HEAD, tail(), calls, false)
}

fn idle_rows(dir: &std::path::Path) -> Vec<(Outcome, String)> {
    metrics::read_rows(dir, None)
        .into_iter()
        .filter(|(row, _)| row.trigger == "idle")
        .map(|(row, _)| (row.outcome, row.reason))
        .collect()
}

fn session_timestamps(agent: &Agent) -> Vec<String> {
    session::read_session(&agent.session_path)
        .unwrap()
        .1
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Message { timestamp, .. } => Some(timestamp.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn idle_precheck_below_threshold_or_without_budget_sends_nothing() {
    let calls = Calls::default();
    let (mut small, dir) = session_fixture(4000, tail(), &calls, false);
    let before = snapshot(&small);
    assert_eq!(small.idle_compact_precheck(true), Err("below-threshold"));
    assert_eq!(snapshot(&small), before);

    let (mut big, dir2) = idle_fixture(&calls);
    let before = snapshot(&big);
    assert_eq!(big.idle_compact_precheck(false), Err("no-budget"));
    // An armed resume gate owns the next compaction.
    let (mut resumed, _dir3) = session_fixture(IDLE_HEAD, tail(), &calls, true);
    assert_eq!(resumed.idle_compact_precheck(true), Err("gate-pending"));

    assert!(calls.lock().unwrap().is_empty(), "zero provider requests");
    assert_eq!(snapshot(&big), before);
    assert_eq!(
        idle_rows(&dir),
        [(Outcome::Skipped, "below-threshold".into())]
    );
    assert_eq!(idle_rows(&dir2), [(Outcome::Skipped, "no-budget".into())]);
}

#[tokio::test]
async fn idle_pass_commits_once_per_version_and_never_sends_timestamps() {
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    let fake = Fake::new(&calls, WIDE);
    let seen = fake.seen.clone();
    agent.provider = Box::new(fake);
    let stamps = session_timestamps(&agent);
    assert!(!stamps.is_empty());

    assert_eq!(agent.idle_compact_precheck(true), Ok(()));
    assert!(agent.idle_compact_now(Default::default()).await);
    assert_eq!(checkpoints(&agent), 1);
    // Same version: neither the precheck nor a reload re-summarizes.
    assert_eq!(agent.idle_compact_precheck(true), Err("already-checked"));
    let mut reloaded = Agent::load_session(&agent.session_path, &agent.cwd).unwrap();
    reloaded.provider = Box::new(Fake::new(&calls, WIDE));
    reloaded.compact_gate.metrics_path = Some(metrics::metrics_path(&dir));
    assert!(reloaded.idle_compact_precheck(true).is_err());
    assert_eq!(*calls.lock().unwrap(), ["summary"]);

    // The next ordinary turn follows the compacted history.
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["summary", "ordinary"]);
    let sent = seen.lock().unwrap().join("\n");
    for stamp in session_timestamps(&agent) {
        assert!(
            !sent.contains(&stamp),
            "timestamp {stamp} reached the provider"
        );
    }
    assert!(!sent.contains("timestamp"));
    assert!(!sent.contains("last_activity"));
    let rows = idle_rows(&dir);
    assert_eq!(rows[0], (Outcome::Committed, "checkpoint-committed".into()));
    assert_eq!(rows[1], (Outcome::Skipped, "already-checked".into()));
}

#[tokio::test]
async fn idle_pass_yields_to_user_input_without_touching_history() {
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    let hold = Arc::new(tokio::sync::Notify::new());
    agent.provider = Box::new(Fake {
        hold: Some(hold.clone()),
        ..Fake::new(&calls, WIDE)
    });
    assert_eq!(agent.idle_compact_precheck(true), Ok(()));
    // After the precheck: its local attempt marker is not history.
    let before = snapshot(&agent);
    let token = tokio_util::sync::CancellationToken::new();
    let user = token.clone();
    let watch = calls.clone();
    let (ran, ()) = tokio::join!(agent.idle_compact_now(token), async move {
        while watch.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        user.cancel(); // the user submits mid-summary
    });
    assert!(!ran);
    assert_eq!(snapshot(&agent), before, "history unchanged");
    assert_eq!(checkpoints(&agent), 0);

    // The user's message then runs verbatim after the yielded pass.
    agent.provider = Box::new(Fake::new(&calls, WIDE));
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    let last_user = agent
        .context
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            crate::agent::context::ContextMessage::User { content } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(matches!(&last_user[..],
        [crate::agent::context::ContentBlock::Text { text }] if text == PROMPT));
    assert!(idle_rows(&dir).contains(&(Outcome::Skipped, "user-input".into())));
}

fn idle_markers(agent: &Agent) -> Vec<u64> {
    session::read_session(&agent.session_path)
        .unwrap()
        .1
        .iter()
        .filter_map(|e| match e {
            SessionEntry::IdleCompactAttempt { version, .. } => Some(*version),
            _ => None,
        })
        .collect()
}

fn reload(agent: &Agent, calls: &Calls, dir: &std::path::Path) -> Agent {
    let mut reloaded = Agent::load_session(&agent.session_path, &agent.cwd).unwrap();
    reloaded.provider = Box::new(Fake::new(calls, WIDE));
    reloaded.model = WIDE.into();
    reloaded.compact_gate.metrics_path = Some(metrics::metrics_path(dir));
    reloaded
}

#[tokio::test]
async fn failed_or_cancelled_idle_version_is_request_free_after_reload() {
    // Failed attempt.
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    agent.provider = Box::new(Fake {
        fail_summary: true,
        ..Fake::new(&calls, WIDE)
    });
    assert_eq!(agent.idle_compact_precheck(true), Ok(()));
    assert!(!agent.idle_compact_now(Default::default()).await);
    assert_eq!(checkpoints(&agent), 0);
    assert_eq!(
        idle_markers(&agent).len(),
        1,
        "one marker per attempted version"
    );
    let mut reloaded = reload(&agent, &calls, &dir);
    assert_eq!(reloaded.idle_compact_precheck(true), Err("already-checked"));
    assert!(reloaded.compact_gate.last_activity().is_some());
    assert_eq!(
        *calls.lock().unwrap(),
        ["summary"],
        "zero requests on reload"
    );
    // The marker is local metadata: replay leaves the context unchanged.
    assert_eq!(
        serde_json::to_vec(&reloaded.context.messages).unwrap(),
        serde_json::to_vec(&agent.context.messages).unwrap()
    );
    // Re-checking the same version writes nothing more.
    assert_eq!(idle_markers(&reloaded).len(), 1);

    // Cancelled attempt (the user typed mid-summary).
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    let hold = Arc::new(tokio::sync::Notify::new());
    agent.provider = Box::new(Fake {
        hold: Some(hold.clone()),
        ..Fake::new(&calls, WIDE)
    });
    assert_eq!(agent.idle_compact_precheck(true), Ok(()));
    let token = tokio_util::sync::CancellationToken::new();
    let user = token.clone();
    let watch = calls.clone();
    let (ran, ()) = tokio::join!(agent.idle_compact_now(token), async move {
        while watch.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        user.cancel();
    });
    assert!(!ran);
    let mut reloaded = reload(&agent, &calls, &dir);
    assert_eq!(reloaded.idle_compact_precheck(true), Err("already-checked"));
    assert_eq!(*calls.lock().unwrap(), ["summary"]);
}

#[tokio::test]
async fn idle_marker_never_reaches_the_provider_and_skips_write_nothing() {
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    // A request-free skip (as with the experiment off) adds no entry.
    assert_eq!(agent.idle_compact_precheck(false), Err("no-budget"));
    assert!(idle_markers(&agent).is_empty());
    agent.compact_gate.idle_checked = None;

    assert_eq!(agent.idle_compact_precheck(true), Ok(()));
    assert!(agent.idle_compact_now(Default::default()).await);
    let markers = idle_markers(&agent);
    assert_eq!(markers.len(), 2, "attempted and committed versions");

    let mut reloaded = reload(&agent, &calls, &dir);
    let fake = Fake::new(&calls, WIDE);
    let seen = fake.seen.clone();
    reloaded.provider = Box::new(fake);
    assert!(reloaded.idle_compact_precheck(true).is_err());
    assert_eq!(turn(&mut reloaded).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["summary", "ordinary"]);
    let sent = seen.lock().unwrap().join("\n");
    assert!(!sent.contains("idle_compact_attempt"));
    assert!(!sent.contains("timestamp"));
    for v in markers {
        assert!(
            !sent.contains(&v.to_string()),
            "version {v} reached the provider"
        );
    }
}

// ── Cross-restart re-compaction (user report: /compact, quit, --continue) ──

/// Append one persisted user/assistant exchange, as a real turn would.
fn append_exchange(agent: &Agent, answer_chars: usize) {
    for (role, content) in [
        ("user", "follow-up".to_string()),
        ("assistant", "z".repeat(answer_chars)),
    ] {
        session::append_entry(
            &agent.session_path,
            &SessionEntry::Message {
                id: crate::util::uuid::v7().to_string(),
                timestamp: crate::util::time::now_iso8601(),
                role: role.into(),
                content,
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
}

/// `--continue`: replay the JSONL, hydrate (arms the resume gate).
fn resume(agent: &Agent, calls: &Calls, dir: &std::path::Path) -> Agent {
    let mut reloaded = Agent::load_session(&agent.session_path, &agent.cwd).unwrap();
    hydrate(&mut reloaded, Fake::new(calls, WIDE));
    reloaded.compact_gate.metrics_path = Some(metrics::metrics_path(dir));
    reloaded.compact_gate.resume_min_tokens = Some(0);
    reloaded
}

#[tokio::test]
async fn manual_compact_then_short_growth_is_not_recompacted_after_restart() {
    let calls = Calls::default();
    let (mut agent, dir) = session_fixture(4000, tail(), &calls, false);
    assert!(agent.compact_now(None, "manual").await);
    assert_eq!(checkpoints(&agent), 1);
    // One more exchange after /compact, then quit and `--continue`.
    append_exchange(&agent, tail());
    let mut resumed = resume(&agent, &calls, &dir);
    assert!(resumed.compact_gate.is_pending());
    let before = snapshot(&resumed);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Skipped {
            reason: "recent-compact"
        }
    );
    assert_eq!(*calls.lock().unwrap(), ["summary"], "no second summary");
    assert_eq!(snapshot(&resumed), before);
    let last = metrics::read_rows(&dir, None).pop_back().unwrap().0;
    assert_eq!(
        (last.outcome, last.reason.as_str()),
        (Outcome::Skipped, "recent-compact")
    );
}

#[tokio::test]
async fn four_new_user_turns_after_compact_allow_the_resume_pass() {
    let calls = Calls::default();
    let (mut agent, dir) = session_fixture(4000, tail(), &calls, true);
    assert!(matches!(
        check(&mut agent).await.unwrap(),
        Eligibility::Committed { .. }
    ));
    for _ in 0..MIN_NEW_USER_TURNS - 1 {
        append_exchange(&agent, tail() / 3);
    }
    let mut resumed = resume(&agent, &calls, &dir);
    assert_eq!(user_turns_since_summary(&resumed.context), 3);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Skipped {
            reason: "recent-compact"
        }
    );
    append_exchange(&agent, tail() / 3);
    let mut resumed = resume(&agent, &calls, &dir);
    assert_eq!(user_turns_since_summary(&resumed.context), 4);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Committed { reason: "resume" }
    );
    assert_eq!(*calls.lock().unwrap(), ["summary", "summary"]);
}

#[tokio::test]
async fn safety_compaction_ignores_the_recent_compact_gate() {
    let calls = Calls::default();
    let (mut agent, dir) = session_fixture(4000, tail(), &calls, false);
    assert!(agent.compact_now(None, "manual").await);
    // One new turn, but the context is now past the near-window threshold.
    append_exchange(&agent, IDLE_HEAD + tail());
    let mut resumed = resume(&agent, &calls, &dir);
    assert_eq!(user_turns_since_summary(&resumed.context), 1);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Committed { reason: "safety" }
    );
}

#[tokio::test]
async fn auto_compact_off_keeps_only_threshold_and_manual_compaction() {
    let calls = Calls::default();
    let (mut agent, dir) = idle_fixture(&calls);
    agent.compact_gate.auto_compact = Some(false);
    assert!(!agent.compact_gate.auto_compact());
    // Resume and model switch never arm the gate.
    agent.compact_gate.arm_resume();
    switch(&mut agent, "qwen-max", Fake::new(&calls, WIDE));
    assert!(!agent.compact_gate.is_pending());
    // Idle compaction is off too, request-free, with a visible reason.
    assert_eq!(agent.idle_compact_precheck(true), Err("auto-compact-off"));
    assert_eq!(
        idle_rows(&dir),
        [(Outcome::Skipped, "auto-compact-off".into())]
    );
    assert!(calls.lock().unwrap().is_empty());
    // The original near-window safety compaction still runs in the turn.
    agent.model = WIDE.into();
    agent.provider = Box::new(Fake::new(&calls, WIDE));
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["summary", "ordinary"]);
    assert_eq!(checkpoints(&agent), 1);
    // And a manual /compact still works.
    append_exchange(&agent, tail());
    let mut resumed = resume(&agent, &calls, &dir);
    resumed.compact_gate.auto_compact = Some(false);
    assert!(resumed.compact_now(None, "manual").await);
}

#[tokio::test]
async fn auto_compact_on_resume_arms_the_gate_by_default() {
    let mut gate = CompactGate::new();
    assert!(gate.auto_compact(), "default on");
    gate.arm_resume();
    assert!(gate.is_pending());
}

// ── Human turns only, and a size floor for resume / model switch ──

/// Append a user-role message (human or notice) and an assistant reply.
fn append_user(agent: &Agent, user: &str, answer_chars: usize) {
    for (role, content) in [
        ("user", user.to_string()),
        ("assistant", "z".repeat(answer_chars)),
    ] {
        session::append_entry(
            &agent.session_path,
            &SessionEntry::Message {
                id: crate::util::uuid::v7().to_string(),
                timestamp: crate::util::time::now_iso8601(),
                role: role.into(),
                content,
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
}

const NOTICES: [&str; 8] = [
    "[agent a1 finished: done] report",
    "[agent a2 stopped]\n\nreport",
    "[agent a3 worktree] merged",
    "[job j-1a2b cancelled after 3s · 0 B output · use job_output to read]",
    "[Scheduled task #2, set 5m ago] check the build",
    "[chain c1 finished: done]",
    "[watchdog] a1 quiet for 10m",
    "[goal not yet met] tests fail\n\nContinue working toward the goal: x",
];

#[test]
fn system_notices_are_not_user_turns() {
    for n in NOTICES {
        assert!(is_synthetic_user_text(n), "{n}");
    }
    for human in [
        "fix the bug",
        "[x] done?",
        "agent a1 is slow",
        "[jobs] list",
    ] {
        assert!(!is_synthetic_user_text(human), "{human}");
    }
}

/// 1M-token window (the user's model had one): 58k is far from safety.
const MILLION: &str = "claude-sonnet-5-5";

/// The user's report: `/compact`, then `humans` human messages among 12
/// user-role messages (the rest notices), ~58k tokens, quit, `--continue`.
async fn user_scenario(calls: &Calls, humans: usize) -> (Agent, crate::ScratchPath) {
    let (mut agent, dir) = session_fixture(4000, tail(), calls, false);
    assert!(agent.compact_now(None, "manual").await);
    // The checkpoint keeps a verbatim tail of KEEP_RECENT_TOKENS.
    let per = (58_000 - KEEP_RECENT_TOKENS) * CHARS_PER_TOKEN_ESTIMATE / 12;
    for i in 0..12 {
        if i < humans {
            append_user(&agent, "please continue", per);
        } else {
            append_user(&agent, NOTICES[i % NOTICES.len()], per);
        }
    }
    let mut resumed = resume(&agent, calls, &dir);
    resumed.model = MILLION.into();
    resumed.provider = Box::new(Fake::new(calls, MILLION));
    (resumed, dir)
}

#[tokio::test]
async fn notices_do_not_count_toward_new_user_turns() {
    let calls = Calls::default();
    // 3 humans + 9 notices: 12 user-role messages, but still too few turns.
    let (mut resumed, _dir) = user_scenario(&calls, 3).await;
    assert_eq!(user_turns_since_summary(&resumed.context), 3);
    let tokens = resumed.context.estimate_chars() / CHARS_PER_TOKEN_ESTIMATE;
    assert!((50_000..70_000).contains(&tokens), "{tokens}");
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Skipped {
            reason: "recent-compact"
        }
    );
    // 4 humans + 8 notices with the size floor off: the count is reached.
    let (mut resumed, _dir) = user_scenario(&calls, 4).await;
    assert_eq!(user_turns_since_summary(&resumed.context), 4);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Committed { reason: "resume" }
    );
}

#[tokio::test]
async fn user_scenario_is_skipped_below_size_by_default() {
    let calls = Calls::default();
    let (mut resumed, dir) = user_scenario(&calls, 4).await;
    resumed.compact_gate.resume_min_tokens = None;
    assert_eq!(resumed.compact_gate.resume_min_tokens(), 128_000);
    assert!(resumed.compact_gate.is_pending());
    let before = snapshot(&resumed);
    assert_eq!(
        check(&mut resumed).await.unwrap(),
        Eligibility::Skipped {
            reason: "below-size"
        }
    );
    assert!(!resumed.compact_gate.is_pending());
    assert_eq!(calls.lock().unwrap().len(), 1, "only the manual summary");
    assert_eq!(snapshot(&resumed), before);
    let last = metrics::read_rows(&dir, None).pop_back().unwrap().0;
    assert_eq!(
        (last.outcome, last.reason.as_str()),
        (Outcome::Skipped, "below-size")
    );
}

#[tokio::test]
async fn size_floor_applies_to_model_switch_but_not_to_safety() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, false);
    agent.compact_gate.resume_min_tokens = Some(1_000_000);
    switch(&mut agent, MILLION, Fake::new(&calls, MILLION));
    assert_eq!(
        check(&mut agent).await.unwrap(),
        Eligibility::Skipped {
            reason: "below-size"
        }
    );
    assert!(calls.lock().unwrap().is_empty());
    // Past the near-window threshold: safety compacts whatever the floor.
    let (mut big, _dir2) = session_fixture(IDLE_HEAD, tail(), &calls, true);
    big.compact_gate.resume_min_tokens = Some(u64::MAX);
    assert_eq!(
        check(&mut big).await.unwrap(),
        Eligibility::Committed { reason: "safety" }
    );
}

// ── The resume gate runs on load, not on the first message ──

#[tokio::test]
async fn load_time_check_skips_silently_and_first_turn_sends_only_the_request() {
    let calls = Calls::default();
    let (mut resumed, dir) = user_scenario(&calls, 4).await;
    resumed.compact_gate.resume_min_tokens = None;
    calls.lock().unwrap().clear();
    assert!(resumed.compact_gate_pending());
    assert_eq!(resumed.check_compact_gate_now().await, Some(false));
    assert!(!resumed.compact_gate_pending(), "check clears the gate");
    assert_eq!(resumed.check_compact_gate_now().await, None, "not armed");
    let rows = metrics::read_rows(&dir, None);
    assert_eq!(rows.back().unwrap().0.reason, "below-size");
    let n = rows.len();
    // The first message is an ordinary request; no resume pass.
    assert_eq!(turn(&mut resumed).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["ordinary"]);
    assert!(metrics::read_rows(&dir, None)
        .iter()
        .skip(n)
        .all(|(row, _)| row.trigger != "resume"));
}

#[tokio::test]
async fn load_time_check_commits_before_the_first_turn() {
    let calls = Calls::default();
    let (mut agent, _dir) = session_fixture(4000, tail(), &calls, true);
    assert_eq!(agent.check_compact_gate_now().await, Some(true));
    assert_eq!(checkpoints(&agent), 1);
    assert_eq!(turn(&mut agent).await.unwrap(), "answer");
    assert_eq!(*calls.lock().unwrap(), ["summary", "ordinary"]);
    assert_eq!(
        checkpoints(&agent),
        1,
        "the first turn does not compact again"
    );
}

// ── Compaction before leaving: normal exit and profile switch ──

const LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

async fn leave(agent: &mut Agent, trigger: &'static str, next: &str) -> LeaveOutcome {
    agent
        .compact_before_leaving(trigger, next, LIMIT, Default::default())
        .await
}

fn last_row(dir: &std::path::Path) -> (String, Outcome, String) {
    let row = metrics::read_rows(dir, None).pop_back().unwrap().0;
    (row.trigger, row.outcome, row.reason)
}

#[tokio::test]
async fn quit_pass_is_replayed_and_the_restart_does_not_compact_again() {
    let calls = Calls::default();
    let (mut agent, dir) = session_fixture(4000, tail(), &calls, false);
    let raw = snapshot(&agent).0;
    assert_eq!(
        leave(&mut agent, QUIT_TRIGGER, WIDE).await,
        LeaveOutcome::Committed
    );
    assert_eq!(checkpoints(&agent), 1);
    assert_eq!(
        last_row(&dir),
        ("quit".into(), Outcome::Committed, "quit".into())
    );
    // The original entries stay; the checkpoint is only appended.
    assert!(std::fs::read(&agent.session_path)
        .unwrap()
        .starts_with(&raw));

    // `--continue` replays the same context and sends no summary, and
    // neither does quitting again without a new message.
    let mut resumed = resume(&agent, &calls, &dir);
    assert_eq!(
        serde_json::to_vec(&resumed.context.messages).unwrap(),
        serde_json::to_vec(&agent.context.messages).unwrap()
    );
    assert!(resumed
        .context
        .flatten_range(0, 1)
        .contains("fixture-only sentinel"));
    assert_eq!(resumed.check_compact_gate_now().await, Some(false));
    assert!(!resumed.leaving_compact_due(WIDE));
    assert_eq!(
        leave(&mut resumed, QUIT_TRIGGER, WIDE).await,
        LeaveOutcome::NotDue
    );
    assert_eq!(*calls.lock().unwrap(), ["summary"]);
}

#[tokio::test]
async fn leaving_is_request_free_when_small_disabled_or_already_checked() {
    let calls = Calls::default();
    // Below resume_min_tokens.
    let (mut agent, dir) = session_fixture(4000, tail(), &calls, false);
    agent.compact_gate.resume_min_tokens = Some(1_000_000);
    let before = snapshot(&agent);
    for trigger in [QUIT_TRIGGER, SWITCH_TRIGGER] {
        assert_eq!(leave(&mut agent, trigger, WIDE).await, LeaveOutcome::NotDue);
    }
    // auto_compact = false.
    agent.compact_gate.resume_min_tokens = Some(0);
    agent.compact_gate.auto_compact = Some(false);
    assert_eq!(
        leave(&mut agent, QUIT_TRIGGER, WIDE).await,
        LeaveOutcome::NotDue
    );
    assert_eq!(snapshot(&agent), before);
    assert!(metrics::read_rows(&dir, None).is_empty());
    // Short conversation.
    let (mut short, _d) = session_fixture(12, 16, &calls, false);
    assert_eq!(
        leave(&mut short, QUIT_TRIGGER, WIDE).await,
        LeaveOutcome::NotDue
    );
    // The resume check already tried this history and failed.
    let (mut failed, _d) = session_fixture(4000, tail(), &calls, true);
    failed.provider = Box::new(Fake {
        fail_summary: true,
        ..Fake::new(&calls, WIDE)
    });
    assert_eq!(failed.check_compact_gate_now().await, Some(false));
    assert_eq!(*calls.lock().unwrap(), ["summary"]);
    assert_eq!(
        leave(&mut failed, QUIT_TRIGGER, WIDE).await,
        LeaveOutcome::NotDue
    );
    assert_eq!(*calls.lock().unwrap(), ["summary"]);
}

#[tokio::test]
async fn skipped_timed_out_or_failed_leave_keeps_history_and_the_resume_check() {
    for (end, reason) in [
        (LeaveOutcome::Skipped, "user-skip"),
        (LeaveOutcome::TimedOut, "timeout"),
        (LeaveOutcome::Failed, "attempt-failed"),
    ] {
        let calls = Calls::default();
        let (mut agent, dir) = session_fixture(4000, tail(), &calls, false);
        let failed = end == LeaveOutcome::Failed;
        agent.provider = Box::new(Fake {
            fail_summary: failed,
            hold: (!failed).then(Default::default),
            ..Fake::new(&calls, WIDE)
        });
        let before = snapshot(&agent);
        let skip = tokio_util::sync::CancellationToken::new();
        let limit = if end == LeaveOutcome::TimedOut {
            std::time::Duration::from_millis(100)
        } else {
            LIMIT
        };
        let (seen, stop) = (calls.clone(), skip.clone());
        let (outcome, ()) = tokio::join!(
            agent.compact_before_leaving(QUIT_TRIGGER, WIDE, limit, skip),
            async move {
                while seen.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
                if end == LeaveOutcome::Skipped {
                    stop.cancel();
                }
            }
        );
        assert_eq!(outcome, end);
        assert_eq!(snapshot(&agent), before, "{reason}");
        assert_eq!(last_row(&dir).2, reason);
        assert_eq!(*calls.lock().unwrap(), ["summary"]);
        // The next start still has its own check.
        let mut resumed = resume(&agent, &calls, &dir);
        assert_eq!(resumed.check_compact_gate_now().await, Some(true));
    }
}

#[tokio::test]
async fn switch_after_the_outgoing_pass_sends_only_the_ordinary_request() {
    for succeed in [true, false] {
        let calls = Calls::default();
        let (mut agent, _dir) = session_fixture(4000, tail(), &calls, false);
        agent.set_system_base("old system".into());
        agent.context.system = Some("old system".into());
        agent.provider = Box::new(Fake {
            append: Some(succeed),
            ..Fake::new(&calls, WIDE)
        });
        let before = snapshot(&agent);
        let outcome = leave(&mut agent, SWITCH_TRIGGER, MILLION).await;
        if succeed {
            assert_eq!(outcome, LeaveOutcome::Committed);
        } else {
            assert_eq!(outcome, LeaveOutcome::Failed);
            assert_eq!(snapshot(&agent), before);
        }
        switch(&mut agent, MILLION, Fake::new(&calls, MILLION));
        assert_eq!(turn(&mut agent).await.unwrap(), "answer");
        assert_eq!(*calls.lock().unwrap(), ["old-append", "ordinary"]);
        assert_eq!(checkpoints(&agent), usize::from(succeed));
    }
}

#[tokio::test]
async fn small_target_window_makes_the_pass_due_and_still_refuses_an_oversized_turn() {
    for fail_summary in [false, true] {
        let calls = Calls::default();
        let (mut agent, _dir) = session_fixture(4000, tail(), &calls, false);
        // The size floor does not matter when the next model is too small.
        agent.compact_gate.resume_min_tokens = Some(u64::MAX);
        agent.provider = Box::new(Fake {
            fail_summary,
            ..Fake::new(&calls, WIDE)
        });
        assert!(!agent.leaving_compact_due(WIDE));
        assert!(agent.leaving_compact_due(SMALL));
        let outcome = leave(&mut agent, SWITCH_TRIGGER, SMALL).await;
        assert_eq!(outcome == LeaveOutcome::Committed, !fail_summary);
        // Not asked twice for the same history.
        assert!(!agent.leaving_compact_due(SMALL));
        let small = Calls::default();
        switch(&mut agent, SMALL, Fake::new(&small, SMALL));
        assert!(matches!(
            turn(&mut agent).await,
            Err(AgentError::OverWindow {
                window: Some(4096),
                ..
            })
        ));
        assert_eq!(*calls.lock().unwrap(), ["summary"]);
        // Only when the old endpoint failed does the too-small model try
        // itself; the oversized ordinary request is never sent.
        let own: &[&str] = if fail_summary { &["summary"] } else { &[] };
        assert_eq!(*small.lock().unwrap(), own);
        assert_eq!(checkpoints(&agent), 1);
    }
}
