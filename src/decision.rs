//! Auto worker routing's optional SystemOne decision service.
//!
//! One Jev-compatible typed-choice request per dispatch: `POST
//! <base_url>/v1/systemone` with `{state: {body, candidates, scenario},
//! model?, questions: {model: choice}}`, where the criteria keys are the
//! eligible worker ids. The answer is read from `answers.model.choice` plus a
//! tolerant `x_systemone` into a [`Decision`]; `confidence` is never
//! thresholded (SystemOne's `needs_review` escalates via [`Decision::pick`]),
//! while a Laya `abstain` or `route = "review"` declines.
//!
//! The service only advises. Every failure is a fixed [`Failure`] label so
//! neither the key, the URL, nor a raw provider error reaches logs or the UI;
//! the caller then picks at random. A process-wide [`Gate`] per service URL
//! allows one request in flight, bounds slot wait + request by the service
//! timeout, and opens a circuit breaker (60 s doubling to 300 s) on failure.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::config::DecisionService;
use crate::worker_routing::WorkerModel;

/// Most options a single choice question may carry.
pub const MAX_OPTIONS: usize = 100;
/// Characters of the task the service sees.
pub const SUMMARY_CHARS: usize = 1_000;
const DESCRIPTION_CHARS: usize = 200;
const ROLE_CHARS: usize = 300;
/// Largest reply body read at all.
const REPLY_BYTES: usize = 64 * 1024;
/// The question id in `questions` / `answers` (reserved by SystemOne for
/// model selection).
pub const QUESTION: &str = "model";
const QUESTION_TEXT: &str = "Which worker model should run this coding task? Prefer the cheapest \
model that can reliably do it; reserve frontier models for hard, ambiguous or high-risk work.";
/// Reasons kept from `x_systemone.reasons`, and characters per reason.
const MAX_REASONS: usize = 8;
const REASON_CHARS: usize = 200;
/// Circuit breaker: first cool-down after a failure, doubling per
/// consecutive failure up to the cap; a success resets it.
pub const COOLDOWN_BASE: Duration = Duration::from_secs(60);
pub const COOLDOWN_MAX: Duration = Duration::from_secs(300);

/// What the service is told about one dispatch.
pub struct Input<'a> {
    pub summary: &'a str,
    pub description: Option<&'a str>,
    pub role: Option<&'a str>,
    pub candidates: &'a [&'a WorkerModel],
    /// `Some(true)` only when the task is known to carry an image.
    pub has_image: Option<bool>,
    /// Measured mean completion latency per worker id, when known.
    pub latency_ms: Option<&'a BTreeMap<String, u64>>,
}

/// Mean completion latency per worker id from the persisted latency stats;
/// models without samples are absent (never invented).
pub(crate) fn latency_ms(stats: &BTreeMap<String, crate::provider::latency::Stats>) -> BTreeMap<String, u64> {
    stats.iter().filter_map(|(k, s)| {
        s.mean_complete_us().filter(|us| us.is_finite() && *us > 0.0).map(|us| (k.clone(), (us / 1000.0).round() as u64))
    }).collect()
}

/// Why a decision was not used. Labels are fixed strings, safe to persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    TooManyOptions,
    KeyMissing,
    TimedOut,
    RequestFailed,
    Unauthorized,
    TooLarge,
    Unprocessable,
    ServerError,
    Rejected,
    InvalidReply,
    Abstained,
    Review,
    Ineligible,
    Misconfigured,
    CoolingDown,
}

impl Failure {
    pub fn label(self) -> &'static str {
        match self {
            Self::TooManyOptions => "too many candidates",
            Self::KeyMissing => "key unavailable",
            Self::TimedOut => "timed out",
            Self::RequestFailed => "request failed",
            Self::Unauthorized => "unauthorized (401)",
            Self::TooLarge => "request too large (413)",
            Self::Unprocessable => "request invalid (422)",
            Self::ServerError => "server error (5xx)",
            Self::Rejected => "request rejected",
            Self::InvalidReply => "invalid reply",
            Self::Abstained => "abstained",
            Self::Review => "routed to review",
            Self::Ineligible => "picked an ineligible model",
            Self::Misconfigured => "invalid configuration",
            Self::CoolingDown => "unavailable (cooling down)",
        }
    }

    /// Failures that say the service itself is unhealthy or unusable and
    /// open the circuit breaker. Per-request problems (422, 413, odd
    /// replies) and local ones (key, config) do not.
    fn trips_breaker(self) -> bool {
        matches!(self, Self::TimedOut | Self::RequestFailed | Self::ServerError | Self::Unauthorized)
    }
}

/// A parsed SystemOne answer to the `model` question.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decision {
    /// `answers.model.choice`, always an eligible worker id.
    pub choice: String,
    pub decision_id: Option<String>,
    /// `x_systemone.fallback_ladder`, restricted to eligible worker ids.
    pub fallback_ladder: Vec<String>,
    /// `x_systemone.reasons`, sanitized and clipped.
    pub reasons: Vec<String>,
    pub needs_review: bool,
    pub explore: bool,
    pub tier: Option<String>,
}

impl Decision {
    /// The worker to run: on `needs_review`, the first frontier model in the
    /// fallback ladder that is among `candidates`; otherwise the choice.
    pub fn pick<'a>(&'a self, candidates: &[&WorkerModel]) -> &'a str {
        if self.needs_review {
            let frontier = self.fallback_ladder.iter().find(|id| {
                candidates.iter().any(|m| &m.id == *id && crate::models::is_frontier(&m.model))
            });
            if let Some(id) = frontier {
                return id;
            }
        }
        &self.choice
    }

    /// Short single-line route reason: the first service reason (already
    /// sanitized, clipped again to `ROUTE_REASON_CHARS`) plus marks.
    pub fn route_reason(&self) -> String {
        let mut out = String::from("SystemOne");
        match self.reasons.first().map(|r| sanitize(r, ROUTE_REASON_CHARS)).filter(|r| !r.is_empty()) {
            Some(r) => { out.push_str(": "); out.push_str(&r); }
            None => out.push_str(" chose this model"),
        }
        if self.explore { out.push_str(" [explore]"); }
        if self.needs_review { out.push_str(" [needs_review]"); }
        out
    }
}

/// Upper bound on the service reason quoted in a route reason.
pub const ROUTE_REASON_CHARS: usize = 100;

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    let mut out: String = s.chars().take(max).collect();
    if s.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// Single-line, control-free, clipped text from the service.
fn sanitize(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clip(&flat.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

/// The request body.
pub fn body(service: &DecisionService, input: &Input<'_>) -> Value {
    let mut text = clip(input.summary, SUMMARY_CHARS);
    if let Some(d) = input.description.filter(|d| !d.trim().is_empty()) {
        text = format!("[{}] {text}", clip(d, DESCRIPTION_CHARS));
    }
    if let Some(r) = input.role.filter(|r| !r.trim().is_empty()) {
        text.push_str(&format!("\n(role: {})", sanitize(r, ROLE_CHARS)));
    }
    let candidates: Vec<Value> = input.candidates.iter().map(|m| {
        let mut c = Map::new();
        c.insert("name".into(), json!(m.id));
        c.insert("frontier".into(), json!(crate::models::is_frontier(&m.model)));
        if let Some(n) = m.context {
            c.insert("context".into(), json!(n));
        }
        if let Some(v) = m.tags.vision {
            c.insert("image".into(), json!(v));
        }
        if let Some(ms) = input.latency_ms.and_then(|l| l.get(&m.id)) {
            c.insert("avg_latency_ms".into(), json!(ms));
        }
        Value::Object(c)
    }).collect();
    let mut scenario = Map::new();
    scenario.insert("needs_tools".into(), json!(true));
    if input.has_image == Some(true) {
        scenario.insert("has_image".into(), json!(true));
    }
    let criteria: Map<String, Value> = input.candidates.iter()
        .map(|m| (m.id.clone(), json!(crate::worker_routing::describe(m)))).collect();
    let mut body = json!({
        "state": { "body": text, "candidates": candidates, "scenario": scenario },
        "questions": { QUESTION: { "type": "choice", "instructions": QUESTION_TEXT, "criteria": criteria } },
    });
    // A self-hosted SystemOne rejects any `model` but its own reader id, so
    // the key is sent only when one is configured.
    if let Some(model) = service.model() {
        body["model"] = json!(model);
    }
    body
}

/// Read the decision out of a reply. Unknown fields are ignored and
/// `confidence` is never thresholded.
pub fn parse(reply: &[u8], input: &Input<'_>) -> Result<Decision, Failure> {
    let v: Value = serde_json::from_slice(reply).map_err(|_| Failure::InvalidReply)?;
    let answer = v.get("answers").and_then(|a| a.get(QUESTION)).ok_or(Failure::InvalidReply)?;
    // Laya marks declines either on the answer or on the whole reply.
    for scope in [answer, &v] {
        if scope.get("abstain").and_then(Value::as_bool) == Some(true) {
            return Err(Failure::Abstained);
        }
        if scope.get("route").and_then(Value::as_str).is_some_and(|r| r.trim().eq_ignore_ascii_case("review")) {
            return Err(Failure::Review);
        }
    }
    let choice = answer.get("choice").and_then(Value::as_str).map(str::trim)
        .filter(|c| !c.is_empty()).ok_or(Failure::InvalidReply)?;
    let eligible = |id: &str| input.candidates.iter().any(|m| m.id == id);
    if !eligible(choice) {
        return Err(Failure::Ineligible);
    }
    let mut d = Decision { choice: choice.to_owned(), ..Decision::default() };
    let Some(x) = answer.get("x_systemone").filter(|x| x.is_object()) else { return Ok(d) };
    d.decision_id = x.get("decision_id").and_then(Value::as_str)
        .map(|s| sanitize(s, 128)).filter(|s| !s.is_empty());
    if let Some(ladder) = x.get("fallback_ladder").and_then(Value::as_array) {
        for id in ladder.iter().filter_map(Value::as_str).map(str::trim) {
            if eligible(id) && !d.fallback_ladder.iter().any(|x| x == id) {
                d.fallback_ladder.push(id.to_owned());
            }
        }
    }
    if let Some(reasons) = x.get("reasons").and_then(Value::as_array) {
        d.reasons = reasons.iter().filter_map(Value::as_str).map(|r| sanitize(r, REASON_CHARS))
            .filter(|r| !r.is_empty()).take(MAX_REASONS).collect();
    }
    d.needs_review = x.get("needs_review").and_then(Value::as_bool).unwrap_or(false);
    d.explore = x.get("explore").and_then(Value::as_bool).unwrap_or(false);
    d.tier = match x.get("tier") {
        Some(Value::String(s)) => Some(sanitize(s, 32)).filter(|s| !s.is_empty()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    Ok(d)
}

fn loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).is_some_and(|h| {
        h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// Circuit-breaker state for one service.
#[derive(Debug, Default)]
struct Breaker {
    open_until: Option<Instant>,
    /// Consecutive failures since the last success.
    failures: u32,
}

impl Breaker {
    fn cooling(&self, now: Instant) -> bool {
        self.open_until.is_some_and(|t| now < t)
    }

    fn cooldown(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        COOLDOWN_BASE.saturating_mul(1u32 << doublings).min(COOLDOWN_MAX)
    }

    fn record(&mut self, ok: bool, now: Instant) {
        if ok {
            *self = Self::default();
        } else {
            self.failures = self.failures.saturating_add(1);
            self.open_until = Some(now + Self::cooldown(self.failures));
        }
    }
}

/// Per-service gate: a single in-flight slot (the service processes one
/// request at a time on one GPU) plus the circuit breaker. Production uses
/// one gate per service URL for the whole process ([`gate`]).
pub struct Gate {
    slot: tokio::sync::Semaphore,
    breaker: Mutex<Breaker>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::with_clock(Instant::now)
    }
}

impl Gate {
    /// A gate whose breaker reads time from `clock` (tests).
    pub fn with_clock(clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self { slot: tokio::sync::Semaphore::new(1), breaker: Mutex::new(Breaker::default()), clock: Box::new(clock) }
    }

    fn cooling(&self) -> bool {
        let now = (self.clock)();
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).cooling(now)
    }

    fn record(&self, ok: bool) {
        let now = (self.clock)();
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).record(ok, now);
    }
}

/// The process-wide gate for a service URL.
fn gate(url: &str) -> Arc<Gate> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
    let mut map = GATES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.entry(url.to_owned()).or_default().clone()
}

/// Ask the service once through its process-wide gate.
///
/// Total time — waiting for the single in-flight slot plus the request — is
/// bounded by the service timeout. No retries. While the breaker cools down
/// this returns [`Failure::CoolingDown`] at once, without network.
pub async fn ask(
    service: &DecisionService, input: &Input<'_>, env: impl Fn(&str) -> Option<String>,
) -> Result<Decision, Failure> {
    ask_via(&gate(&service.url()), service, input, env).await
}

/// [`ask`] through an explicit gate.
pub async fn ask_via(
    gate: &Gate, service: &DecisionService, input: &Input<'_>, env: impl Fn(&str) -> Option<String>,
) -> Result<Decision, Failure> {
    let deadline = tokio::time::Instant::now() + service.timeout();
    // Loading already validated it; never send to a URL with credentials.
    service.validate().map_err(|_| Failure::Misconfigured)?;
    if input.candidates.len() > MAX_OPTIONS {
        return Err(Failure::TooManyOptions);
    }
    let key = match service.key_env.as_deref() {
        None => None,
        Some(name) => Some(env(name.trim()).filter(|k| !k.trim().is_empty()).ok_or(Failure::KeyMissing)?),
    };
    if gate.cooling() {
        return Err(Failure::CoolingDown);
    }
    let _permit = tokio::time::timeout_at(deadline, gate.slot.acquire()).await
        .map_err(|_| Failure::TimedOut)?.map_err(|_| Failure::RequestFailed)?;
    // The previous holder may have just failed: don't queue behind it.
    if gate.cooling() {
        return Err(Failure::CoolingDown);
    }
    let result = match tokio::time::timeout_at(deadline, request(service, input, key.as_deref(), deadline)).await {
        Ok(r) => r,
        Err(_) => Err(Failure::TimedOut),
    };
    match result {
        Err(f) if f.trips_breaker() => gate.record(false),
        // The service answered: it is healthy, whatever it said.
        _ => gate.record(true),
    }
    result
}

async fn request(
    service: &DecisionService, input: &Input<'_>, key: Option<&str>, deadline: tokio::time::Instant,
) -> Result<Decision, Failure> {
    let url = service.url();
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut builder = crate::net::client_builder().timeout(remaining.max(Duration::from_millis(1)));
    // A local service must not be sent through a configured HTTP proxy.
    if loopback(&url) {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(|_| Failure::RequestFailed)?;
    let mut req = client.post(&url).json(&body(service, input));
    if let Some(key) = key {
        req = req.bearer_auth(key.trim());
    }
    let resp = req.send().await.map_err(|e| if e.is_timeout() { Failure::TimedOut } else { Failure::RequestFailed })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 => Failure::Unauthorized,
            413 => Failure::TooLarge,
            422 => Failure::Unprocessable,
            500..=599 => Failure::ServerError,
            _ => Failure::Rejected,
        });
    }
    if resp.content_length().is_some_and(|n| n > REPLY_BYTES as u64) {
        return Err(Failure::InvalidReply);
    }
    let bytes = resp.bytes().await.map_err(|e| if e.is_timeout() { Failure::TimedOut } else { Failure::RequestFailed })?;
    if bytes.len() > REPLY_BYTES {
        return Err(Failure::InvalidReply);
    }
    parse(&bytes, input)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::Tags;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) fn model(id: &str) -> WorkerModel {
        let (account, model) = id.split_once('/').unwrap();
        WorkerModel { id: id.into(), account: account.into(), model: model.into(), tags: Tags::EMPTY, context: None, max_difficulty: crate::worker_routing::default_max_difficulty(model) }
    }

    pub(crate) fn service(base: &str) -> DecisionService {
        DecisionService { base_url: base.into(), model: Some("jev-1.13.0".into()), key_env: None, timeout_ms: Some(1_000) }
    }

    /// A one-endpoint HTTP server: answers every request with `status` and
    /// `reply` after `delay`, and hands back each raw request it read.
    pub(crate) async fn fake_service(
        status: u16, reply: String, delay: Duration,
    ) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (tx, reply) = (tx.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else { return };
                        if n == 0 { return; }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end].lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                            }).unwrap_or(0);
                            if buf.len() >= end + 4 + len { break; }
                        }
                    }
                    let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
                    tokio::time::sleep(delay).await;
                    let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, rx)
    }

    pub(crate) fn answer(choice: &str, extra: &str) -> String {
        format!(r#"{{"answers":{{"{QUESTION}":{{"type":"choice","choice":"{choice}"{extra}}}}},"model":"jev-1.13.0"}}"#)
    }

    pub(crate) fn input<'a>(candidates: &'a [&'a WorkerModel]) -> Input<'a> {
        Input { summary: "t", description: None, role: None, candidates, has_image: None, latency_ms: None }
    }

    fn frontier(id: &str) -> WorkerModel {
        model(id)
    }

    fn body_of(raw: &str) -> Value {
        serde_json::from_str(&raw[raw.find("\r\n\r\n").unwrap() + 4..]).unwrap()
    }

    #[test]
    fn body_follows_the_systemone_model_question_contract() {
        let (mut a, b) = (model("alpha/m1"), model("beta/claude-opus-5-5"));
        a.context = Some(128_000);
        a.tags.vision = Some(false);
        let long = "x".repeat(SUMMARY_CHARS + 50);
        let lat: BTreeMap<String, u64> = [("alpha/m1".to_string(), 900)].into();
        let input = Input { summary: &long, description: Some("fix it"), role: Some("coder"), candidates: &[&a, &b], has_image: None, latency_ms: Some(&lat) };
        let v = body(&service("http://h"), &input);
        assert_eq!(v["model"], "jev-1.13.0");
        let state = v["state"].as_object().unwrap();
        assert_eq!(state.keys().map(String::as_str).collect::<Vec<_>>(), ["body", "candidates", "scenario"]);
        let text = state["body"].as_str().unwrap();
        assert!(text.starts_with("[fix it] xxx") && text.contains('…') && text.ends_with("(role: coder)"), "{text}");
        assert!(text.chars().count() < SUMMARY_CHARS + 50);
        assert_eq!(state["candidates"], json!([
            {"name": "alpha/m1", "frontier": false, "context": 128000, "image": false, "avg_latency_ms": 900},
            {"name": "beta/claude-opus-5-5", "frontier": true},
        ]));
        assert_eq!(state["scenario"], json!({"needs_tools": true}));
        let q = v["questions"].as_object().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q["model"]["type"], "choice");
        assert!(q["model"]["instructions"].as_str().is_some());
        let criteria = q["model"]["criteria"].as_object().unwrap();
        assert_eq!(criteria.keys().map(String::as_str).collect::<Vec<_>>(), ["alpha/m1", "beta/claude-opus-5-5"]);
        let img = Input { has_image: Some(true), ..input };
        assert_eq!(body(&service("http://h"), &img)["state"]["scenario"], json!({"needs_tools": true, "has_image": true}));
        let no_img = Input { has_image: Some(false), latency_ms: None, ..img };
        assert_eq!(body(&service("http://h"), &no_img)["state"]["scenario"], json!({"needs_tools": true}));
    }

    #[test]
    fn body_includes_model_only_when_configured() {
        let a = model("alpha/m1");
        let cands = [&a];
        let input = input(&cands);
        let mut svc = service("http://h");
        assert_eq!(body(&svc, &input)["model"], "jev-1.13.0");
        svc.model = Some("  padded  ".into());
        assert_eq!(body(&svc, &input)["model"], "padded");
        for unset in [None, Some(String::new()), Some("  ".into())] {
            svc.model = unset;
            let v = body(&svc, &input);
            assert!(!v.as_object().unwrap().contains_key("model"), "{v}");
            assert!(v.get("state").is_some() && v.get("questions").is_some());
        }
    }

    #[test]
    fn parse_reads_x_systemone_tolerantly_without_a_threshold() {
        let (a, b, c) = (model("alpha/m1"), model("beta/m2"), frontier("gamma/claude-opus-5-5"));
        let cands = [&a, &b, &c];
        let input = input(&cands);
        // A low Jev confidence is still accepted: it is not a probability.
        let d = parse(answer("beta/m2", r#","confidence":0.05,"probabilities":{"beta/m2":0.52}"#).as_bytes(), &input).unwrap();
        assert_eq!(d, Decision { choice: "beta/m2".into(), ..Decision::default() });
        let x = r#","x_systemone":{"frontier":false,"tier":2,"fallback_ladder":["beta/m2","outside/x","gamma/claude-opus-5-5","beta/m2"],
            "rejected":[],"reasons":["ok\nline\u0007two","  "],"needs_review":false,"explore":true,"decision_id":"7482f64a","future":{"a":1}}"#;
        let d = parse(answer("beta/m2", x).as_bytes(), &input).unwrap();
        assert_eq!(d, Decision {
            choice: "beta/m2".into(), decision_id: Some("7482f64a".into()),
            fallback_ladder: vec!["beta/m2".into(), "gamma/claude-opus-5-5".into()],
            reasons: vec!["ok line two".into()], needs_review: false, explore: true, tier: Some("2".into()),
        });
        assert_eq!(d.pick(&cands), "beta/m2");
        let long = format!(r#","x_systemone":{{"reasons":["{}"],"tier":"frontier","fallback_ladder":"nope","needs_review":"yes"}}"#, "r".repeat(500));
        let d = parse(answer("alpha/m1", &long).as_bytes(), &input).unwrap();
        assert_eq!(d.reasons[0].chars().count(), REASON_CHARS + 1);
        assert_eq!((d.tier.as_deref(), d.needs_review, d.fallback_ladder.len()), (Some("frontier"), false, 0));
        assert_eq!(parse(answer("alpha/m1", r#","x_systemone":[1]"#).as_bytes(), &input).unwrap().choice, "alpha/m1");
        assert_eq!(parse(answer("alpha/m1", r#","abstain":true"#).as_bytes(), &input), Err(Failure::Abstained));
        assert_eq!(parse(answer("alpha/m1", r#","route":"Review""#).as_bytes(), &input), Err(Failure::Review));
        let top = format!(r#"{{"route":"review","answers":{{"{QUESTION}":{{"choice":"alpha/m1"}}}}}}"#);
        assert_eq!(parse(top.as_bytes(), &input), Err(Failure::Review));
        assert_eq!(parse(answer("delta/m3", "").as_bytes(), &input), Err(Failure::Ineligible));
        for bad in ["", "nope", r#"{"answers":{}}"#, r#"{"answers":{"other":{"choice":"alpha/m1"}}}"#, &answer(" ", "")] {
            assert_eq!(parse(bad.as_bytes(), &input), Err(Failure::InvalidReply), "{bad}");
        }
    }

    #[test]
    fn needs_review_escalates_to_the_first_eligible_frontier_in_the_ladder() {
        let (a, b, c) = (model("alpha/m1"), frontier("beta/gpt-5.6"), frontier("gamma/claude-opus-5-5"));
        let x = r#","x_systemone":{"needs_review":true,"fallback_ladder":["alpha/m1","beta/gpt-5.6","gamma/claude-opus-5-5"]}"#;
        let all = [&a, &b, &c];
        let d = parse(answer("alpha/m1", x).as_bytes(), &input(&all)).unwrap();
        assert!(d.needs_review);
        assert_eq!(d.pick(&all), "beta/gpt-5.6");
        // Not eligible for this dispatch: skipped.
        assert_eq!(d.pick(&[&a, &c]), "gamma/claude-opus-5-5");
        // No frontier in the ladder: keep the choice.
        assert_eq!(d.pick(&[&a]), "alpha/m1");
    }

    #[test]
    fn route_reason_is_one_clipped_sanitized_line_with_marks() {
        let mut d = Decision { choice: "a/m".into(), ..Decision::default() };
        assert_eq!(d.route_reason(), "SystemOne chose this model");
        d.reasons = vec![format!("cheap\n\u{1b}[31m {}", "x".repeat(300)), "second".into()];
        d.explore = true;
        d.needs_review = true;
        let r = d.route_reason();
        assert!(r.starts_with("SystemOne: cheap [31m x"), "{r}");
        assert!(r.ends_with("… [explore] [needs_review]"), "{r}");
        assert!(!r.chars().any(char::is_control) && !r.contains("second"));
        assert!(r.chars().count() <= "SystemOne: ".len() + ROUTE_REASON_CHARS + 1 + " [explore] [needs_review]".len());
    }

    #[tokio::test]
    async fn ask_posts_to_systemone_with_bearer_and_maps_failures_to_fixed_labels() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let cands = [&a, &b];
        let input = Input { summary: "do it", ..input(&cands) };
        let (base, mut seen) = fake_service(200, answer("beta/m2", ""), Duration::ZERO).await;
        let mut svc = service(&base);
        svc.key_env = Some("DECIDE_TEST_KEY".into());
        let env = |k: &str| (k == "DECIDE_TEST_KEY").then(|| "sekret-123".to_string());
        assert_eq!(ask(&svc, &input, env).await.map(|d| d.choice), Ok("beta/m2".into()));
        let raw = seen.recv().await.unwrap();
        assert!(raw.starts_with("POST /v1/systemone HTTP/1.1"), "{raw}");
        assert!(raw.to_ascii_lowercase().contains("authorization: bearer sekret-123"), "{raw}");
        assert_eq!(body_of(&raw)["state"]["body"], "do it");
        // A configured key that is not set falls back without any request.
        assert_eq!(ask(&svc, &input, |_| None).await, Err(Failure::KeyMissing));
        assert!(seen.try_recv().is_err());
        // Without key_env no Authorization header is sent.
        svc.key_env = None;
        ask(&svc, &input, |_| None).await.unwrap();
        assert!(!seen.recv().await.unwrap().to_ascii_lowercase().contains("authorization"));

        let leak = r#"{"detail":"provider exploded: key sekret"}"#;
        for (status, want) in [(401, Failure::Unauthorized), (413, Failure::TooLarge), (422, Failure::Unprocessable),
                               (500, Failure::ServerError), (503, Failure::ServerError), (404, Failure::Rejected)] {
            let (base, mut seen) = fake_service(status, leak.into(), Duration::ZERO).await;
            assert_eq!(ask_via(&Gate::default(), &service(&base), &input, |_| None).await, Err(want), "{status}");
            seen.recv().await.unwrap();
            assert!(seen.try_recv().is_err(), "{status}: no retry");
            assert!(!want.label().contains("sekret") && !want.label().contains("127.0.0.1"));
        }
        let (base, _) = fake_service(200, answer("alpha/m1", ""), Duration::from_secs(5)).await;
        let mut slow = service(&base);
        slow.timeout_ms = Some(100);
        let started = std::time::Instant::now();
        assert_eq!(ask_via(&Gate::default(), &slow, &input, |_| None).await, Err(Failure::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(ask_via(&Gate::default(), &service("http://127.0.0.1:1"), &input, |_| None).await, Err(Failure::RequestFailed));
        assert_eq!(ask(&service(&format!("http://u:p@{}", base.trim_start_matches("http://"))), &input, |_| None).await, Err(Failure::Misconfigured));
        let many: Vec<WorkerModel> = (0..=MAX_OPTIONS).map(|i| model(&format!("a/m{i}"))).collect();
        let refs: Vec<&WorkerModel> = many.iter().collect();
        let too_many = Input { candidates: &refs, ..input };
        assert_eq!(ask(&service(&base), &too_many, |_| None).await, Err(Failure::TooManyOptions));
    }

    /// A gate on a manual clock.
    fn manual_gate() -> (Arc<Gate>, Arc<Mutex<Instant>>) {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock = now.clone();
        (Arc::new(Gate::with_clock(move || *clock.lock().unwrap())), now)
    }

    #[test]
    fn cooldown_doubles_and_caps() {
        let got: Vec<u64> = (1..=6).map(|n| Breaker::cooldown(n).as_secs()).collect();
        assert_eq!(got, [60, 120, 240, 300, 300, 300]);
        assert_eq!(Breaker::cooldown(u32::MAX), COOLDOWN_MAX);
    }

    #[tokio::test]
    async fn breaker_opens_skips_without_network_and_recovers() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let cands = [&a, &b];
        let input = input(&cands);
        let (gate, now) = manual_gate();
        let advance = |s: u64| { let mut t = now.lock().unwrap(); *t += Duration::from_secs(s); };
        let (bad, mut bad_seen) = fake_service(503, "{}".into(), Duration::ZERO).await;
        let bad = service(&bad);
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::ServerError));
        bad_seen.recv().await.unwrap();
        // Cooling down: immediate, no request.
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::CoolingDown));
        assert_eq!(Failure::CoolingDown.label(), "unavailable (cooling down)");
        advance(59);
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::CoolingDown));
        assert!(bad_seen.try_recv().is_err());
        // Half-open after 60 s; a second failure doubles the cool-down.
        advance(1);
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::ServerError));
        bad_seen.recv().await.unwrap();
        advance(119);
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::CoolingDown));
        advance(1);
        // The service is back: success resets the breaker.
        let (good, _) = fake_service(200, answer("alpha/m1", ""), Duration::ZERO).await;
        let good = service(&good);
        assert_eq!(ask_via(&gate, &good, &input, |_| None).await.unwrap().choice, "alpha/m1");
        assert_eq!(ask_via(&gate, &bad, &input, |_| None).await, Err(Failure::ServerError));
        advance(60);
        // Back to the base cool-down, not 240 s.
        assert_eq!(ask_via(&gate, &good, &input, |_| None).await.unwrap().choice, "alpha/m1");
        // Per-request problems do not open the breaker.
        let (unproc, _) = fake_service(422, "{}".into(), Duration::ZERO).await;
        assert_eq!(ask_via(&gate, &service(&unproc), &input, |_| None).await, Err(Failure::Unprocessable));
        assert_eq!(ask_via(&gate, &good, &input, |_| None).await.unwrap().choice, "alpha/m1");
    }

    #[tokio::test]
    async fn one_request_in_flight_and_waiters_give_up_within_their_own_timeout() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let cands = [&a, &b];
        let gate = Arc::new(Gate::default());
        let (base, mut seen) = fake_service(200, answer("alpha/m1", ""), Duration::from_millis(400)).await;
        let mut long = service(&base);
        long.timeout_ms = Some(2_000);
        let mut short = long.clone();
        short.timeout_ms = Some(100);
        let (g, l2, a2, b2) = (gate.clone(), long.clone(), a.clone(), b.clone());
        let first = tokio::spawn(async move { ask_via(&g, &l2, &input(&[&a2, &b2]), |_| None).await });
        seen.recv().await.unwrap();
        let started = std::time::Instant::now();
        // Slot busy: the short-timeout waiter gives up without a request.
        assert_eq!(ask_via(&gate, &short, &input(&cands), |_| None).await, Err(Failure::TimedOut));
        assert!(started.elapsed() < Duration::from_millis(350), "{:?}", started.elapsed());
        assert!(seen.try_recv().is_err(), "only one in flight");
        assert_eq!(first.await.unwrap().unwrap().choice, "alpha/m1");
        // A waiter that times out in the queue is not a service failure.
        assert!(!gate.cooling());
    }

    #[tokio::test]
    async fn a_parallel_batch_against_a_dead_server_is_not_serialized() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        // Accepts connections and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await { held.push(s); }
        });
        let mut svc = service(&base);
        svc.timeout_ms = Some(300);
        let gate = Arc::new(Gate::default());
        let started = std::time::Instant::now();
        let tasks: Vec<_> = (0..8).map(|_| {
            let (gate, svc, a, b) = (gate.clone(), svc.clone(), a.clone(), b.clone());
            tokio::spawn(async move { ask_via(&gate, &svc, &input(&[&a, &b]), |_| None).await })
        }).collect();
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.unwrap());
        }
        // 8 × 300 ms serialized would be 2.4 s; each caller is bounded by its own timeout.
        assert!(started.elapsed() < Duration::from_millis(1_000), "{:?}", started.elapsed());
        // Waiters time out in the queue or, once the holder failed, see the open breaker.
        assert!(results.iter().all(|r| matches!(r, Err(Failure::TimedOut | Failure::CoolingDown))), "{results:?}");
        // The breaker is now open: the next dispatch returns at once.
        let t = std::time::Instant::now();
        assert_eq!(ask_via(&gate, &svc, &input(&[&a, &b]), |_| None).await, Err(Failure::CoolingDown));
        assert!(t.elapsed() < Duration::from_millis(50));
    }
}
