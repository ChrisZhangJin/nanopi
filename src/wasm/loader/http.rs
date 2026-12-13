use super::*;

/// Is `url`'s host covered by `allowlist`?
///
/// The URL comes from the plugin, so it is fully attacker-controlled if
/// the plugin is malicious or compromised. That makes the obvious
/// implementation — `allowlist.iter().any(|e| url.contains(e))` — a
/// hole rather than a shortcut, in exactly the way a raw prefix
/// comparison is a hole for paths (see `resolve_readable`). Three
/// URLs pass a `contains` test against an allowlist of
/// `["api.github.com"]` while pointing somewhere else entirely:
///
///   - `https://evil.com/?x=api.github.com` — in the query string
///   - `https://api.github.com@evil.com/`   — it is userinfo; the host
///     is everything after the LAST `@`
///   - `https://api.github.com.evil.com/`   — a subdomain of a domain
///     the attacker owns
///
/// So the host is extracted and compared as a host. A bare entry
/// matches when the host equals it, or ends with `.` + the entry: the
/// leading dot is what lets `github.com` cover `api.github.com`
/// without also covering `evilgithub.com` or `github.com.evil.com`.
///
/// Three spellings, parsed by [`AllowRule`]:
///
/// | Entry | Matches |
/// |---|---|
/// | `*` | any `http`/`https` host |
/// | `*.example.com` | subdomains of `example.com`, apex excluded |
/// | `example.com` | `example.com` and any subdomain |
///
/// An empty allowlist returns false. That is the documented contract
/// (`config.toml.example`), not an oversight — empty means "no host
/// approved", so `allow_network = true` alone still reaches nothing.
///
/// Only `http` and `https` are accepted. `file://` would otherwise
/// turn the network capability into a filesystem read, sidestepping
/// the separate `allow_fs` gate.
///
/// The host is extracted with the SAME parser the HTTP client uses,
/// which is the only property that actually makes this gate sound. An
/// earlier version hand-rolled the parse, on the reasoning that a
/// dozen lines of `str` work beat a new dependency for one comparison.
/// That reasoning was wrong, and not subtly:
///
///   `https://evil.com\@api.github.com/`
///
/// The hand-rolled version ended the authority at `/`, `?` or `#`, so
/// it saw `evil.com\@api.github.com`, took everything after the last
/// `@`, and matched `api.github.com`. WHATWG — and therefore `url`,
/// and therefore reqwest — treats `\` as an authority terminator for
/// special schemes, so the request went to `evil.com`. Every plugin
/// with `allow_network = true` and any non-empty allowlist could reach
/// any host on the internet. `https://evil.com\.api.github.com/` is the
/// same hole without even needing the `@`.
///
/// The lesson is not "handle backslash too". It is that a validator
/// which parses differently from the executor is a bypass waiting to be
/// found, so the two now share one parser. `url` is not a new
/// dependency in substance: reqwest already links this exact version.
pub(super) fn url_allowed(url: &str, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return false;
    }
    let host = match request_host(url) {
        Some(h) => h,
        None => return false,
    };
    allowlist
        .iter()
        .filter_map(|e| parse_allow_rule(e))
        .any(|rule| rule.matches(&host))
}

/// One parsed `url_allowlist` entry.
///
/// Entries are patterns, not hostnames, because the alternative is
/// asking users to enumerate hosts they cannot know in advance — a
/// plugin that follows links, or fetches whatever the model hands it,
/// has no finite host list. An allowlist that cannot express the
/// intended policy gets switched off wholesale, which is worse than
/// expressing it precisely.
///
/// Note the scheme check in `request_host` applies to every variant,
/// `Any` included: `*` widens which *hosts* are reachable, never which
/// schemes, so `file://` stays outside the network capability.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AllowRule {
    /// `*` — any `http`/`https` host. Explicit, loud, and warned about
    /// at load: it turns the second gate off and leaves
    /// `allow_network` as the only thing standing between the plugin
    /// and the network (including link-local metadata endpoints).
    Any,
    /// `*.example.com` — subdomains only; the apex is NOT matched.
    ///
    /// Glob semantics, deliberately narrower than a bare entry: `*.`
    /// reads as "something, then a dot, then this", and a user who
    /// wanted the apex too can write the bare form. Having both spellings
    /// mean the same thing would leave no way to say "subdomains only".
    Subdomains(String),
    /// `example.com` — the host itself and any subdomain of it. The
    /// original behavior, unchanged.
    Host(String),
}

/// Parse one config entry, or `None` if it names nothing usable.
///
/// `None` (not a permissive default) for garbage: an entry that fails
/// to parse must not widen the gate.
pub(super) fn parse_allow_rule(entry: &str) -> Option<AllowRule> {
    let e = entry.trim();
    if e == "*" {
        return Some(AllowRule::Any);
    }
    // Only a leading `*.` is a wildcard. A `*` anywhere else (say
    // `api.*.com`) is not supported, and must not be silently reduced
    // to a broader rule by normalization dropping the star — refuse it.
    if let Some(rest) = e.strip_prefix("*.") {
        let host = normalize_allowlist_entry(rest);
        return (!host.is_empty() && !host.contains('*')).then_some(AllowRule::Subdomains(host));
    }
    if e.contains('*') {
        return None;
    }
    let host = normalize_allowlist_entry(e);
    (!host.is_empty()).then_some(AllowRule::Host(host))
}

impl AllowRule {
    /// `host` must already be canonical — i.e. straight out of
    /// `request_host`, so the comparison is against what reqwest will
    /// actually connect to.
    fn matches(&self, host: &str) -> bool {
        match self {
            AllowRule::Any => true,
            // Dot-boundary, so `evil-example.com` can't pass as a
            // subdomain of `example.com`.
            AllowRule::Subdomains(e) => host.ends_with(&format!(".{e}")),
            AllowRule::Host(e) => host == e || host.ends_with(&format!(".{e}")),
        }
    }
}

/// Whether an allowlist contains `*`. Used to warn at plugin load:
/// granting any-host is a legitimate choice, but a silent one would be
/// indistinguishable from a typo that happened to widen the gate.
pub fn allowlist_allows_any_host(allowlist: &[String]) -> bool {
    allowlist
        .iter()
        .filter_map(|e| parse_allow_rule(e))
        .any(|r| r == AllowRule::Any)
}

/// The host reqwest will actually connect to, lowercased, or `None` if
/// the URL is unparseable or not `http`/`https`.
///
/// `url` normalizes as it parses — `0177.0.0.1` becomes `127.0.0.1`,
/// IDNA is applied, `%`-escapes are resolved. That is a feature here:
/// whatever it returns is what the connection will use, so allowlist
/// comparisons cannot drift from reality.
pub(super) fn request_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    // `file://` would turn the network capability into a filesystem
    // read, sidestepping the separate `allow_fs` gate.
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().map(canonical_host)
}

/// Lowercase and drop a fully-qualified trailing dot. `example.com.`
/// and `example.com` resolve identically, so treating them as
/// different hosts would deny a request for no reason.
pub(super) fn canonical_host(h: &str) -> String {
    h.trim_end_matches('.').to_ascii_lowercase()
}

/// Reduce a config entry to a bare host, tolerating a user who wrote a
/// whole URL (`https://api.github.com/`) where a hostname was wanted.
///
/// Runs through the same parser as `request_host` so the two sides
/// cannot disagree. A bare host is not a URL, so it gets a scheme
/// bolted on before parsing.
pub(super) fn normalize_allowlist_entry(entry: &str) -> String {
    let e = entry.trim();
    if e.is_empty() {
        return String::new();
    }
    let candidate = if e.contains("://") {
        e.to_string()
    } else {
        format!("https://{e}")
    };
    url::Url::parse(&candidate)
        .ok()
        .and_then(|u| u.host_str().map(canonical_host))
        .unwrap_or_default()
}

/// Fetch `url` and return its body, bridging sync host code to async
/// `reqwest` without making the wasmtime `Store` async.
///
/// `func_wrap` host functions are synchronous and nanopi's `reqwest`
/// has no `blocking` feature, so the request is handed to a worker
/// thread that owns a private single-thread runtime and the caller
/// blocks on an `mpsc` reply. This keeps the change to this one
/// function: the `Store`, `Config`, and `ComponentBridge` all stay
/// sync. One thread per call is the accepted cost of that isolation —
/// a plugin fetch is not a hot path — not an oversight.
pub(super) fn fetch_url(url: String) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            // A runtime that fails to build is reported, never
            // unwrapped — the turn must survive it.
            Err(e) => Err(format!("cannot start network runtime: {e}")),
            Ok(rt) => rt.block_on(async move {
                let client = crate::net::client_builder()
                    // A plugin must not be able to hang a turn.
                    .timeout(std::time::Duration::from_secs(10))
                    // Deliberate: following a 3xx would land the fetch
                    // on a host `url_allowlist` never approved, which
                    // is the same hole as matching on a substring. A
                    // redirect is surfaced below as `HTTP 30x`.
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| format!("cannot build HTTP client: {e}"))?;
                let resp = client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("request failed: {e}"))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(format!("HTTP {status}"));
                }
                // Streamed, and aborted the moment the cap is passed.
                // Checking `resp.text()`'s length afterwards was too
                // late: the whole body was already resident in host
                // memory, so an allowlisted (or, before the parser was
                // fixed, any) host could push gigabytes into a machine
                // that may only have hundreds of megabytes. The cap
                // itself exists because the example guest allocates
                // from a 1 MiB arena, making a larger body a guest trap
                // rather than merely wasted host memory.
                use futures_util::StreamExt;
                let mut stream = resp.bytes_stream();
                let mut body: Vec<u8> = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk =
                        chunk.map_err(|e| format!("cannot read response body: {e}"))?;
                    if body.len() + chunk.len() > MAX_HOST_READ_BYTES as usize {
                        return Err(format!(
                            "response too large (> {MAX_HOST_READ_BYTES} bytes)"
                        ));
                    }
                    body.extend_from_slice(&chunk);
                }
                String::from_utf8(body)
                    .map_err(|_| "response body is not valid UTF-8".to_string())
            }),
        };
        // Receiver gone means the host stopped waiting; nothing to do.
        let _ = tx.send(result);
    });
    // A panicking worker closes the channel. Report it rather than
    // unwrapping — one bad fetch must not take down the turn.
    rx.recv()
        .unwrap_or_else(|_| Err("network worker thread died".to_string()))
}
