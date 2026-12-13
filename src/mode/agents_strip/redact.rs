use super::*;

pub(super) const SENSITIVE: [&str; 6] =
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"];

pub(super) fn sensitive_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_ascii_uppercase();
    !name.is_empty() && SENSITIVE.iter().any(|s| name.contains(s))
}

pub(super) fn quote_open(value: &str) -> Option<char> {
    let q = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    (value.len() < 2 || !value[1..].ends_with(q)).then_some(q)
}

/// Words up to and including the one closing quote `q` are redacted.
pub(super) fn skip_quoted(words: &[&str], mut i: usize, q: char) -> usize {
    while i < words.len() {
        let done = words[i].ends_with(q);
        i += 1;
        if done {
            break;
        }
    }
    i
}

pub(super) fn redact_url_userinfo(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let auth_end = tail
            .find(['/', '?', '#', ' ', '"', '\''])
            .unwrap_or(tail.len());
        if let Some(userinfo) = tail[..auth_end].rfind('@') {
            out.push_str("***");
            rest = &tail[userinfo..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

pub(super) fn looks_secret(run: &str) -> bool {
    const PREFIXES: [&str; 10] = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
    ];
    if run.len() >= 12
        && (PREFIXES.iter().any(|p| run.starts_with(p))
            || (run.starts_with("AKIA") && run.len() >= 16))
    {
        return true;
    }
    if run.len() < 32 {
        return false;
    }
    let digits = run.bytes().filter(u8::is_ascii_digit).count();
    let letters = run.bytes().filter(u8::is_ascii_alphabetic).count();
    let seps = run.bytes().filter(|b| matches!(b, b'_' | b'-')).count();
    digits >= 3 && letters >= 3 && seps * 8 < run.len()
}

/// Replace high-entropy runs (API keys, tokens, long hex/base64) and the
/// values of embedded sensitive `name=value` pairs (URL query strings,
/// `a=1,api_key=x`) with `***`.
pub(super) fn redact_entropy(word: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let mut hide_next = false;
    let flush = |run: &mut String, out: &mut String, hide: bool| {
        out.push_str(if !run.is_empty() && (hide || looks_secret(run)) {
            "***"
        } else {
            run
        });
        run.clear();
    };
    for c in word.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '.') {
            run.push(c);
        } else {
            let hide = std::mem::take(&mut hide_next);
            let name_is_secret = c == '=' && !hide && sensitive_name(&run);
            flush(&mut run, &mut out, hide);
            out.push(c);
            hide_next = name_is_secret;
        }
    }
    flush(&mut run, &mut out, hide_next);
    out
}

/// Redact secrets in display-safe, whitespace-collapsed text.
pub(crate) fn redact(text: &str) -> String {
    let words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        i += 1;
        let bare = word.trim_start_matches(['"', '\'']);
        let lower = bare.to_ascii_lowercase();
        // Authorization header: everything after the colon is redacted (the
        // rest of the quoted string, else the next word or `Bearer <word>`).
        if let Some(pos) = lower.find("authorization:") {
            let cut = word.len() - bare.len() + pos + "authorization:".len();
            let inline = &word[cut..];
            let quote = word.chars().next().filter(|c| *c == '"' || *c == '\'');
            out.push(format!("{}***", &word[..cut]));
            match quote {
                Some(q) if !inline.ends_with(q) => i = skip_quoted(&words, i, q),
                _ if inline.is_empty() => {
                    if words.get(i).is_some_and(|n| {
                        matches!(
                            n.to_ascii_lowercase().as_str(),
                            "bearer" | "basic" | "token"
                        )
                    }) {
                        i += 1;
                    }
                    i = (i + 1).min(words.len());
                }
                _ => {}
            }
            if let Some(q) = quote {
                out.last_mut().unwrap().push(q);
            }
            continue;
        }
        if lower == "bearer" {
            out.push(word.to_owned());
            if let Some(next) = words.get(i) {
                let q = next.chars().last().filter(|c| *c == '"' || *c == '\'');
                out.push(format!("***{}", q.map(String::from).unwrap_or_default()));
                i += 1;
            }
            continue;
        }
        // NAME=value / --name=value with a sensitive name.
        if let Some((name, value)) = bare.split_once('=') {
            if sensitive_name(name)
                && !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                out.push(format!("{}{name}=***", &word[..word.len() - bare.len()]));
                if let Some(q) = quote_open(value) {
                    i = skip_quoted(&words, i, q);
                }
                continue;
            }
        }
        // --token value / -password value.
        if word.starts_with('-') && !word.contains('=') && sensitive_name(word) {
            out.push(word.to_owned());
            if let Some(next) = words.get(i) {
                if !next.starts_with('-') {
                    i += 1;
                    if let Some(q) = quote_open(next) {
                        i = skip_quoted(&words, i, q);
                    }
                    out.push("***".into());
                }
            }
            continue;
        }
        out.push(redact_entropy(&redact_url_userinfo(word)));
    }
    out.join(" ")
}

/// Drop leading `cd <dir> &&` / `cd <dir>;` and `export X=… &&` prefixes.
pub(super) fn strip_command_prefixes(mut cmd: &str) -> &str {
    loop {
        let t = cmd.trim_start();
        let first = t
            .split(|c: char| c.is_whitespace() || c == ';' || c == '&')
            .next()
            .unwrap_or("");
        if !matches!(first, "cd" | "pushd" | "export" | "set" | "source" | ".") {
            return t;
        }
        let amp = t.find("&&").map(|p| (p, 2));
        let semi = t.find(';').map(|p| (p, 1));
        let Some((pos, len)) = [amp, semi].into_iter().flatten().min_by_key(|(p, _)| *p) else {
            return t;
        };
        let rest = t[pos + len..].trim_start();
        if rest.is_empty() {
            return t;
        }
        cmd = rest;
    }
}

/// Sanitized + redacted one-line form of a shell command.
pub(super) fn command_summary(command: &str) -> String {
    redact(strip_command_prefixes(&display_safe(command)))
}
