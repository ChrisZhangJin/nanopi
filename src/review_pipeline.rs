//! Hidden background review pipeline.
//!
//! Finished agents are queued in `review_queue` (`crate::feedback`). One
//! process-wide tokio task drains it strictly serially: per row it launches
//! a read-only reviewer child (`nanopi -p`) that is NOT registered in the
//! `AgentRegistry` (so it never shows in the strip, `list_agents`, report
//! injection or worker concurrency), parses its JSON verdict and stores it
//! via [`feedback::record_review`]. Failures count an attempt
//! ([`feedback::Store::fail_attempt`], up to `REVIEW_MAX_ATTEMPTS`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Notify;

use crate::account::ResolvedEndpoint;
use crate::feedback::{self, AgentFacts, QueueRow, QueueState, Review, Store};
use crate::tool::agent::{ChildLaunchSpec, ChildLimits, ChildProgram};
use crate::worker_routing::WorkerRouting;

/// Idle poll interval when the queue is empty.
const IDLE_POLL: Duration = Duration::from_secs(30);
/// Reviewer limits.
const REVIEW_MAX_TURNS: u32 = 40;
const REVIEW_TIMEOUT: Duration = Duration::from_secs(600);
/// Cap on the reviewed report embedded in the reviewer brief.
const REPORT_CAP: usize = 20 * 1024;
/// Read-only toolset of the reviewer. No `bash` (or any other tool that
/// runs commands or writes): a prompt rule is not a boundary, and a
/// reviewer once ran `git stash push` in the user's live tree. The child
/// honours this list (`mode::print`: `standard_with_allowlist`, `agent` and
/// control tools stripped, MCP and unlisted plugin tools excluded). The
/// git evidence it needs is collected by the pipeline instead
/// ([`collect_git_evidence`]).
pub const REVIEW_TOOLS: &[&str] = &["read", "grep", "find", "ls"];
/// Cap on each git evidence file.
const EVIDENCE_CAP: usize = 200 * 1024;
/// Git evidence files written into the review dir: (file, git args).
/// Read-only commands only, never anything that mutates the repo.
const EVIDENCE: &[(&str, &[&str])] = &[
    ("git-status.txt", &["status", "--short", "--branch"]),
    ("git-diff-stat.txt", &["diff", "HEAD", "--stat", "--no-color", "--no-ext-diff"]),
    ("git-diff.patch", &["diff", "HEAD", "--no-color", "--no-ext-diff", "--no-textconv"]),
    ("git-log.txt", &["log", "--oneline", "--no-color", "-20"]),
];
/// Written instead of the evidence when the cwd is not a git repo.
pub(crate) const NO_GIT_NOTE: &str = "git-evidence.txt";

fn notify() -> &'static Arc<Notify> {
    static N: OnceLock<Arc<Notify>> = OnceLock::new();
    N.get_or_init(|| Arc::new(Notify::new()))
}

static STARTED: OnceLock<()> = OnceLock::new();

/// Nudge the worker: something was queued or the switch changed.
pub fn wake() {
    notify().notify_one();
}

/// How the worker launches reviewers.
#[derive(Clone, Default)]
pub struct Ctx {
    pub program: ChildProgram,
    /// Launch spec override; `None` reads the installed one per review.
    pub spec: Option<ChildLaunchSpec>,
    pub limits: Option<ChildLimits>,
}

/// Spawn the process-wide worker (idempotent). Needs a tokio runtime.
pub fn start(ctx: Ctx) {
    if STARTED.set(()).is_err() {
        return;
    }
    let n = notify().clone();
    tokio::spawn(async move { run_loop(ctx, n).await });
}

async fn run_loop(ctx: Ctx, n: Arc<Notify>) {
    if let Some(p) = feedback::db_path().filter(|p| p.exists()) {
        if let Ok(s) = Store::open(&p) {
            let _ = s.reset_stale_running();
        }
    }
    loop {
        match step(&ctx).await {
            Step::Processed => continue,
            Step::Off => n.notified().await,
            Step::Idle => {
                let _ = tokio::time::timeout(IDLE_POLL, n.notified()).await;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Off,
    Idle,
    Processed,
}

/// One iteration: claim the oldest pending row and review it.
pub(crate) async fn step(ctx: &Ctx) -> Step {
    if !feedback::enabled() {
        return Step::Off;
    }
    let Some(path) = feedback::db_path().filter(|p| p.exists()) else { return Step::Idle };
    let claimed = Store::open(&path).and_then(|s| s.claim_next());
    let row = match claimed {
        Ok(Some(row)) => row,
        _ => return Step::Idle,
    };
    let archive = PathBuf::from(&row.archive_dir);
    let result = review_one(ctx, &row).await;
    let store = match Store::open(&path) {
        Ok(s) => s,
        Err(_) => return Step::Processed,
    };
    match result {
        Ok(()) => {
            let _ = store.mark(&archive, QueueState::Done, None);
        }
        Err(e) => {
            if std::env::var_os("NANOPI_DEBUG").is_some() {
                crate::note!("nanopi: debug: review of {} failed: {e}", row.archive_dir);
            }
            let _ = store.fail_attempt(&archive, &e);
        }
    }
    Step::Processed
}

async fn review_one(ctx: &Ctx, row: &QueueRow) -> Result<(), String> {
    let reviewed = PathBuf::from(&row.archive_dir);
    let facts = AgentFacts::from_dir(&reviewed).ok_or("reviewed agent has no brief.md")?;
    let spec = ctx.spec.clone().or_else(crate::tool::agent::installed_launch_spec).unwrap_or_default();
    let configured = crate::settings_toml::load().feedback.reviewer;
    let endpoint = reviewer_endpoint(&spec, configured.as_deref(), facts.model_label().as_deref());
    let model = endpoint.as_ref().map(|e| e.model.clone());

    let home = crate::paths::nanopi_home().ok_or("cannot resolve NANOPI_HOME")?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let id = format!("review-{}", facts.agent_id);
    let dir = home.join("feedback").join("reviews").join(format!("{stamp}-{}", facts.agent_id));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let cwd = review_cwd(&reviewed);
    let evidence = {
        let (cwd, dir) = (cwd.clone(), dir.clone());
        tokio::task::spawn_blocking(move || collect_git_evidence(&cwd, &dir))
            .await
            .map_err(|e| format!("collect git evidence: {e}"))??
    };
    let brief = render_review_brief(&id, &reviewed, &facts, model.as_deref(), &cwd, &evidence);
    std::fs::write(dir.join("brief.md"), brief).map_err(|e| format!("write brief: {e}"))?;

    // The child keeps the reviewed repo as cwd: its tools are read-only by
    // allowlist (the boundary), relative paths and project context files
    // resolve against the reviewed code, and evidence is read by absolute
    // path from the review dir.
    let limits = ctx.limits.clone().unwrap_or(ChildLimits {
        trust: Some(false),
        max_turns: REVIEW_MAX_TURNS,
        token_budget: None,
        timeout: REVIEW_TIMEOUT,
    });
    let tools: Vec<String> = REVIEW_TOOLS.iter().map(|s| s.to_string()).collect();
    let mut cmd = ctx.program.command();
    cmd.args(crate::tool::agent::build_child_args(&limits, &dir, &tools, endpoint.as_ref()))
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::tool::agent::configure_child_env(&mut cmd, &spec, endpoint.as_ref(), &id);
    cmd.env("NANOPI_ROLE", "reviewer");
    let child = cmd.spawn().map_err(|e| format!("spawn reviewer: {e}"))?;
    let out = tokio::time::timeout(limits.timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("reviewer timed out after {}s", limits.timeout.as_secs()))?
        .map_err(|e| format!("reviewer wait: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::write(dir.join("output.json"), stdout.as_bytes());
    let reply = final_reply(&stdout)
        .or_else(|| std::fs::read_to_string(dir.join("report.md")).ok())
        .ok_or_else(|| format!("reviewer produced no answer (exit {:?})", out.status.code()))?;
    let review = Review::from_reply(&reply)?;
    let mut store = Store::open_default()?;
    let rater = feedback::reviewer_rater(model.as_deref());
    feedback::record_review(&mut store, &facts, &review, &rater, None)?;
    Ok(())
}

/// Last assistant message of a `--output json` envelope.
pub(crate) fn final_reply(stdout: &str) -> Option<String> {
    let line = stdout.lines().rev().find(|l| l.trim_start().starts_with('{'))?;
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    v.get("messages")?
        .as_array()?
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .and_then(|m| m.get("content")?.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
}

/// Reviewer working dir: the reviewed worktree if it still exists, else the
/// session cwd from its transcript, else the archive's repo root.
pub(crate) fn review_cwd(reviewed: &Path) -> PathBuf {
    let brief = std::fs::read_to_string(reviewed.join("brief.md")).unwrap_or_default();
    let fm = crate::agent::brief::parse_front_matter(&brief);
    let get = |k: &str| fm.iter().find(|(key, _)| key == k).map(|(_, v)| v.trim().to_string());
    if let Some(wt) = get("worktree").map(PathBuf::from).filter(|p| p.is_dir()) {
        return wt;
    }
    if let Ok((h, _)) = crate::session::read_session(&reviewed.join("transcript.jsonl")) {
        if h.cwd.is_dir() {
            return h.cwd;
        }
    }
    let mut p = reviewed.to_path_buf();
    while let Some(parent) = p.parent() {
        if parent.join(".git").exists() {
            return parent.to_path_buf();
        }
        p = parent.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| reviewed.to_path_buf())
}

/// Run one read-only git command in `repo` with explicit args (no shell).
/// `GIT_OPTIONAL_LOCKS=0` / `--no-optional-locks` keep `status` from
/// taking the index lock; fsmonitor hooks and inherited `GIT_*` repo
/// overrides are disabled.
fn git_read_only(repo: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("git")
        .args(["--no-optional-locks", "-c", "safe.directory=*", "-c", "core.fsmonitor=false", "-C"])
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null())
        .output()
}

/// Truncate `bytes` to `n` (on a char boundary), marking the cut.
fn cap_bytes(bytes: &[u8], n: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= n {
        return text.into_owned();
    }
    let mut cut = n;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…(truncated: {} of {} bytes shown)\n", &text[..cut], cut, text.len())
}

/// Collect read-only git evidence of `repo` into `out` (the review dir),
/// so the reviewer never has to run git itself. Returns the written file
/// paths. A non-git `repo` yields one note file, not an error; a failing
/// command writes its stderr into that command's file.
pub(crate) fn collect_git_evidence(repo: &Path, out: &Path) -> Result<Vec<PathBuf>, String> {
    let write = |name: &str, body: &str| -> Result<PathBuf, String> {
        let p = out.join(name);
        std::fs::write(&p, body).map_err(|e| format!("write {}: {e}", p.display()))?;
        Ok(p)
    };
    let inside = git_read_only(repo, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true");
    if !inside {
        let note = format!(
            "{} is not a git work tree (or git is unavailable): no git status/diff/log evidence.\n\
Review by reading the files directly.\n",
            repo.display()
        );
        return Ok(vec![write(NO_GIT_NOTE, &note)?]);
    }
    let mut files = Vec::new();
    for (name, args) in EVIDENCE {
        let body = match git_read_only(repo, args) {
            Ok(o) if o.status.success() => {
                let b = cap_bytes(&o.stdout, EVIDENCE_CAP);
                if b.is_empty() { "(empty)\n".to_string() } else { b }
            }
            Ok(o) => format!("git {} failed ({:?}):\n{}", args.join(" "), o.status.code(), cap_bytes(&o.stderr, 4096)),
            Err(e) => format!("git {} could not run: {e}\n", args.join(" ")),
        };
        files.push(write(name, &body)?);
    }
    Ok(files)
}

fn cap(text: String, n: usize) -> String {
    if text.len() <= n {
        return text;
    }
    let mut cut = n;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…(report truncated)", &text[..cut])
}

pub(crate) fn render_review_brief(
    id: &str, reviewed: &Path, facts: &AgentFacts, model: Option<&str>, repo: &Path, evidence: &[PathBuf],
) -> String {
    let evidence_list = if evidence.is_empty() {
        "- (none collected)\n".to_string()
    } else {
        evidence.iter().map(|p| format!("- `{}`\n", p.display())).collect::<String>()
    };
    let brief = std::fs::read_to_string(reviewed.join("brief.md")).unwrap_or_default();
    let task = feedback::brief_task(&brief);
    let report = cap(std::fs::read_to_string(reviewed.join("report.md")).unwrap_or_default(), REPORT_CAP);
    let text = format!(
        "Review the work of agent {aid}.\n\n### Task given to the agent\n\n{task}\n\n### Agent's report\n\n{report}\n\n\
### Outcome\n\nend state: {state}\nworktree outcome: {wt}\n\n\
### Evidence\n\n\
Reviewed repository: `{repo}`\n\n\
The pipeline already collected the repository's git status, diff stat, diff and recent log into these files \
(read them with the `read` tool):\n\n{evidence_list}\n\
### Instructions\n\n\
You are a read-only reviewer with read-only tools (read, grep, find, ls); you cannot run commands. Do NOT \
attempt to modify files, commit, install, or push. Read the evidence files above and the changed files \
(by absolute path under the reviewed repository). Check each requirement of the task above. Answer with ONE fenced ```json \
block:\n{{\"checklist\":[{{\"requirement\":\"…\",\"status\":\"met|partial|unmet|unverified\",\"evidence\":\"…\"}}],\
\"verdict\":\"solved|solved_with_regressions|not_solved|unsure\",\"rationale\":\"…\",\"difficulty_actual\":\"easy|medium|hard\"}}\n",
        aid = facts.agent_id,
        state = facts.end_state.as_deref().unwrap_or("(unknown)"),
        wt = facts.worktree_outcome.as_deref().unwrap_or("(none)"),
        repo = repo.display(),
    );
    let spec = crate::agent::brief::BriefSpec {
        task: text,
        role: Some("read-only task reviewer".into()),
        tools: REVIEW_TOOLS.iter().map(|s| s.to_string()).collect(),
        model: model.map(str::to_string),
        plan: None,
    };
    let meta = crate::agent::brief::BriefMeta {
        id: id.into(),
        state: "running".into(),
        started: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        parent: "review_pipeline".into(),
        label: Some(format!("review {}", facts.agent_id)),
        ..Default::default()
    };
    crate::agent::brief::render_brief_with_meta(&spec, &meta)
}

/// A candidate reviewer: (account, model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub account: String,
    pub model: String,
}

/// Choose the reviewer model (pure). `roster` is in preference order.
/// 1. `[feedback] reviewer` matched by canonical label (or exact id);
/// 2. the first roster entry whose label differs from the reviewed one;
/// 3. the first roster entry; 4. `None` (use the parent endpoint).
pub fn pick_reviewer(configured: Option<&str>, roster: &[Candidate], reviewed_label: Option<&str>) -> Option<Candidate> {
    let label = |c: &Candidate| feedback::canonical_model_label(Some(&c.model));
    if let Some(want) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let want_label = feedback::canonical_model_label(Some(want));
        if let Some(c) = roster.iter().find(|c| {
            format!("{}/{}", c.account, c.model) == want || label(c) == want_label
        }) {
            return Some(c.clone());
        }
    }
    roster
        .iter()
        .find(|c| label(c).as_deref() != reviewed_label)
        .or_else(|| roster.first())
        .cloned()
}

fn reviewer_endpoint(spec: &ChildLaunchSpec, configured: Option<&str>, reviewed: Option<&str>) -> Option<ResolvedEndpoint> {
    let parent = spec.parent.as_ref()?;
    let Some(routing) = spec.routing.as_deref() else { return Some(parent.clone()) };
    let roster = roster(routing);
    let Some(pick) = pick_reviewer(configured, &roster, reviewed) else { return Some(parent.clone()) };
    routing
        .models
        .iter()
        .find(|m| m.account == pick.account && m.model == pick.model)
        .and_then(|m| routing.endpoint(parent, m, |k| std::env::var(k).ok()).ok())
        .or_else(|| Some(parent.clone()))
}

fn roster(routing: &WorkerRouting) -> Vec<Candidate> {
    routing
        .ranked(None)
        .into_iter()
        .map(|m| Candidate { account: m.account.clone(), model: m.model.clone() })
        .collect()
}

/// Should a finished run of `duration_secs` be reviewed? (pure)
pub(crate) fn worth_review(duration_secs: Option<u64>) -> bool {
    duration_secs.is_some_and(|d| d >= feedback::REVIEW_MIN_DURATION_SECS)
}

/// Queue a terminal agent run for review and wake the worker. Best effort:
/// skipped for short runs, while feedback is off, and for dirs without a
/// brief (e.g. chain supervisors, which have no archive of their own).
pub fn enqueue_finished(dir: &Path, agent_id: &str, duration_secs: Option<u64>) -> bool {
    let duration_secs = duration_secs.or_else(|| AgentFacts::from_dir(dir).and_then(|f| f.duration_secs));
    if !worth_review(duration_secs) || !dir.join("brief.md").is_file() {
        return false;
    }
    let queued = feedback::enqueue_review(dir, agent_id).unwrap_or(false);
    if queued {
        wake();
    }
    queued
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(a: &str, m: &str) -> Candidate {
        Candidate { account: a.into(), model: m.into() }
    }

    #[test]
    fn pick_reviewer_rules() {
        let roster = vec![cand("office", "anthropic/claude-opus-5-5"), cand("ds", "deepseek-v4")];
        // Configured wins, matched by canonical label.
        assert_eq!(pick_reviewer(Some("x/deepseek-v4"), &roster, None), Some(roster[1].clone()));
        // Configured but unknown: fall back to the roster.
        assert_eq!(pick_reviewer(Some("nope"), &roster, None), Some(roster[0].clone()));
        // Prefer a model different from the reviewed one.
        assert_eq!(pick_reviewer(None, &roster, Some("claude-opus-5-5")), Some(roster[1].clone()));
        // Only the same model: still use it.
        assert_eq!(pick_reviewer(None, &roster[..1], Some("claude-opus-5-5")), Some(roster[0].clone()));
        // Empty roster: parent endpoint (None).
        assert_eq!(pick_reviewer(Some("x"), &[], None), None);
    }

    #[test]
    fn final_reply_reads_last_assistant_message() {
        let env = r#"{"messages":[{"role":"assistant","content":"a"},{"role":"user","content":"u"},{"role":"assistant","content":"b"}]}"#;
        assert_eq!(final_reply(&format!("noise\n{env}\n")).as_deref(), Some("b"));
        assert_eq!(final_reply("not json"), None);
    }

    fn endpoint() -> ResolvedEndpoint {
        ResolvedEndpoint {
            model: "acme/rev-model".into(), base_url: "U".into(), api_kind: Some("openai".into()),
            api_key: "sk-test".into(), account_id: "fixture".into(), provider: Some("deepseek".into()),
            inline_think_tags: None, legacy_inline_key: false,
        }
    }

    /// A reviewed agent archive with a brief and report.
    fn reviewed(root: &Path, id: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("brief.md"), format!(
            "---\nid: {id}\nmodel: office/claude-opus-5-5\nstate: completed\nstarted: 2026-01-01T00:00:00+00:00\n---\n\n# Brief\n\n## Task\n\nAdd a widget.\n\n## Role\n\n(default)\n"
        )).unwrap();
        std::fs::write(dir.join("report.md"), "---\nstate: completed\nended: 2026-01-01T00:05:00+00:00\n---\nDone.\n").unwrap();
        dir
    }

    const GOOD: &str = "{\"checklist\":[{\"requirement\":\"widget\",\"status\":\"met\",\"evidence\":\"read src\"}],\"verdict\":\"solved\",\"rationale\":\"ok\",\"difficulty_actual\":\"easy\"}";

    /// Fake `nanopi -p`: logs start/end to `log`, prints the envelope in `answer`.
    fn ctx(answer: &Path, log: &Path) -> Ctx {
        let script = format!(
            "echo start >> '{log}'; sleep 0.2; cat '{answer}'; echo end >> '{log}'",
            log = log.display(), answer = answer.display()
        );
        Ctx {
            program: ChildProgram { program: "sh".into(), leading_args: vec!["-c".into(), script] },
            spec: Some(ChildLaunchSpec { parent: Some(endpoint()), ..Default::default() }),
            limits: Some(ChildLimits { trust: Some(false), max_turns: 5, token_budget: None, timeout: Duration::from_secs(20) }),
        }
    }

    fn envelope(reply: &str) -> String {
        serde_json::json!({"messages":[{"role":"assistant","content":reply}]}).to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serial_processing_stores_reviewer_rating() {
        let home = crate::TempNanopiHome::new();
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        let b = reviewed(work.path(), "a2");
        assert!(enqueue_finished(&a, "a1", Some(300)));
        assert!(enqueue_finished(&b, "a2", Some(300)));
        let answer = work.path().join("answer.json");
        std::fs::write(&answer, envelope(&format!("Review:\n```json\n{GOOD}\n```\n"))).unwrap();
        let log = work.path().join("log");
        let ctx = ctx(&answer, &log);
        let n = Arc::new(Notify::new());
        let task = tokio::spawn(run_loop(ctx, n.clone()));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let c = feedback::queue_counts().unwrap();
            if c.done == 2 || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
        assert_eq!(feedback::queue_counts().unwrap().done, 2);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "start\nend\nstart\nend\n", "strictly serial");
        let s = Store::open_default().unwrap();
        let r = s.for_archive(&a).unwrap().expect("rating stored");
        assert_eq!(r.rater, "reviewer:rev-model");
        assert!(s.for_archive(&b).unwrap().is_some());
        // Reviewer archive written under <home>/feedback/reviews.
        let reviews: Vec<_> = std::fs::read_dir(home.path().join("feedback/reviews")).unwrap().collect();
        assert_eq!(reviews.len(), 2);
        // Invisible: no registry entry was created for the reviewer.
        assert!(crate::agent_registry::global().is_none_or(|r| r.snapshot().iter().all(|e| !e.id.starts_with("review-"))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bad_json_counts_attempts_then_fails() {
        let _home = crate::TempNanopiHome::new();
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        assert!(enqueue_finished(&a, "a1", Some(300)));
        let answer = work.path().join("answer.json");
        std::fs::write(&answer, envelope("no json here")).unwrap();
        let ctx = ctx(&answer, &work.path().join("log"));
        let s = Store::open_default().unwrap();
        for attempt in 1..=3 {
            assert_eq!(step(&ctx).await, Step::Processed);
            let row = s.queue_row(&a).unwrap().unwrap();
            assert_eq!(row.attempts, attempt);
            let want = if attempt < 3 { QueueState::Pending } else { QueueState::Failed };
            assert_eq!(row.state, want);
            assert!(row.last_error.is_some());
        }
        assert_eq!(step(&ctx).await, Step::Idle);
        assert!(s.for_archive(&a).unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn switch_off_claims_nothing() {
        let _home = crate::TempNanopiHome::new();
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        assert!(enqueue_finished(&a, "a1", Some(300)));
        feedback::test_switch::read_file();
        feedback::set_enabled(false).unwrap();
        let ctx = ctx(&work.path().join("none"), &work.path().join("log"));
        assert_eq!(step(&ctx).await, Step::Off);
        let row = Store::open_default().unwrap().queue_row(&a).unwrap().unwrap();
        assert_eq!((row.state, row.attempts), (QueueState::Pending, 0));
    }

    #[test]
    fn enqueue_rules() {
        let _home = crate::TempNanopiHome::new();
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        assert!(!enqueue_finished(&a, "a1", Some(feedback::REVIEW_MIN_DURATION_SECS - 1)), "too short");
        assert!(!enqueue_finished(&work.path().join("nobrief"), "x", Some(999)), "no brief (chain supervisor)");
        assert!(enqueue_finished(&a, "a1", Some(feedback::REVIEW_MIN_DURATION_SECS)));
        assert!(!enqueue_finished(&a, "a1", Some(999)), "idempotent");
        // Duration falls back to the archive's started/ended (5 min).
        let b = reviewed(work.path(), "a2");
        assert!(enqueue_finished(&b, "a2", None));
        let c = reviewed(work.path(), "a3");
        feedback::test_switch::read_file();
        feedback::set_enabled(false).unwrap();
        assert!(!enqueue_finished(&c, "a3", Some(999)), "switch off");
    }

    #[test]
    fn stale_running_rows_are_reset() {
        let _home = crate::TempNanopiHome::new();
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        let s = Store::open_default().unwrap();
        s.enqueue_review(&a, "a1").unwrap();
        s.claim_next().unwrap().unwrap();
        // Owned by this process at worker start = left over: reset.
        assert_eq!(s.reset_stale_running().unwrap(), 1);
        let row = s.queue_row(&a).unwrap().unwrap();
        assert_eq!((row.state, row.attempts), (QueueState::Pending, 0));
    }

    #[test]
    fn review_brief_and_cwd() {
        let work = tempfile::tempdir().unwrap();
        let a = reviewed(work.path(), "a1");
        let facts = AgentFacts::from_dir(&a).unwrap();
        let ev = vec![PathBuf::from("/r/git-status.txt"), PathBuf::from("/r/git-diff.patch")];
        let brief = render_review_brief("review-a1", &a, &facts, Some("m"), Path::new("/repo"), &ev);
        assert!(brief.contains("Add a widget."));
        assert!(brief.contains("read-only reviewer"));
        assert!(brief.contains("`/r/git-status.txt`") && brief.contains("`/r/git-diff.patch`"));
        assert!(brief.contains("`/repo`"));
        assert!(!brief.contains("`git diff`"), "must not tell the reviewer to run git diff");
        assert!(!brief.to_lowercase().contains("run only targeted checks"));
        // Tools section of the brief lists only read-only tools.
        let tools = brief.split("## Tools").nth(1).unwrap().split("##").next().unwrap();
        assert!(!tools.contains("bash"), "{tools}");
        assert!(brief.contains("```json"));
        assert_eq!(crate::feedback::brief_task(&brief).contains("Done."), true);
        // No worktree, no transcript, no repo: falls back to the process cwd.
        assert!(review_cwd(&a).is_dir());
    }

    #[test]
    fn review_tools_are_read_only() {
        for t in ["bash", "write", "edit", "job_start", "job_cancel", "job_output", "job_wait", "job_list", "agent"] {
            assert!(!REVIEW_TOOLS.contains(&t), "{t} must not reach the reviewer");
        }
        assert_eq!(REVIEW_TOOLS, &["read", "grep", "find", "ls"]);
        // The argv handed to the child carries exactly this allowlist.
        let limits = ChildLimits { trust: Some(false), max_turns: 1, token_budget: None, timeout: Duration::from_secs(1) };
        let tools: Vec<String> = REVIEW_TOOLS.iter().map(|s| s.to_string()).collect();
        let args = crate::tool::agent::build_child_args(&limits, Path::new("/d"), &tools, None);
        let i = args.iter().position(|a| a == "--tools").expect("--tools passed");
        assert_eq!(args[i + 1], "read,grep,find,ls");
        // And the child registry built from it holds nothing else.
        let reg = crate::tool::ToolRegistry::standard_with_allowlist(&tools).unwrap();
        assert_eq!(reg.names(), vec!["find", "grep", "ls", "read"]);
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .args(["-c", "safe.directory=*", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
            .arg(repo)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    #[test]
    fn git_evidence_is_collected_without_touching_the_repo() {
        let repo = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let r = repo.path();
        git(r, &["init", "-q"]);
        std::fs::write(r.join("a.txt"), "one\n").unwrap();
        git(r, &["add", "a.txt"]);
        git(r, &["commit", "-q", "-m", "first commit"]);
        std::fs::write(r.join("a.txt"), "one\ntwo uncommitted\n").unwrap();
        std::fs::write(r.join("new.txt"), "untracked\n").unwrap();
        let status_before = git(r, &["status", "--porcelain"]);

        let files = collect_git_evidence(r, out.path()).unwrap();
        let names: Vec<_> = files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["git-status.txt", "git-diff-stat.txt", "git-diff.patch", "git-log.txt"]);
        let read = |n: &str| std::fs::read_to_string(out.path().join(n)).unwrap();
        assert!(read("git-status.txt").contains("a.txt") && read("git-status.txt").contains("new.txt"));
        assert!(read("git-diff-stat.txt").contains("a.txt"));
        assert!(read("git-diff.patch").contains("+two uncommitted"));
        assert!(read("git-log.txt").contains("first commit"));

        // The repo is untouched: same status, no stash, the edit still there.
        assert_eq!(git(r, &["status", "--porcelain"]), status_before);
        assert_eq!(git(r, &["stash", "list"]), "");
        assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "one\ntwo uncommitted\n");
        assert!(!r.join(".git/index.lock").exists());
    }

    #[test]
    fn non_git_cwd_writes_a_note() {
        let plain = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let files = collect_git_evidence(plain.path(), out.path()).unwrap();
        assert_eq!(files, vec![out.path().join(NO_GIT_NOTE)]);
        assert!(std::fs::read_to_string(&files[0]).unwrap().contains("not a git work tree"));
        assert!(!out.path().join("git-diff.patch").exists());
    }

    #[test]
    fn evidence_is_capped_with_a_marker() {
        let big = vec![b'x'; 300];
        let s = cap_bytes(&big, 100);
        assert!(s.starts_with(&"x".repeat(100)) && s.contains("truncated: 100 of 300 bytes"));
        assert_eq!(cap_bytes(b"small", 100), "small");
    }
}
