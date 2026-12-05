//! Auto worker routing's optional SystemOne decision service.
//!
//! One Jev-compatible typed-choice request per dispatch: `POST
//! <base_url>/v1/systemone` with `{state, model, questions}`, where the only
//! question is a `choice` whose criteria are the eligible candidates. The
//! answer is read from `answers.<id>.choice`; Jev's `confidence` and Laya's
//! `prediction_set` are tolerated and ignored (there is no confidence
//! threshold), while a Laya `abstain` or `route = "review"` declines.
//!
//! The service only advises. Every failure — missing key, too many options,
//! transport error, timeout, a non-2xx, an unparseable reply, a pick outside
//! the eligible set — is reported as a fixed [`Failure`] label so neither the
//! key, the URL, nor a raw provider error reaches logs or the UI; the caller
//! then picks at random. The state carries only a clipped task summary, the
//! dispatch description and role; candidates carry only their roster
//! metadata.

use serde_json::{json, Map, Value};

use crate::config::DecisionService;
use crate::worker_routing::WorkerModel;

/// Most options a single choice question may carry.
pub const MAX_OPTIONS: usize = 255;
/// Characters of the task the service sees.
pub const SUMMARY_CHARS: usize = 1_000;
const DESCRIPTION_CHARS: usize = 200;
const ROLE_CHARS: usize = 500;
/// Largest reply body read at all.
const REPLY_BYTES: usize = 64 * 1024;
/// The question id in `questions` / `answers`.
pub const QUESTION: &str = "worker_model";
const QUESTION_TEXT: &str = "Which worker model should run this coding task? Prefer the cheapest \
model that can reliably do it; reserve frontier models for hard, ambiguous or high-risk work.";

/// What the service is told about one dispatch.
pub struct Input<'a> {
    pub summary: &'a str,
    pub description: Option<&'a str>,
    pub role: Option<&'a str>,
    pub candidates: &'a [&'a WorkerModel],
}

/// Why a decision was not used. Labels are fixed strings, safe to persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    TooManyOptions,
    KeyMissing,
    TimedOut,
    RequestFailed,
    Rejected,
    InvalidReply,
    Abstained,
    Review,
    Ineligible,
    Misconfigured,
}

impl Failure {
    pub fn label(self) -> &'static str {
        match self {
            Self::TooManyOptions => "too many candidates",
            Self::KeyMissing => "key unavailable",
            Self::TimedOut => "timed out",
            Self::RequestFailed => "request failed",
            Self::Rejected => "request rejected",
            Self::InvalidReply => "invalid reply",
            Self::Abstained => "abstained",
            Self::Review => "routed to review",
            Self::Ineligible => "picked an ineligible model",
            Self::Misconfigured => "invalid configuration",
        }
    }
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    let mut out: String = s.chars().take(max).collect();
    if s.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// The request body.
pub fn body(service: &DecisionService, input: &Input<'_>) -> Value {
    let mut state = Map::new();
    state.insert("task_summary".into(), json!(clip(input.summary, SUMMARY_CHARS)));
    if let Some(d) = input.description.filter(|d| !d.trim().is_empty()) {
        state.insert("description".into(), json!(clip(d, DESCRIPTION_CHARS)));
    }
    if let Some(r) = input.role.filter(|r| !r.trim().is_empty()) {
        state.insert("role".into(), json!(clip(r, ROLE_CHARS)));
    }
    let criteria: Map<String, Value> = input.candidates.iter().map(|m| {
        (m.id.clone(), json!(format!("tier | cost score | speed score | context | tags: {}", crate::worker_routing::describe(m))))
    }).collect();
    json!({
        "state": state,
        "model": service.model.trim(),
        "questions": { QUESTION: { "type": "choice", "question": QUESTION_TEXT, "criteria": criteria } },
    })
}

/// Read the chosen candidate id out of a reply.
pub fn parse(reply: &[u8], input: &Input<'_>) -> Result<String, Failure> {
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
    input.candidates.iter().find(|m| m.id == choice).map(|m| m.id.clone()).ok_or(Failure::Ineligible)
}

fn loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).is_some_and(|h| {
        h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// Ask the service once. Bounded by the service's timeout end to end.
pub async fn ask(
    service: &DecisionService, input: &Input<'_>, env: impl Fn(&str) -> Option<String>,
) -> Result<String, Failure> {
    // Loading already validated it; never send to a URL with credentials.
    service.validate().map_err(|_| Failure::Misconfigured)?;
    if input.candidates.len() > MAX_OPTIONS {
        return Err(Failure::TooManyOptions);
    }
    let key = match service.key_env.as_deref() {
        None => None,
        Some(name) => Some(env(name.trim()).filter(|k| !k.trim().is_empty()).ok_or(Failure::KeyMissing)?),
    };
    let url = service.url();
    let timeout = service.timeout();
    let mut builder = crate::net::client_builder().timeout(timeout);
    // A local service must not be sent through a configured HTTP proxy.
    if loopback(&url) {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(|_| Failure::RequestFailed)?;
    let call = async {
        let mut req = client.post(&url).json(&body(service, input));
        if let Some(key) = &key {
            req = req.bearer_auth(key.trim());
        }
        let resp = req.send().await.map_err(|e| if e.is_timeout() { Failure::TimedOut } else { Failure::RequestFailed })?;
        if !resp.status().is_success() {
            return Err(Failure::Rejected);
        }
        if resp.content_length().is_some_and(|n| n > REPLY_BYTES as u64) {
            return Err(Failure::InvalidReply);
        }
        let bytes = resp.bytes().await.map_err(|e| if e.is_timeout() { Failure::TimedOut } else { Failure::RequestFailed })?;
        if bytes.len() > REPLY_BYTES {
            return Err(Failure::InvalidReply);
        }
        parse(&bytes, input)
    };
    tokio::time::timeout(timeout, call).await.map_err(|_| Failure::TimedOut)?
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::Tags;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) fn model(id: &str) -> WorkerModel {
        let (account, model) = id.split_once('/').unwrap();
        WorkerModel { id: id.into(), account: account.into(), model: model.into(), tags: Tags::EMPTY, context: None }
    }

    pub(crate) fn service(base: &str) -> DecisionService {
        DecisionService { base_url: base.into(), model: "jev-1.13.0".into(), key_env: None, timeout_ms: Some(1_000) }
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

    #[test]
    fn body_is_a_single_choice_over_eligible_candidates_with_minimal_state() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let long = "x".repeat(SUMMARY_CHARS + 50);
        let input = Input { summary: &long, description: Some("fix it"), role: Some("coder"), candidates: &[&a, &b] };
        let v = body(&service("http://h"), &input);
        assert_eq!(v["model"], "jev-1.13.0");
        let state = v["state"].as_object().unwrap();
        assert_eq!(state.keys().map(String::as_str).collect::<Vec<_>>(), ["description", "role", "task_summary"]);
        assert_eq!(state["task_summary"].as_str().unwrap().chars().count(), SUMMARY_CHARS + 1);
        let q = v["questions"].as_object().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[QUESTION]["type"], "choice");
        let criteria = q[QUESTION]["criteria"].as_object().unwrap();
        assert_eq!(criteria.keys().map(String::as_str).collect::<Vec<_>>(), ["alpha/m1", "beta/m2"]);
    }

    #[test]
    fn parse_tolerates_jev_and_laya_fields_without_a_threshold() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let input = Input { summary: "t", description: None, role: None, candidates: &[&a, &b] };
        // A low Jev confidence is still accepted: it is not a probability.
        assert_eq!(parse(answer("beta/m2", r#","confidence":0.05,"probabilities":{"beta/m2":0.52}"#).as_bytes(), &input), Ok("beta/m2".into()));
        assert_eq!(parse(answer("alpha/m1", r#","prediction_set":["alpha/m1","beta/m2"],"abstain":false,"route":"auto""#).as_bytes(), &input), Ok("alpha/m1".into()));
        assert_eq!(parse(answer("alpha/m1", r#","abstain":true"#).as_bytes(), &input), Err(Failure::Abstained));
        assert_eq!(parse(answer("alpha/m1", r#","route":"Review""#).as_bytes(), &input), Err(Failure::Review));
        let top = format!(r#"{{"route":"review","answers":{{"{QUESTION}":{{"choice":"alpha/m1"}}}}}}"#);
        assert_eq!(parse(top.as_bytes(), &input), Err(Failure::Review));
        assert_eq!(parse(answer("gamma/m3", "").as_bytes(), &input), Err(Failure::Ineligible));
        for bad in ["", "nope", r#"{"answers":{}}"#, r#"{"answers":{"other":{"choice":"alpha/m1"}}}"#, &answer(" ", "")] {
            assert_eq!(parse(bad.as_bytes(), &input), Err(Failure::InvalidReply), "{bad}");
        }
    }

    #[tokio::test]
    async fn ask_posts_to_systemone_with_bearer_and_maps_failures_to_fixed_labels() {
        let (a, b) = (model("alpha/m1"), model("beta/m2"));
        let input = Input { summary: "do it", description: None, role: None, candidates: &[&a, &b] };
        let (base, mut seen) = fake_service(200, answer("beta/m2", ""), Duration::ZERO).await;
        let mut svc = service(&base);
        svc.key_env = Some("DECIDE_TEST_KEY".into());
        let env = |k: &str| (k == "DECIDE_TEST_KEY").then(|| "sekret-123".to_string());
        assert_eq!(ask(&svc, &input, env).await, Ok("beta/m2".into()));
        let raw = seen.recv().await.unwrap();
        assert!(raw.starts_with("POST /v1/systemone HTTP/1.1"), "{raw}");
        assert!(raw.to_ascii_lowercase().contains("authorization: bearer sekret-123"), "{raw}");
        // A configured key that is not set falls back without any request.
        assert_eq!(ask(&svc, &input, |_| None).await, Err(Failure::KeyMissing));
        assert!(seen.try_recv().is_err());
        // Without key_env no Authorization header is sent.
        svc.key_env = None;
        ask(&svc, &input, |_| None).await.unwrap();
        assert!(!seen.recv().await.unwrap().to_ascii_lowercase().contains("authorization"));

        let (base, _) = fake_service(500, r#"{"error":"provider exploded: key sekret"}"#.into(), Duration::ZERO).await;
        assert_eq!(ask(&service(&base), &input, |_| None).await, Err(Failure::Rejected));
        let (base, _) = fake_service(200, answer("alpha/m1", ""), Duration::from_secs(5)).await;
        let mut slow = service(&base);
        slow.timeout_ms = Some(100);
        let started = std::time::Instant::now();
        assert_eq!(ask(&slow, &input, |_| None).await, Err(Failure::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(ask(&service("http://127.0.0.1:1"), &input, |_| None).await, Err(Failure::RequestFailed));
        assert_eq!(ask(&service(&format!("http://u:p@{}", base.trim_start_matches("http://"))), &input, |_| None).await, Err(Failure::Misconfigured));
        let many: Vec<WorkerModel> = (0..=MAX_OPTIONS).map(|i| model(&format!("a/m{i}"))).collect();
        let refs: Vec<&WorkerModel> = many.iter().collect();
        let too_many = Input { candidates: &refs, ..input };
        assert_eq!(ask(&service(&base), &too_many, |_| None).await, Err(Failure::TooManyOptions));
    }
}
