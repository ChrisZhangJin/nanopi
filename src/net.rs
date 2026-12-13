//! Shared HTTP client construction, and the DNS policy behind it.
//!
//! # Why this module exists
//!
//! `reqwest` is built with the `hickory-dns` feature, which makes the
//! pure-Rust resolver the default (`reqwest`'s `client.rs`:
//! `hickory_dns: cfg!(feature = "hickory-dns")`). That was deliberate —
//! 96aa4e4 added it so the wizard's probe survives a poisoned system
//! resolver — but hickory gets its nameservers from exactly one place:
//!
//! ```text
//! hickory-resolver/src/system_conf/unix.rs:32
//!     read_resolv_conf("/etc/resolv.conf")
//! ```
//!
//! Android has no `/etc/resolv.conf`. `/etc` is a symlink to a read-only
//! `/system/etc`, and DNS is done by netd over binder through bionic's
//! `android_getaddrinfo`. There is no file to read, so every request
//! failed with:
//!
//! ```text
//! error reading DNS system conf for hickory-dns: io error: os error 2
//! ```
//!
//! Note that dropping the hickory feature does NOT fix this for the
//! binaries we actually ship. A static musl build falls back to musl's
//! own resolver, which reads the same missing `/etc/resolv.conf` and
//! then defaults to `127.0.0.1:53` — nothing is listening there on a
//! phone. Only a bionic-linked (NDK) build reaches netd. So the musl
//! artifacts need nameservers supplied out-of-band, which is this
//! module.
//!
//! # Resolution order
//!
//! 1. `$NANOPI_DNS` — comma or space separated, `IP` or `IP:port`.
//!    The literal value `system` forces reqwest's default behaviour.
//! 2. `<nanopi home>/resolv.conf` — standard `nameserver <ip>` syntax.
//!    Deliberately the same path the Termux launcher already writes, so
//!    a working proot setup keeps working once proot is dropped.
//! 3. `/etc/resolv.conf` present → leave reqwest alone; hickory reads it
//!    itself, and the system's own resolver list is the right default on
//!    every normal host.
//! 4. Nothing → leave reqwest alone (it will produce the error above)
//!    and emit a note naming the fix, once. We do NOT invent a default
//!    nameserver: picking 8.8.8.8 is wrong behind the GFW, picking a
//!    Chinese resolver is wrong everywhere else, and silently routing a
//!    user's DNS through an unrequested third party is worse than an
//!    error that says what to do.
//!
//! This is a process-global policy read from the environment rather than
//! a config key, because the wizard probes a provider BEFORE any config
//! file exists (`wizard.rs`), and that probe is the first thing a new
//! Android user hits. A `config.toml` setting could not be read in time
//! to help.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use hickory_resolver::config::{LookupIpStrategy, NameServerConfig, ResolverConfig};
use hickory_resolver::lookup_ip::LookupIpIntoIter;
use hickory_resolver::name_server::TokioConnectionProvider;
use hickory_resolver::proto::xfer::Protocol;
use hickory_resolver::TokioResolver;

/// Port assumed for a nameserver given without one.
const DNS_PORT: u16 = 53;

/// Per-query timeout and attempt count for the explicit resolver.
///
/// hickory's defaults (5 s × 2 attempts) let one unreachable nameserver
/// stall a turn for ~15 s before the first error reaches the user —
/// measured, not estimated. That is tolerable for a daemon and much too
/// long for a CLI where the user is watching a cursor. 3 s × 2 brings a
/// dead nameserver down to ~9 s measured (not the ~6 s the arithmetic
/// suggests — hickory issues A and AAAA separately), while still
/// surviving a dropped UDP packet on a mobile network, which is exactly
/// the setting this resolver exists for. Dropping to 1 attempt measures
/// ~6 s and was rejected: one lost packet should not fail a turn.
const DNS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const DNS_ATTEMPTS: usize = 2;

/// A `reqwest::ClientBuilder` with this binary's DNS policy applied.
///
/// Every HTTP client in the process must come from here. Three call
/// sites used to call `reqwest::Client::builder()` directly, which meant
/// a DNS fix applied to the provider clients would silently not apply to
/// the WASM plugin fetch client.
pub fn client_builder() -> reqwest::ClientBuilder {
    let b = reqwest::Client::builder();
    match dns_plan() {
        DnsPlan::System => b,
        DnsPlan::PlatformGai => b.hickory_dns(false),
        DnsPlan::Explicit(servers) => b.dns_resolver(Arc::new(ExplicitResolver {
            servers: servers.clone(),
            state: Arc::new(OnceLock::new()),
        })),
    }
}

/// What the resolver should do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DnsPlan {
    /// Leave reqwest alone: hickory, reading `/etc/resolv.conf`. Covers
    /// both "a normal host" and "nothing configured anywhere" — in the
    /// second case the note has already been emitted and reqwest's own
    /// error is the most accurate thing we can surface.
    System,
    /// `hickory_dns(false)`, i.e. libc `getaddrinfo` on a threadpool.
    ///
    /// This is the Android default, and it is the ONLY thing that makes
    /// the bionic-linked NDK artifact behave differently from the static
    /// musl one. Linking bionic is not by itself enough: reqwest decides
    /// hickory-vs-getaddrinfo from `cfg!(feature = "hickory-dns")`, which
    /// is a compile-time constant that is just as true for the Android
    /// target as for any other. Without this branch the NDK build reads
    /// the same missing `/etc/resolv.conf` and fails identically — which
    /// is exactly what shipping it "fixed by construction" would have
    /// quietly delivered.
    ///
    /// Only on Android. Everywhere else hickory is deliberate (96aa4e4,
    /// surviving a poisoned system resolver) and must not be traded away.
    PlatformGai,
    Explicit(Vec<SocketAddr>),
}

fn dns_plan() -> DnsPlan {
    static PLAN: OnceLock<DnsPlan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let plan = decide(
            std::env::var("NANOPI_DNS").ok(),
            crate::paths::nanopi_home().map(|h| h.join("resolv.conf")),
            cfg!(target_os = "android"),
        );
        if let DnsPlan::System = plan {
            // Only warn in the genuinely broken case: no explicit
            // servers AND no system file. A normal host takes the same
            // branch and must stay silent.
            if !std::path::Path::new("/etc/resolv.conf").is_file()
                && std::env::var_os("NANOPI_DNS").is_none()
            {
                crate::note!(
                    "no /etc/resolv.conf and no NANOPI_DNS — DNS will fail on this host \
                     (common on Android). Set NANOPI_DNS=223.5.5.5,119.29.29.29 or write \
                     nameserver lines to ~/.nanopi/resolv.conf"
                );
            }
        }
        plan
    })
    .clone()
}

/// The decision itself, with every input injected.
///
/// Split from `dns_plan` because that memoizes process-wide: a test that
/// set `$NANOPI_DNS` would either read a value cached by an earlier test
/// or poison a later one, and the interesting cases are exactly the ones
/// that need different environments.
fn decide(env: Option<String>, home_resolv: Option<PathBuf>, android: bool) -> DnsPlan {
    let system = if android {
        DnsPlan::PlatformGai
    } else {
        DnsPlan::System
    };
    if let Some(raw) = env {
        let raw = raw.trim();
        // An explicit opt-out, for someone who wants the platform's own
        // resolver on a host where we would otherwise pick up a stale
        // ~/.nanopi/resolv.conf.
        if raw.eq_ignore_ascii_case("system") {
            return system;
        }
        let servers = parse_server_list(raw);
        if !servers.is_empty() {
            return DnsPlan::Explicit(servers);
        }
        // A set-but-unparseable value falls through rather than
        // silently meaning "system": the note below, or reqwest's own
        // error, is more useful than pretending the variable was unset.
    }
    if let Some(path) = home_resolv {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let servers = parse_resolv_conf(&text);
            if !servers.is_empty() {
                return DnsPlan::Explicit(servers);
            }
        }
    }
    system
}

/// `1.1.1.1, 8.8.8.8:5353` → two addrs. Bare IPv6 must be bracketed to
/// carry a port, exactly as in a URL; an unbracketed IPv6 is accepted as
/// a plain address on port 53.
fn parse_server_list(raw: &str) -> Vec<SocketAddr> {
    raw.split([',', ' ', '\t', ';'])
        .filter(|s| !s.is_empty())
        .filter_map(parse_one)
        .collect()
}

fn parse_one(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(addr) = s.parse::<SocketAddr>() {
        return Some(addr);
    }
    if let Ok(ip) = s.parse::<std::net::IpAddr>() {
        return Some(SocketAddr::new(ip, DNS_PORT));
    }
    None
}

/// Minimal `resolv.conf` reader: `nameserver <ip>` lines only.
///
/// Deliberately not the `resolv-conf` crate even though it is already in
/// the tree via hickory. We consume exactly one directive, and the
/// options we would otherwise inherit (`ndots`, `search`, `rotate`)
/// change lookup semantics in ways that are not worth taking on for a
/// file this binary wrote itself.
fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter_map(|l| l.strip_prefix("nameserver"))
        .filter_map(|rest| parse_one(rest.trim()))
        .collect()
}

/// `reqwest::dns::Resolve` over a fixed nameserver list.
///
/// Mirrors reqwest's own `HickoryDnsResolver`, including the delayed
/// construction: `client_builder()` can be called outside a Tokio
/// runtime, and building the resolver eagerly would panic there.
#[derive(Debug, Clone)]
struct ExplicitResolver {
    servers: Vec<SocketAddr>,
    state: Arc<OnceLock<TokioResolver>>,
}

impl reqwest::dns::Resolve for ExplicitResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let this = self.clone();
        Box::pin(async move {
            let resolver = this.state.get_or_init(|| {
                let mut cfg = ResolverConfig::new();
                for addr in &this.servers {
                    // UDP with a TCP retry is what a stock resolver does;
                    // hickory falls back to TCP itself on a truncated
                    // response, so only UDP needs declaring.
                    cfg.add_name_server(NameServerConfig::new(*addr, Protocol::Udp));
                }
                let mut builder =
                    TokioResolver::builder_with_config(cfg, TokioConnectionProvider::default());
                // Match reqwest's own setting so "happy eyeballs" still
                // works and an IPv6-only provider stays reachable.
                builder.options_mut().ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
                builder.options_mut().timeout = DNS_TIMEOUT;
                builder.options_mut().attempts = DNS_ATTEMPTS;
                builder.build()
            });
            let lookup = resolver.lookup_ip(name.as_str()).await?;
            let addrs: reqwest::dns::Addrs = Box::new(SocketAddrs {
                iter: lookup.into_iter(),
            });
            Ok(addrs)
        })
    }
}

struct SocketAddrs {
    iter: LookupIpIntoIter,
}

impl Iterator for SocketAddrs {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<Self::Item> {
        // Port 0: reqwest substitutes the scheme's conventional port.
        self.iter.next().map(|ip| SocketAddr::new(ip, 0))
    }
}

#[cfg(test)]
mod tests;
