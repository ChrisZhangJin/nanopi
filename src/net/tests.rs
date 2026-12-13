use super::*;

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

#[test]
fn env_list_accepts_separators_and_optional_ports() {
    assert_eq!(
        parse_server_list("1.1.1.1, 8.8.8.8:5353 9.9.9.9"),
        vec![sa("1.1.1.1:53"), sa("8.8.8.8:5353"), sa("9.9.9.9:53")]
    );
}

#[test]
fn ipv6_needs_brackets_only_for_a_port() {
    assert_eq!(
        parse_server_list("2400:3200::1"),
        vec![sa("[2400:3200::1]:53")]
    );
    assert_eq!(
        parse_server_list("[2400:3200::1]:5353"),
        vec![sa("[2400:3200::1]:5353")]
    );
}

#[test]
fn garbage_entries_are_dropped_not_guessed() {
    assert!(parse_server_list("not-an-ip, dns.example.com").is_empty());
    // A hostname cannot be a bootstrap nameserver — resolving it
    // would need the resolver we are trying to build.
    assert_eq!(
        parse_server_list("dns.example.com, 1.1.1.1"),
        vec![sa("1.1.1.1:53")]
    );
}

#[test]
fn resolv_conf_reads_nameserver_lines_only() {
    let text = "\
# a comment
search lan
nameserver 223.5.5.5
options ndots:2
nameserver 119.29.29.29  # trailing comment
domain example.com
";
    assert_eq!(
        parse_resolv_conf(text),
        vec![sa("223.5.5.5:53"), sa("119.29.29.29:53")]
    );
}

/// The Android case this module was written for. `PlatformGai`, NOT
/// `System`: on Android, leaving reqwest alone means hickory reading
/// a `/etc/resolv.conf` that cannot exist. This assertion is the one
/// that would have caught the claim that a bionic-linked NDK build
/// fixes DNS by itself — it does not; this branch is what fixes it.
#[test]
fn android_with_nothing_configured_uses_the_platform_resolver() {
    assert_eq!(decide(None, None, true), DnsPlan::PlatformGai);
}

/// And the non-Android default must stay on hickory. Turning
/// getaddrinfo on everywhere would silently undo 96aa4e4, whose
/// whole point was surviving a poisoned system resolver.
#[test]
fn non_android_stays_on_hickory() {
    assert_eq!(decide(None, None, false), DnsPlan::System);
}

/// Explicit nameservers still win on Android — the NDK build is the
/// recommended one there, but someone on the musl artifact under
/// Termux must still be able to point it somewhere.
#[test]
fn env_still_wins_on_android() {
    assert_eq!(
        decide(Some("1.1.1.1".into()), None, true),
        DnsPlan::Explicit(vec![sa("1.1.1.1:53")])
    );
}

/// `system` on Android means Android's resolver, not hickory-on-a-
/// missing-file. Returning `System` here would make the documented
/// opt-out the one setting guaranteed to break.
#[test]
fn explicit_system_on_android_means_getaddrinfo() {
    assert_eq!(
        decide(Some("system".into()), None, true),
        DnsPlan::PlatformGai
    );
}

/// And the actual fix path: an env var alone is enough, with no
/// files involved anywhere.
#[test]
fn env_alone_fixes_a_host_with_no_resolv_conf() {
    assert_eq!(
        decide(Some("223.5.5.5,119.29.29.29".into()), None, false),
        DnsPlan::Explicit(vec![sa("223.5.5.5:53"), sa("119.29.29.29:53")])
    );
}

#[test]
fn env_beats_the_home_file() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("resolv.conf");
    std::fs::write(&f, "nameserver 10.0.0.1\n").unwrap();
    assert_eq!(
        decide(Some("1.1.1.1".into()), Some(f), false),
        DnsPlan::Explicit(vec![sa("1.1.1.1:53")])
    );
}

#[test]
fn home_file_is_used_when_env_is_unset() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("resolv.conf");
    std::fs::write(&f, "nameserver 10.0.0.1\nnameserver 10.0.0.2\n").unwrap();
    assert_eq!(
        decide(None, Some(f), false),
        DnsPlan::Explicit(vec![sa("10.0.0.1:53"), sa("10.0.0.2:53")])
    );
}

/// `system` is the opt-out for a host that has a working
/// /etc/resolv.conf but a stale ~/.nanopi/resolv.conf left behind by
/// the Termux launcher.
#[test]
fn explicit_system_ignores_a_present_home_file() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("resolv.conf");
    std::fs::write(&f, "nameserver 10.0.0.1\n").unwrap();
    assert_eq!(
        decide(Some("system".into()), Some(f), false),
        DnsPlan::System
    );
    assert_eq!(decide(Some("SYSTEM".into()), None, false), DnsPlan::System);
}

/// An empty or comment-only file must not count as "configured" —
/// otherwise a touched file would produce a resolver with zero
/// nameservers, which hangs rather than fails.
#[test]
fn empty_home_file_falls_through_to_system() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("resolv.conf");
    std::fs::write(&f, "# nothing here\n\n").unwrap();
    assert_eq!(decide(None, Some(f), false), DnsPlan::System);
}

/// A one-shot DNS server that answers A queries with `answer` and
/// AAAA queries with an empty NOERROR. Returns its bound address.
///
/// Hermetic on purpose. The alternative — pointing the test at the
/// host's real nameserver — would make it depend on outbound UDP 53
/// and on a name that resolves everywhere, neither of which holds in
/// every environment this repo is built in. A local socket also
/// proves the thing actually worth proving: that the query goes to
/// the address we configured, rather than to whatever the system
/// resolver would have used.
async fn fake_dns(answer: std::net::Ipv4Addr) -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, peer)) = sock.recv_from(&mut buf).await else {
                return;
            };
            let q = &buf[..n];
            if n < 12 {
                continue;
            }
            // Walk the QNAME labels to find where the question ends.
            let mut i = 12;
            while i < n && q[i] != 0 {
                i += 1 + q[i] as usize;
            }
            let qend = i + 1 + 4; // null label + QTYPE + QCLASS
            if qend > n {
                continue;
            }
            let qtype = u16::from_be_bytes([q[qend - 4], q[qend - 3]]);
            let mut r = Vec::with_capacity(64);
            r.extend_from_slice(&q[0..2]); // echo the transaction id
            r.extend_from_slice(&0x8180u16.to_be_bytes()); // QR|RD|RA, NOERROR
            r.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
            let is_a = qtype == 1;
            r.extend_from_slice(&(is_a as u16).to_be_bytes()); // ANCOUNT
            r.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
            r.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
            r.extend_from_slice(&q[12..qend]); // question, verbatim
            if is_a {
                r.extend_from_slice(&0xC00Cu16.to_be_bytes()); // ptr to qname
                r.extend_from_slice(&1u16.to_be_bytes()); // type A
                r.extend_from_slice(&1u16.to_be_bytes()); // class IN
                r.extend_from_slice(&60u32.to_be_bytes()); // ttl
                r.extend_from_slice(&4u16.to_be_bytes()); // rdlength
                r.extend_from_slice(&answer.octets());
            }
            let _ = sock.send_to(&r, peer).await;
        }
    });
    addr
}

/// End to end: an `ExplicitResolver` really does query the
/// nameserver it was handed and really does parse the reply. Every
/// other test in this module checks a pure function; without this
/// one, the whole module could be plumbed into reqwest incorrectly
/// and still look green.
#[tokio::test]
async fn explicit_resolver_queries_the_configured_server() {
    use reqwest::dns::Resolve;
    let want = std::net::Ipv4Addr::new(203, 0, 113, 7);
    let ns = fake_dns(want).await;
    let resolver = ExplicitResolver {
        servers: vec![ns],
        state: Arc::new(OnceLock::new()),
    };
    let name: reqwest::dns::Name = "probe.nanopi.example.com".parse().unwrap();
    let addrs: Vec<SocketAddr> = resolver.resolve(name).await.unwrap().collect();
    assert!(
        addrs.iter().any(|a| a.ip() == std::net::IpAddr::V4(want)),
        "resolver did not return the answer our nameserver gave: {addrs:?}"
    );
}

/// And it must NOT fall back to the system resolver when the
/// configured server is dead — a silent fallback would reintroduce
/// exactly the Android failure this module exists to fix, except
/// harder to see.
#[tokio::test]
async fn a_dead_nameserver_fails_rather_than_falling_back() {
    use reqwest::dns::Resolve;
    // Port 1 on loopback: nothing listens, ICMP port-unreachable.
    let resolver = ExplicitResolver {
        servers: vec![sa("127.0.0.1:1")],
        state: Arc::new(OnceLock::new()),
    };
    let name: reqwest::dns::Name = "probe.nanopi.example.com".parse().unwrap();
    assert!(resolver.resolve(name).await.is_err());
}

/// A set-but-unparseable NANOPI_DNS must not be read as "system":
/// the user clearly meant to configure something.
#[test]
fn unparseable_env_does_not_masquerade_as_system() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("resolv.conf");
    std::fs::write(&f, "nameserver 10.0.0.1\n").unwrap();
    assert_eq!(
        decide(Some("nonsense".into()), Some(f), false),
        DnsPlan::Explicit(vec![sa("10.0.0.1:53")])
    );
}
