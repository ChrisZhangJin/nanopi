//! `ask_user`: the interactive orchestrator asks the user a few
//! structured questions and waits for the answers.
//!
//! **Where it exists.** Only the TUI's main orchestrator agent gets it,
//! registered by `mode::tui::apply_orchestrator_mode` on top of the
//! closed [`ToolRegistry::orchestrator`](super::ToolRegistry::orchestrator)
//! list. It is in none of the generic sets (`standard*`, `orchestrator()`),
//! so children, workers, print mode, plugins and MCP never see it: there
//! is nobody there to answer.
//!
//! **How it waits.** The tool sends an [`AskUserRequest`] down an
//! explicit channel the TUI owns and awaits a oneshot reply. A cancelled
//! turn drops the tool future, which closes the reply channel; the TUI
//! sees [`AskUserRequest::is_abandoned`] on its tick and closes the
//! overlay. A TUI that has shut down drops the request, and the tool
//! reports `cancelled`.
//!
//! **Exclusivity.** The agent loop may run a batch of tool calls in
//! parallel, so a question could otherwise be shown while other calls
//! act on an assumed answer. [`exclusive_batch_registry`] refuses the
//! whole batch whenever `ask_user` arrives together with another call.
//! A second prompt while one is open is refused by the tool itself.
//!
//! **Unattended automation.** While the TUI runs `/goal` or `/loop`
//! automation nobody is there to answer, so the TUI hides the tool's
//! schema for those turns and flips [`AskUserTool::set_unattended`].
//! A stale call (the model remembers the tool from earlier turns) then
//! returns [`UNATTENDED_MESSAGE`] at once: no prompt opens, nothing
//! waits. Normal interactive turns get the tool back.
//!
//! **Not a permission.** An answer records a choice. It never
//! authorizes anything; existing permission and confirmation flows stay
//! authoritative. The description and the orchestrator prompt say so.
//!
//! All model-supplied text is sanitized here, at parse time: control
//! characters (escape sequences included) and bidi overrides are
//! removed, so whatever the overlay draws is inert plain text.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use crate::agent::context::ToolSpec;
use crate::event::ToolCall;

pub const NAME: &str = "ask_user";

pub const MAX_QUESTIONS: usize = 4;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 8;
pub const MAX_ID: usize = 64;
pub const MAX_TITLE: usize = 40;
pub const MAX_QUESTION: usize = 600;
pub const MAX_LABEL: usize = 80;
pub const MAX_DESCRIPTION: usize = 400;
pub const MAX_PREVIEW: usize = 4000;
pub const MAX_PREVIEW_LINES: usize = 80;
/// Bound on the whole argument object, serialized.
pub const MAX_PAYLOAD_BYTES: usize = 32 * 1024;
/// Bound on the user's free-text "Other" answer.
pub const MAX_OTHER: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskOption {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub title: String,
    pub question: String,
    pub multi_select: bool,
    pub options: Vec<AskOption>,
    /// Option ids, in the order given.
    pub recommended: Vec<String>,
    pub allow_other: bool,
}

impl Question {
    /// The wire shape [`parse_questions`] accepts. For callers that
    /// build questions in Rust — the TUI's `/goal` preflight interview
    /// does — so what they show is validated exactly like a model's
    /// arguments, instead of a second, looser construction path.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "question": self.question,
            "multi_select": self.multi_select,
            "options": self.options.iter().map(|o| json!({
                "id": o.id,
                "label": o.label,
                "description": o.description,
                "preview": o.preview,
            })).collect::<Vec<_>>(),
            "recommended": self.recommended,
            "allow_other": self.allow_other,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Answer {
    /// Selected option ids, in option order.
    pub selected: Vec<String>,
    /// Free text when the user chose "Other".
    pub other: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskUserReply {
    Answered(BTreeMap<String, Answer>),
    Cancelled,
}

impl AskUserReply {
    /// The JSON the model receives.
    pub fn to_json(&self) -> Value {
        match self {
            AskUserReply::Cancelled => json!({"status": "cancelled"}),
            AskUserReply::Answered(answers) => {
                let map: serde_json::Map<String, Value> = answers
                    .iter()
                    .map(|(qid, a)| (qid.clone(), json!({"selected": a.selected, "other": a.other})))
                    .collect();
                json!({"status": "answered", "answers": map})
            }
        }
    }
}

/// What a call gets while unattended automation runs: an immediate,
/// actionable refusal instead of a prompt nobody would answer.
/// The stable opening of [`UNATTENDED_MESSAGE`]. The TUI looks for it in
/// a goal turn's transcript: a turn that asked and was refused is
/// blocked on a decision only the user can make.
pub const UNATTENDED_MARKER: &str = "ask_user is unavailable during unattended";

pub const UNATTENDED_MESSAGE: &str = "ask_user is unavailable during unattended /goal or /loop automation: \
    nobody is watching to answer, so no prompt was shown and nothing is waiting. Do not retry it. Make the most \
    reasonable assumption, state it in your reply, and keep working; if the decision truly needs the user, \
    finish this turn saying exactly what you need decided. The user can answer once automation ends or pauses.";

/// One pending prompt, delivered to the TUI.
pub struct AskUserRequest {
    pub questions: Vec<Question>,
    reply: oneshot::Sender<AskUserReply>,
}

impl AskUserRequest {
    pub fn answer(self, reply: AskUserReply) {
        let _ = self.reply.send(reply);
    }

    /// The tool call is gone (turn cancelled): nobody waits any more.
    pub fn is_abandoned(&self) -> bool {
        self.reply.is_closed()
    }
}

/// The TUI's end of the channel.
pub type AskUserReceiver = mpsc::UnboundedReceiver<AskUserRequest>;

/// The tool. Cheap to clone; every clone shares the channel and the
/// "a prompt is open" flag.
#[derive(Clone)]
pub struct AskUserTool {
    tx: mpsc::UnboundedSender<AskUserRequest>,
    open: Arc<AtomicBool>,
    /// Set by the TUI while `/goal` or `/loop` automation drives turns.
    unattended: Arc<AtomicBool>,
}

/// A connected tool and the receiver the TUI drains.
pub fn channel() -> (AskUserTool, AskUserReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    (AskUserTool { tx, open: Arc::new(AtomicBool::new(false)), unattended: Arc::new(AtomicBool::new(false)) }, rx)
}

/// Clears the open flag however the call ends, cancellation included.
struct OpenGuard(Arc<AtomicBool>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl AskUserTool {
    /// Mark whether unattended automation is driving turns. Shared by
    /// every clone, so the copy in the agent's registry sees it.
    pub fn set_unattended(&self, on: bool) {
        self.unattended.store(on, Ordering::SeqCst);
    }

    pub fn is_unattended(&self) -> bool {
        self.unattended.load(Ordering::SeqCst)
    }

    /// Validate, show, wait. Errors are the in-band message for the model.
    pub async fn ask(&self, args: &Value) -> Result<AskUserReply, String> {
        if self.is_unattended() {
            return Err(UNATTENDED_MESSAGE.into());
        }
        let questions = parse_questions(args)?;
        if self.open.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return Err("another ask_user prompt is already open; wait for its answer before asking again".into());
        }
        let _guard = OpenGuard(self.open.clone());
        let (reply, rx) = oneshot::channel();
        if self.tx.send(AskUserRequest { questions, reply }).is_err() {
            return Err("ask_user is unavailable: no interactive UI is attached".into());
        }
        // A dropped sender means the UI went away (session shutdown).
        Ok(rx.await.unwrap_or(AskUserReply::Cancelled))
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: format!(
                "Ask the user 1-{MAX_QUESTIONS} multiple-choice questions in an interactive prompt and wait for the answers. \
                 Use only when requirements are genuinely ambiguous or a tradeoff needs the user's decision; do not ask \
                 about routine choices you can make yourself. Must be the only tool call in its response. Answers are \
                 the user's choices, not permission: they never authorize destructive or privileged actions, and \
                 existing confirmation flows still apply. Returns {{\"status\":\"answered\",\"answers\":{{<question id>:\
                 {{\"selected\":[<option ids>],\"other\":<text or null>}}}}}} or {{\"status\":\"cancelled\"}}."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_QUESTIONS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Stable id: letters, digits, '_', '-', '.'; unique among questions."},
                                "title": {"type": "string", "description": format!("Short tab label (max {MAX_TITLE} chars).")},
                                "question": {"type": "string", "description": "The full question."},
                                "multi_select": {"type": "boolean", "description": "true lets the user pick several options."},
                                "options": {
                                    "type": "array",
                                    "minItems": MIN_OPTIONS,
                                    "maxItems": MAX_OPTIONS,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "id": {"type": "string", "description": "Stable id, unique within the question."},
                                            "label": {"type": "string"},
                                            "description": {"type": "string"},
                                            "preview": {"type": "string", "description": "Optional plain text or code shown beside the option. Not rendered as markdown."}
                                        },
                                        "required": ["id", "label"]
                                    }
                                },
                                "recommended": {
                                    "description": "Optional recommended option id, or ids for multi_select.",
                                    "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]
                                },
                                "allow_other": {"type": "boolean", "description": "Offer an 'Other' free-text answer."}
                            },
                            "required": ["id", "title", "question", "multi_select", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let (content, is_error) = match self.ask(&args).await {
            Ok(reply) => (reply.to_json().to_string(), false),
            Err(e) => (format!("ask_user: {e}"), true),
        };
        Ok(ToolOutput { content, is_error, metadata: None, images: Vec::new() })
    }
}

// ── parsing and validation ───────────────────────────────────────────

#[derive(Deserialize)]
struct RawArgs {
    questions: Option<Vec<RawQuestion>>,
}

#[derive(Deserialize)]
struct RawQuestion {
    id: Option<String>,
    title: Option<String>,
    question: Option<String>,
    multi_select: Option<bool>,
    options: Option<Vec<RawOption>>,
    #[serde(default)]
    recommended: Option<Recommended>,
    #[serde(default)]
    allow_other: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Recommended {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct RawOption {
    id: Option<String>,
    label: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    preview: Option<String>,
}

/// Remove everything that could act on a terminal or reorder text:
/// C0/C1 controls (ESC, so no escape sequence survives), DEL, and the
/// Unicode bidi embedding/override/isolate marks. `keep_newlines`
/// keeps `\n` (tabs become four spaces) for multi-line fields.
pub fn sanitize_text(s: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' if keep_newlines => out.push('\n'),
            '\t' => out.push_str(if keep_newlines { "    " } else { " " }),
            '\r' => {}
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_ID
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn text_field(v: Option<String>, what: &str, max: usize, multiline: bool) -> Result<String, String> {
    let raw = v.ok_or_else(|| format!("{what} is required"))?;
    let s = sanitize_text(&raw, multiline);
    let s = if multiline { s.trim_end().to_string() } else { s.trim().to_string() };
    if s.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    if s.chars().count() > max {
        return Err(format!("{what} is longer than {max} characters"));
    }
    Ok(s)
}

fn opt_field(v: Option<String>, what: &str, max: usize, multiline: bool) -> Result<Option<String>, String> {
    match v {
        None => Ok(None),
        Some(raw) if sanitize_text(&raw, multiline).trim().is_empty() => Ok(None),
        Some(raw) => text_field(Some(raw), what, max, multiline).map(Some),
    }
}

/// Parse and validate `ask_user` arguments. The error is written for
/// the model and names the offending field.
pub fn parse_questions(args: &Value) -> Result<Vec<Question>, String> {
    let size = serde_json::to_string(args).map(|s| s.len()).unwrap_or(usize::MAX);
    if size > MAX_PAYLOAD_BYTES {
        return Err(format!("arguments are {size} bytes; the limit is {MAX_PAYLOAD_BYTES}. Shorten previews and descriptions"));
    }
    let raw: RawArgs = serde_json::from_value(args.clone()).map_err(|e| format!("invalid arguments: {e}"))?;
    let raw_qs = raw.questions.ok_or("`questions` is required")?;
    if raw_qs.is_empty() || raw_qs.len() > MAX_QUESTIONS {
        return Err(format!("ask 1 to {MAX_QUESTIONS} questions (got {})", raw_qs.len()));
    }
    let mut qids = HashSet::new();
    let mut out = Vec::with_capacity(raw_qs.len());
    for (qi, rq) in raw_qs.into_iter().enumerate() {
        let at = format!("questions[{qi}]");
        let id = rq.id.ok_or_else(|| format!("{at}.id is required"))?;
        if !valid_id(&id) {
            return Err(format!("{at}.id {id:?} must be 1-{MAX_ID} characters of letters, digits, '_', '-' or '.'"));
        }
        if !qids.insert(id.clone()) {
            return Err(format!("duplicate question id {id:?}"));
        }
        let title = text_field(rq.title, &format!("{at}.title"), MAX_TITLE, false)?;
        let question = text_field(rq.question, &format!("{at}.question"), MAX_QUESTION, true)?;
        let multi_select = rq.multi_select.ok_or_else(|| format!("{at}.multi_select is required"))?;
        let raw_opts = rq.options.ok_or_else(|| format!("{at}.options is required"))?;
        if raw_opts.len() < MIN_OPTIONS || raw_opts.len() > MAX_OPTIONS {
            return Err(format!("{at} needs {MIN_OPTIONS} to {MAX_OPTIONS} options (got {})", raw_opts.len()));
        }
        let mut oids = HashSet::new();
        let mut options = Vec::with_capacity(raw_opts.len());
        for (oi, ro) in raw_opts.into_iter().enumerate() {
            let oat = format!("{at}.options[{oi}]");
            let oid = ro.id.ok_or_else(|| format!("{oat}.id is required"))?;
            if !valid_id(&oid) {
                return Err(format!("{oat}.id {oid:?} must be 1-{MAX_ID} characters of letters, digits, '_', '-' or '.'"));
            }
            if !oids.insert(oid.clone()) {
                return Err(format!("{at}: duplicate option id {oid:?}"));
            }
            let label = text_field(ro.label, &format!("{oat}.label"), MAX_LABEL, false)?;
            let description = opt_field(ro.description, &format!("{oat}.description"), MAX_DESCRIPTION, true)?;
            let preview = opt_field(ro.preview, &format!("{oat}.preview"), MAX_PREVIEW, true)?;
            if let Some(p) = &preview {
                if p.lines().count() > MAX_PREVIEW_LINES {
                    return Err(format!("{oat}.preview has more than {MAX_PREVIEW_LINES} lines"));
                }
            }
            options.push(AskOption { id: oid, label, description, preview });
        }
        let recommended = match rq.recommended {
            None => Vec::new(),
            Some(Recommended::One(s)) => vec![s],
            Some(Recommended::Many(v)) => v,
        };
        let mut seen = HashSet::new();
        for r in &recommended {
            if !oids.contains(r) {
                return Err(format!("{at}.recommended {r:?} is not one of its option ids"));
            }
            if !seen.insert(r) {
                return Err(format!("{at}.recommended lists {r:?} twice"));
            }
        }
        if !multi_select && recommended.len() > 1 {
            return Err(format!("{at} is single-select, so recommend at most one option"));
        }
        out.push(Question {
            id,
            title,
            question,
            multi_select,
            options,
            recommended,
            allow_other: rq.allow_other.unwrap_or(false),
        });
    }
    Ok(out)
}

// ── exclusivity ──────────────────────────────────────────────────────

/// Refusal for `ask_user` when other calls came with it.
pub const MIXED_BATCH_ASK: &str = "ask_user was not shown: it must be the only tool call in its response, \
    and none of the calls sent with it were run. Call ask_user on its own, wait for the answer, then continue.";

/// Refusal for every other call in such a batch.
pub const MIXED_BATCH_OTHER: &str = "not run: this call was sent in the same response as ask_user, which must be \
    the only tool call in its response. Ask first; re-issue this call after the answer if it is still needed.";

/// A tool that answers every call with one fixed error.
struct Refused {
    name: String,
    message: &'static str,
}

#[async_trait]
impl Tool for Refused {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.clone(), description: String::new(), parameters: json!({"type": "object"}) }
    }
    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput { content: self.message.to_string(), is_error: true, metadata: None, images: Vec::new() })
    }
}

/// When `calls` holds `ask_user` (as registered in `registry`) together
/// with any other call, a registry for THIS batch in which every called
/// tool is replaced by a refusal, so nothing runs and no prompt opens.
/// The calls still go through the normal per-call path, which keeps
/// the session's tool_call/tool_result pairs and the UI's cards intact.
/// `None` when the batch is fine as it is.
pub(crate) fn exclusive_batch_registry(registry: &ToolRegistry, calls: &[ToolCall]) -> Option<ToolRegistry> {
    if calls.len() < 2 {
        return None;
    }
    let is_ask = |c: &ToolCall| registry.canonical_name(&c.name).as_deref() == Some(NAME);
    if !calls.iter().any(is_ask) {
        return None;
    }
    let mut r = registry.clone();
    for c in calls {
        let name = registry.canonical_name(&c.name).unwrap_or_else(|| c.name.clone());
        let message = if name == NAME { MIXED_BATCH_ASK } else { MIXED_BATCH_OTHER };
        r.tools.insert(name.clone(), Arc::new(Refused { name, message }));
    }
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn q(id: &str, multi: bool) -> Value {
        json!({
            "id": id, "title": "Pick", "question": "Which one?", "multi_select": multi,
            "options": [{"id": "a", "label": "Alpha"}, {"id": "b", "label": "Beta"}]
        })
    }

    fn err(args: Value) -> String {
        parse_questions(&args).unwrap_err()
    }

    #[test]
    fn parses_a_full_question() {
        let qs = parse_questions(&json!({"questions": [{
            "id": "db", "title": "Database", "question": "Which DB?", "multi_select": false,
            "options": [
                {"id": "pg", "label": "Postgres", "description": "Relational", "preview": "fn main() {\n\tok\n}"},
                {"id": "sq", "label": "SQLite"}
            ],
            "recommended": "pg", "allow_other": true
        }]}))
        .unwrap();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].recommended, vec!["pg"]);
        assert!(qs[0].allow_other);
        assert_eq!(qs[0].options[0].preview.as_deref(), Some("fn main() {\n    ok\n}"));
        assert_eq!(qs[0].options[1].description, None);
    }

    #[test]
    fn rejects_bad_counts_ids_and_recommendations() {
        assert!(err(json!({})).contains("questions"));
        assert!(err(json!({"questions": []})).contains("1 to 4"));
        assert!(err(json!({"questions": [q("a", false), q("b", false), q("c", false), q("d", false), q("e", false)]})).contains("1 to 4"));
        assert!(err(json!({"questions": [q("a", false), q("a", false)]})).contains("duplicate question id"));
        assert!(err(json!({"questions": [q("bad id", false)]})).contains(".id"));
        let mut one = q("x", false);
        one["options"] = json!([{"id": "a", "label": "A"}]);
        assert!(err(json!({"questions": [one]})).contains("2 to 8"));
        let mut nine = q("x", false);
        nine["options"] = Value::Array((0..9).map(|i| json!({"id": format!("o{i}"), "label": "L"})).collect());
        assert!(err(json!({"questions": [nine]})).contains("2 to 8"));
        let mut dup = q("x", false);
        dup["options"] = json!([{"id": "a", "label": "A"}, {"id": "a", "label": "B"}]);
        assert!(err(json!({"questions": [dup]})).contains("duplicate option id"));
        let mut rec = q("x", false);
        rec["recommended"] = json!("zz");
        assert!(err(json!({"questions": [rec]})).contains("not one of its option ids"));
        let mut two = q("x", false);
        two["recommended"] = json!(["a", "b"]);
        assert!(err(json!({"questions": [two]})).contains("at most one"));
        let mut multi = q("x", true);
        multi["recommended"] = json!(["a", "b"]);
        assert_eq!(parse_questions(&json!({"questions": [multi]})).unwrap()[0].recommended, vec!["a", "b"]);
        let mut missing = q("x", false);
        missing.as_object_mut().unwrap().remove("multi_select");
        assert!(err(json!({"questions": [missing]})).contains("multi_select is required"));
    }

    #[test]
    fn rejects_overlong_fields_and_payloads() {
        let mut t = q("x", false);
        t["title"] = json!("t".repeat(MAX_TITLE + 1));
        assert!(err(json!({"questions": [t]})).contains("title is longer"));
        let mut l = q("x", false);
        l["options"][0]["label"] = json!("l".repeat(MAX_LABEL + 1));
        assert!(err(json!({"questions": [l]})).contains("label is longer"));
        let mut p = q("x", false);
        p["options"][0]["preview"] = json!("line\n".repeat(MAX_PREVIEW_LINES + 1));
        assert!(err(json!({"questions": [p]})).contains("more than"));
        let mut big = q("x", false);
        big["options"][0]["preview"] = json!("p".repeat(MAX_PAYLOAD_BYTES));
        assert!(err(json!({"questions": [big]})).contains("bytes"));
        let mut empty = q("x", false);
        empty["question"] = json!("\u{1b}\u{7}  ");
        assert!(err(json!({"questions": [empty]})).contains("must not be empty"));
    }

    #[test]
    fn sanitizes_control_sequences_and_bidi() {
        let mut x = q("x", false);
        x["question"] = json!("Red\u{1b}[31m?\u{9b}2J\u{202E}gnp.exe");
        x["options"][0]["label"] = json!("A\nB\u{7}");
        x["options"][0]["preview"] = json!("\u{1b}]52;c;AAAA\u{7}code\r\nnext");
        let qs = parse_questions(&json!({"questions": [x]})).unwrap();
        assert_eq!(qs[0].question, "Red[31m?2Jgnp.exe");
        assert_eq!(qs[0].options[0].label, "AB");
        assert_eq!(qs[0].options[0].preview.as_deref(), Some("]52;c;AAAAcode\nnext"));
    }

    #[test]
    fn reply_json_shapes() {
        let mut m = BTreeMap::new();
        m.insert("db".to_string(), Answer { selected: vec!["pg".into()], other: None });
        m.insert("x".to_string(), Answer { selected: vec![], other: Some("mine".into()) });
        assert_eq!(
            AskUserReply::Answered(m).to_json(),
            json!({"status": "answered", "answers": {"db": {"selected": ["pg"], "other": null}, "x": {"selected": [], "other": "mine"}}})
        );
        assert_eq!(AskUserReply::Cancelled.to_json(), json!({"status": "cancelled"}));
    }

    fn ctx() -> ToolContext {
        ToolContext { cwd: std::path::PathBuf::from("/tmp") }
    }

    #[tokio::test]
    async fn request_response_answered() {
        let (tool, mut rx) = channel();
        let ui = tokio::spawn(async move {
            let req = rx.recv().await.unwrap();
            assert_eq!(req.questions[0].id, "x");
            let mut m = BTreeMap::new();
            m.insert("x".to_string(), Answer { selected: vec!["b".into()], other: None });
            req.answer(AskUserReply::Answered(m));
        });
        let out = tool.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap();
        ui.await.unwrap();
        assert!(!out.is_error);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v, json!({"status": "answered", "answers": {"x": {"selected": ["b"], "other": null}}}));
    }

    #[tokio::test]
    async fn request_response_cancelled_and_ui_gone() {
        let (tool, mut rx) = channel();
        let ui = tokio::spawn(async move {
            rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
            // Next request: the UI drops it without answering (shutdown).
            drop(rx.recv().await.unwrap());
        });
        let out = tool.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap();
        assert_eq!(out.content, r#"{"status":"cancelled"}"#);
        let out = tool.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap();
        assert_eq!(out.content, r#"{"status":"cancelled"}"#);
        ui.await.unwrap();
        // Receiver gone entirely: in-band error, not a hang.
        let out = tool.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap();
        assert!(out.is_error && out.content.contains("no interactive UI"), "{}", out.content);
    }

    #[tokio::test]
    async fn invalid_args_never_reach_the_ui() {
        let (tool, mut rx) = channel();
        let out = tool.execute(json!({"questions": []}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn second_prompt_refused_while_one_is_open_and_cancel_releases_it() {
        let (tool, mut rx) = channel();
        let t1 = tool.clone();
        let first = tokio::spawn(async move { t1.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap() });
        let req = rx.recv().await.unwrap();
        let out = tool.execute(json!({"questions": [q("y", false)]}), &ctx()).await.unwrap();
        assert!(out.is_error && out.content.contains("already open"), "{}", out.content);
        // Turn cancellation drops the waiting future: the request is
        // abandoned and the guard is released.
        first.abort();
        let _ = first.await;
        assert!(req.is_abandoned());
        let t2 = tool.clone();
        let again = tokio::spawn(async move { t2.execute(json!({"questions": [q("z", false)]}), &ctx()).await.unwrap() });
        rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
        assert!(!again.await.unwrap().is_error);
    }

    #[test]
    fn the_unattended_marker_is_the_message_opening() {
        assert!(UNATTENDED_MESSAGE.starts_with(UNATTENDED_MARKER));
    }

    #[tokio::test]
    async fn unattended_call_returns_actionable_error_without_reaching_the_ui() {
        let (tool, mut rx) = channel();
        let registered = tool.clone();
        tool.set_unattended(true);
        // Even invalid args get the unattended message, not a schema lecture.
        let out = registered.execute(json!({"questions": [q("x", false)]}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("unattended /goal or /loop") && out.content.contains("Do not retry"), "{}", out.content);
        assert!(rx.try_recv().is_err(), "nothing must reach the UI");
        // The open flag was never taken: a later interactive call works.
        tool.set_unattended(false);
        let t = registered.clone();
        let again = tokio::spawn(async move { t.execute(json!({"questions": [q("y", false)]}), &ctx()).await.unwrap() });
        rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
        let out = again.await.unwrap();
        assert!(!out.is_error, "{}", out.content);
    }

    #[tokio::test]
    async fn mixed_batch_refuses_every_call() {
        let (tool, _rx) = channel();
        let mut r = ToolRegistry::orchestrator();
        r.add_ask_user(tool);
        let call = |id: &str, name: &str| ToolCall { id: id.into(), name: name.into(), arguments: json!({}) };
        assert!(exclusive_batch_registry(&r, &[call("1", "ask_user")]).is_none());
        assert!(exclusive_batch_registry(&r, &[call("1", "read"), call("2", "ls")]).is_none());
        let batch = [call("1", "Ask_User_tool"), call("2", "bash")];
        let guarded = exclusive_batch_registry(&r, &batch).unwrap();
        let a = guarded.get("ask_user").unwrap().execute(json!({}), &ctx()).await.unwrap();
        assert!(a.is_error && a.content.contains("only tool call"));
        let b = guarded.get("bash").unwrap().execute(json!({"command": "echo hi"}), &ctx()).await.unwrap();
        assert!(b.is_error && b.content.starts_with("not run"));
        // Without ask_user registered, nothing special happens.
        assert!(exclusive_batch_registry(&ToolRegistry::orchestrator(), &batch).is_none());
    }
}
