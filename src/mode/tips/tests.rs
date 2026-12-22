use super::*;
use crate::mode::agents_strip::display_width;
use std::collections::{HashMap, HashSet};

fn s(secs: f64) -> Duration {
    Duration::from_secs_f64(secs)
}

// ── §8.1 pick / first_index ─────────────────────────────────────

#[test]
fn pick_immediate() {
    assert_eq!(pick(s(0.0), 0, 40), Some(0));
    assert_eq!(pick(s(0.0), 7, 40), Some(7));
    assert_eq!(pick(s(0.5), 7, 40), Some(7));
}

#[test]
fn pick_rotates_every_period() {
    assert_eq!(pick(s(0.0), 5, 40), Some(5));
    assert_eq!(pick(s(7.999), 5, 40), Some(5));
    assert_eq!(pick(s(8.0), 5, 40), Some(6));
    assert_eq!(pick(s(16.0), 5, 40), Some(7));
}

#[test]
fn pick_wraps() {
    assert_eq!(pick(s(0.0), 39, 40), Some(39));
    assert_eq!(pick(s(8.0), 39, 40), Some(0));
    assert_eq!(pick(s(8.0 * 4.0), 2, 3), Some(0));
}

#[test]
fn pick_empty_catalogue() {
    for e in [0.0, 3.0, 100.0] {
        assert_eq!(pick(s(e), 0, 0), None);
    }
}

#[test]
fn first_index_deterministic() {
    for seed in [0u64, 1, 42, u64::MAX, 0x9E37_79B9_7F4A_7C15, 123_456_789] {
        for prev in [None, Some(3)] {
            let a = first_index(seed, 40, prev);
            assert_eq!(a, first_index(seed, 40, prev));
            assert!(a < 40);
        }
    }
}

#[test]
fn first_index_avoids_prev() {
    for seed in 0..1000u64 {
        let prev = Some(first_index(seed, 40, None));
        assert_ne!(first_index(seed, 40, prev), prev.unwrap());
        assert_eq!(first_index(seed, 1, Some(0)), 0);
        assert_eq!(first_index(seed, 0, None), 0);
        assert_eq!(first_index(seed, 0, Some(0)), 0);
    }
}

#[test]
fn first_index_spreads() {
    let distinct: HashSet<usize> = (1..=400u64).map(|s| first_index(s, 40, None)).collect();
    assert!(distinct.len() >= 20, "only {} distinct", distinct.len());
}

// ── §8.2 locale ─────────────────────────────────────────────────

#[test]
fn lang_from_env_values_cases() {
    use TipLang::*;
    let f = lang_from_env_values;
    assert_eq!(f(None, None, Some("zh_CN.UTF-8")), Zh);
    assert_eq!(f(None, None, Some("zh_TW")), Zh);
    assert_eq!(f(None, None, Some("zh")), Zh);
    assert_eq!(f(None, None, Some("ZH_cn")), Zh);
    assert_eq!(f(None, None, Some("en_US.UTF-8")), En);
    assert_eq!(f(None, None, Some("C")), En);
    assert_eq!(f(None, None, Some("POSIX")), En);
    assert_eq!(f(None, None, Some("")), En);
    assert_eq!(f(None, None, None), En);
    assert_eq!(f(Some(""), None, Some("zh_CN.UTF-8")), Zh);
    assert_eq!(f(Some("en_US.UTF-8"), Some("zh_CN"), Some("zh_CN")), En);
    assert_eq!(f(None, Some("zh_CN.UTF-8"), Some("en_US")), Zh);
}

#[test]
fn resolve_lang_cases() {
    use TipLang::*;
    assert_eq!(resolve_lang(Some("en"), Zh), En);
    assert_eq!(resolve_lang(Some("zh"), En), Zh);
    assert_eq!(resolve_lang(Some(" ZH "), En), Zh);
    for env in [En, Zh] {
        assert_eq!(resolve_lang(Some("auto"), env), env);
        assert_eq!(resolve_lang(None, env), env);
        assert_eq!(resolve_lang(Some("cn"), env), env);
    }
}

// ── §8.3 catalogue integrity ────────────────────────────────────

fn texts(t: &Tip) -> [&'static str; 2] {
    [t.en, t.zh]
}

#[test]
fn catalogue_has_forty_tips() {
    assert_eq!(TIPS.len(), 41);
}

#[test]
fn ids_unique_and_texts_nonempty() {
    let mut seen = HashSet::new();
    for t in TIPS {
        assert!(seen.insert(t.id), "duplicate id {}", t.id);
        assert!(!t.en.trim().is_empty(), "{} en empty", t.id);
        assert!(!t.zh.trim().is_empty(), "{} zh empty", t.id);
        let want = match t.category {
            TipCategory::Key => 'K',
            TipCategory::Command => 'C',
            TipCategory::Feature => 'F',
        };
        assert!(t.id.starts_with(want), "{} category", t.id);
    }
}

#[test]
fn catalogue_cmds_exist() {
    for t in TIPS {
        if let Some(c) = t.needs_cmd {
            let name = c.strip_prefix('/').expect("leading slash");
            assert!(
                crate::command::RESERVED_COMMAND_NAMES.contains(&name),
                "{}: {c} is not a built-in command",
                t.id
            );
            for txt in texts(t) {
                assert!(txt.contains(c), "{}: text lacks {c}: {txt}", t.id);
            }
        }
    }
}

/// Slash words: `/[a-z]+` preceded by start or a space and followed
/// by end, a space or `:`. Paths like `~/.nanopi/x` never qualify.
fn slash_words(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' && (i == 0 || chars[i - 1] == ' ') {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_lowercase() {
                j += 1;
            }
            let end_ok = j == chars.len() || chars[j] == ' ' || chars[j] == ':';
            if j > i + 1 && end_ok {
                out.push(chars[i + 1..j].iter().collect());
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

#[test]
fn catalogue_every_slash_word_is_real() {
    let mut total = 0;
    for t in TIPS {
        for txt in texts(t) {
            for w in slash_words(txt) {
                total += 1;
                assert!(
                    w == "skill" || crate::command::RESERVED_COMMAND_NAMES.contains(&w.as_str()),
                    "{}: /{w} is not a command",
                    t.id
                );
            }
        }
    }
    assert!(total >= 40, "scanner found too few slash words: {total}");
    assert!(slash_words("see ~/.nanopi/skills/x").is_empty());
}

#[test]
fn catalogue_actions_and_placeholders() {
    let defaults = KeyBindings::default();
    for t in TIPS {
        let has = t.en.contains("{key}") && t.zh.contains("{key}");
        let any = t.en.contains("{key}") || t.zh.contains("{key}");
        assert_eq!(t.needs_action.is_some(), has, "{}", t.id);
        assert_eq!(has, any, "{}: placeholder in only one language", t.id);
        if let Some(a) = t.needs_action {
            assert!(ActionId::all().contains(&a));
            let label = match a {
                ActionId::ThinkingCycle => "Shift+Tab",
                ActionId::ExpandLastTool => "Ctrl+O",
                ActionId::ToggleAgentsStrip => "Ctrl+G",
                other => panic!("unexpected action {other:?}"),
            };
            for lang in [TipLang::En, TipLang::Zh] {
                let txt = tip_text(t, lang, &defaults).expect("default bound");
                assert!(txt.contains(label), "{}: {txt}", t.id);
                assert!(!txt.contains('{'), "{}: {txt}", t.id);
            }
        }
    }
}

#[test]
fn catalogue_width_limits() {
    let defaults = KeyBindings::default();
    for t in TIPS {
        let en = tip_text(t, TipLang::En, &defaults).unwrap();
        let zh = tip_text(t, TipLang::Zh, &defaults).unwrap();
        assert!(
            display_width(&en) <= 70,
            "{} en {}: {en}",
            t.id,
            display_width(&en)
        );
        assert!(
            display_width(&zh) <= 80,
            "{} zh {}: {zh}",
            t.id,
            display_width(&zh)
        );
    }
}

#[test]
fn zh_texts_are_chinese() {
    for t in TIPS {
        assert!(
            t.zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{}: zh text has no CJK: {}",
            t.id,
            t.zh
        );
    }
}

// ── §8.4 key_label / fit_segment ────────────────────────────────

#[test]
fn key_label_cases() {
    let bt = |m| KeySpec {
        code: KeyCode::BackTab,
        mods: m,
    };
    assert_eq!(key_label(bt(KeyModifiers::NONE)), "Shift+Tab");
    assert_eq!(key_label(bt(KeyModifiers::SHIFT)), "Shift+Tab");
    let p = |x: &str| x.parse::<KeySpec>().unwrap();
    assert_eq!(key_label(p("shift+tab")), "Shift+Tab");
    assert_eq!(key_label(p("ctrl+o")), "Ctrl+O");
    assert_eq!(key_label(p("esc")), "Esc");
    assert_eq!(key_label(p("ctrl+shift+g")), "Ctrl+Shift+G");
    assert_eq!(key_label(p("pageup")), "Pageup");
    assert_eq!(key_label(p("/")), "/");
}

fn tip(id: &str) -> &'static Tip {
    TIPS.iter().find(|t| t.id == id).unwrap()
}

#[test]
fn tip_text_follows_rebind() {
    let mut o = HashMap::new();
    o.insert(
        ActionId::ExpandLastTool,
        "ctrl+shift+e".parse::<KeySpec>().unwrap(),
    );
    let mut b = KeyBindings::from_overrides(o);
    let txt = tip_text(tip("K03"), TipLang::En, &b).unwrap();
    assert!(txt.starts_with("Ctrl+Shift+E"), "{txt}");
    b.unbind(ActionId::ExpandLastTool);
    assert!(tip_text(tip("K03"), TipLang::En, &b).is_none());
    // Tips without an action are unaffected by unbinding.
    assert!(tip_text(tip("K02"), TipLang::En, &b).is_some());
}

#[test]
fn fit_segment_fits() {
    let text = tip("C02").en;
    assert_eq!(
        fit_segment(text, TipLang::En, 200).unwrap(),
        format!("  ·  Tip: {text}")
    );
}

#[test]
fn fit_segment_min_width() {
    let text = tip("C02").en;
    assert!(fit_segment(text, TipLang::En, 23).is_none());
    let seg = fit_segment(text, TipLang::En, 24).unwrap();
    assert!(display_width(&seg) <= 24);
}

#[test]
fn fit_segment_truncates_ascii() {
    let seg = fit_segment(tip("C14").en, TipLang::En, 30).unwrap();
    assert!(seg.ends_with('…'), "{seg}");
    assert_eq!(display_width(&seg), 30);
}

#[test]
fn fit_segment_cjk_double_width() {
    let seg = fit_segment(tip("F01").zh, TipLang::Zh, 25).unwrap();
    assert!(seg.ends_with('…'), "{seg}");
    assert!(display_width(&seg) <= 25);
    let round: String = seg.chars().collect();
    assert_eq!(round, seg);
    assert!(seg.starts_with("  ·  提示："));
    // Exact fit: prefix + text width → no ellipsis.
    let text = tip("C07").zh;
    let need = display_width(&format!("  ·  提示：{text}"));
    let seg = fit_segment(text, TipLang::Zh, need).unwrap();
    assert!(!seg.ends_with('…'), "{seg}");
    assert!(seg.ends_with(text));
}
