//! Rotating usage tips shown in the thinking strip. Pure functions only;
//! drawing lives in `tui::draw_status_strip`. See docs/tips-strip-design.md.
//!
//! Thinking text wins: a tip fills the strip only while there is no
//! thinking text to scroll (waiting for the first token, or a thinking
//! block that has not produced any text yet).

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};

use crate::keys::{ActionId, KeyBindings, KeySpec};
use crate::mode::agents_strip::{display_width, truncate_to_width};

/// No delay: a tip shows from the first frame of the turn.
pub const TIP_DELAY: Duration = Duration::ZERO;
/// Each tip stays for one period, then the next one in the catalogue.
pub const TIP_PERIOD: Duration = Duration::from_secs(8);
/// Below this many free columns (separator included) no tip is drawn.
pub const TIP_MIN_WIDTH: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipLang {
    En,
    Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipCategory {
    Key,
    Command,
    Feature,
}

#[derive(Debug, Clone, Copy)]
pub struct Tip {
    /// "K01", "C03", ...
    pub id: &'static str,
    pub category: TipCategory,
    /// May contain "{key}" iff `needs_action` is Some.
    pub en: &'static str,
    pub zh: &'static str,
    /// Built-in slash command named by the tip, e.g. Some("/compact").
    pub needs_cmd: Option<&'static str>,
    /// Rebindable action named by the tip; its current key replaces "{key}".
    pub needs_action: Option<ActionId>,
}

const fn key(id: &'static str, en: &'static str, zh: &'static str, action: Option<ActionId>) -> Tip {
    Tip { id, category: TipCategory::Key, en, zh, needs_cmd: None, needs_action: action }
}

const fn cmd(id: &'static str, en: &'static str, zh: &'static str, c: &'static str) -> Tip {
    Tip { id, category: TipCategory::Command, en, zh, needs_cmd: Some(c), needs_action: None }
}

const fn feat(id: &'static str, en: &'static str, zh: &'static str, c: Option<&'static str>) -> Tip {
    Tip { id, category: TipCategory::Feature, en, zh, needs_cmd: c, needs_action: None }
}

pub const TIPS: &[Tip] = &[
    key("K01", "{key} cycles the thinking level: Off → Minimal → … → Max", "{key} 切换思考档位：Off → Minimal → … → Max", Some(ActionId::ThinkingCycle)),
    key("K02", "Esc or Ctrl+C interrupts the current turn", "按 Esc 或 Ctrl+C 中断当前这一轮", None),
    key("K03", "{key} expands the last tool output into scrollback", "{key} 展开最近一次工具调用的完整输出", Some(ActionId::ExpandLastTool)),
    key("K04", "{key} toggles details of the running agents", "{key} 展开/收起运行中子代理的详情", Some(ActionId::ToggleAgentsStrip)),
    key("K05", "Ctrl+J inserts a newline; Enter sends the prompt", "Ctrl+J 换行，Enter 发送", None),
    key("K06", "Type / at the start of the input to open the command palette", "在输入框开头输入 / 打开命令面板", None),
    key("K07", "Press Esc twice on an empty input to open the fork picker", "输入框为空时连按两次 Esc 打开分叉选择器", None),
    key("K08", "↑ / ↓ on an empty input recall your earlier prompts", "输入框为空时用 ↑ / ↓ 翻看历史输入", None),
    cmd("C01", "/model switches to another model mid-session", "/model 在会话中途切换模型", "/model"),
    cmd("C02", "/compact compacts the context now to free up room", "/compact 立即压缩上下文，腾出空间", "/compact"),
    cmd("C03", "/resume opens a picker over your past sessions", "/resume 从历史会话中挑一个继续", "/resume"),
    cmd("C04", "/fork branches the session from a past turn", "/fork 从某个历史轮次分叉出新会话", "/fork"),
    cmd("C05", "/export saves the session as HTML, or JSONL for a .jsonl path", "/export 把会话导出为 HTML，路径以 .jsonl 结尾则导出 JSONL", "/export"),
    cmd("C06", "/import <file.jsonl> loads a session from JSONL", "/import <文件.jsonl> 从 JSONL 导入会话", "/import"),
    cmd("C07", "/copy copies the last assistant reply", "/copy 复制上一条助手回复", "/copy"),
    cmd("C08", "/name <title> names this session; bare /name shows it", "/name <标题> 给会话命名，不带参数则显示当前名称", "/name"),
    cmd("C09", "/new starts a fresh session in this directory", "/new 在当前目录开启一个新会话", "/new"),
    cmd("C10", "/usage shows main and worker token usage", "/usage 查看主代理和子代理的 token 用量", "/usage"),
    cmd("C11", "/hotkeys lists all keyboard shortcuts", "/hotkeys 列出全部快捷键", "/hotkeys"),
    cmd("C12", "/keybindings lists your shortcuts and lets you rebind them", "/keybindings 查看并重新绑定快捷键", "/keybindings"),
    cmd("C13", "/reload reloads skills, config and settings without a restart", "/reload 不重启即可重新加载技能、配置和设置", "/reload"),
    cmd("C14", "/tools lists every tool the model can call and where it comes from", "/tools 列出模型可调用的全部工具及其来源", "/tools"),
    cmd("C15", "/skills lists loaded skills; run one with /skill:<name>", "/skills 列出已加载的技能，用 /skill:<名称> 调用", "/skills"),
    cmd("C16", "/mcp shows each MCP server's state, endpoint and tools", "/mcp 查看各 MCP 服务器的状态、地址和工具", "/mcp"),
    cmd("C17", "/agents inspects sub-agents; /agents stop <id> stops one", "/agents 查看子代理，/agents stop <id> 停止某个", "/agents"),
    cmd("C18", "/profile use <name> switches config profile without a restart", "/profile use <名称> 不重启即可切换配置档", "/profile"),
    cmd("C19", "/orchestrator off returns to the classic single-agent mode", "/orchestrator off 切回经典的单代理模式", "/orchestrator"),
    cmd("C20", "/settings changes thinking level, auto-compact, tips and more", "/settings 调整思考档位、自动压缩、提示等设置", "/settings"),
    feat("F01", "Orchestrator mode: the main agent briefs agents to edit files", "编排模式：主代理只调度，改文件交给派出的子代理", None),
    feat("F02", "Esc stops only the main turn; dispatched agents keep running", "Esc 只中断主代理这一轮，已派出的子代理继续运行", None),
    feat("F03", "Add MCP servers in ~/.nanopi/mcp.json (Claude Code format)", "在 ~/.nanopi/mcp.json 配置 MCP 服务器，格式同 Claude Code", Some("/mcp")),
    feat("F04", "New skill: put a SKILL.md in ~/.nanopi/skills/<name>/", "新增技能：把 SKILL.md 放进 ~/.nanopi/skills/<名称>/", Some("/skills")),
    feat("F05", "~/.nanopi/APPEND_SYSTEM.md is appended to the system prompt", "~/.nanopi/APPEND_SYSTEM.md 会追加到系统提示词之后", None),
    feat("F06", "Shell hooks under [hooks.*] in config.toml can veto tool calls", "config.toml 中 [hooks.*] 的 shell 钩子可以拦截工具调用", None),
    feat("F07", "WASM extensions add tools and commands (build with --features wasm)", "WASM 扩展可新增工具和命令（需用 --features wasm 构建）", None),
    feat("F08", "Several accounts? /profile create <name> sets up another profile", "有多个账号？用 /profile create <名称> 新建配置档", Some("/profile")),
    feat("F09", "Model unknown to nanopi? Add it to custom in ~/.nanopi/models.json", "模型不在内置表里？把它加到 ~/.nanopi/models.json 的 custom", None),
    feat("F10", "With passwordless sudo, sudo commands wait for your y/n first", "有免密 sudo 时，sudo 命令会先等你按 y/n 确认", None),
    feat("F11", "nanopi --continue resumes your most recent session", "nanopi --continue 继续最近一次会话", None),
    feat("F12", "nanopi -p \"…\" runs one prompt without the TUI, good for scripts", "nanopi -p \"…\" 不进 TUI 只跑一次，适合脚本", None),
];

/// First non-empty of (lc_all, lc_messages, lang); "zh*" → Zh else En.
pub fn lang_from_env_values(
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> TipLang {
    let first = [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|v| !v.is_empty());
    match first {
        Some(v) if v.len() >= 2 && v[..2].eq_ignore_ascii_case("zh") => TipLang::Zh,
        _ => TipLang::En,
    }
}

/// Reads LC_ALL, LC_MESSAGES, LANG via std::env::var and calls the above.
pub fn env_lang() -> TipLang {
    let get = |k: &str| std::env::var(k).ok();
    let (a, m, l) = (get("LC_ALL"), get("LC_MESSAGES"), get("LANG"));
    lang_from_env_values(a.as_deref(), m.as_deref(), l.as_deref())
}

/// `setting` is settings.toml `tips_lang`. "en"/"zh" win; anything else → `env`.
pub fn resolve_lang(setting: Option<&str>, env: TipLang) -> TipLang {
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("en") => TipLang::En,
        Some("zh") => TipLang::Zh,
        _ => env,
    }
}

/// xorshift64 → index in 0..n, never equal to `prev` when n > 1.
/// `n == 0` → 0 (caller never uses it then).
pub fn first_index(raw_seed: u64, n: usize, prev: Option<usize>) -> usize {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    if n == 0 {
        return 0;
    }
    let mut x = raw_seed ^ K;
    if x == 0 {
        x = K;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    let i = (x % n as u64) as usize;
    if n > 1 && prev == Some(i) {
        (i + 1) % n
    } else {
        i
    }
}

/// None before TIP_DELAY or when n == 0; else
/// Some((start + (elapsed - TIP_DELAY) / TIP_PERIOD) % n).
pub fn pick(elapsed: Duration, start: usize, n: usize) -> Option<usize> {
    if n == 0 || elapsed < TIP_DELAY {
        return None;
    }
    let slot = (elapsed - TIP_DELAY).as_millis() / TIP_PERIOD.as_millis();
    Some(((start as u128 + slot) % n as u128) as usize)
}

/// Human label for a KeySpec: "Shift+Tab" for BackTab (with or without
/// SHIFT) and for shift+tab; otherwise title-case each `+`-part of the
/// Display form: "ctrl+o" → "Ctrl+O", "esc" → "Esc".
pub fn key_label(spec: KeySpec) -> String {
    let shift_tab = (spec.code == KeyCode::BackTab
        && (spec.mods == KeyModifiers::NONE || spec.mods == KeyModifiers::SHIFT))
        || (spec.code == KeyCode::Tab && spec.mods == KeyModifiers::SHIFT);
    if shift_tab {
        return "Shift+Tab".into();
    }
    spec.to_string()
        .split('+')
        .map(|part| {
            let mut cs = part.chars();
            match cs.next() {
                Some(c) => c.to_uppercase().chain(cs).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Text of `tip` in `lang` with "{key}" replaced by `key_label` of the
/// current binding of `tip.needs_action`. None if the action is unbound.
pub fn tip_text(tip: &Tip, lang: TipLang, bindings: &KeyBindings) -> Option<String> {
    let raw = match lang {
        TipLang::En => tip.en,
        TipLang::Zh => tip.zh,
    };
    match tip.needs_action {
        Some(action) => {
            let spec = bindings.get(action)?;
            Some(raw.replace("{key}", &key_label(spec)))
        }
        None => Some(raw.to_string()),
    }
}

/// Prefix in front of the tip text.
pub fn tip_prefix(lang: TipLang) -> &'static str {
    match lang {
        TipLang::En => "Tip: ",
        TipLang::Zh => "提示：",
    }
}

/// The whole right-hand segment "  ·  Tip: …" fitted to `avail` columns,
/// or None if avail < TIP_MIN_WIDTH. Adds "…" when truncated.
pub fn fit_segment(text: &str, lang: TipLang, avail: usize) -> Option<String> {
    if avail < TIP_MIN_WIDTH {
        return None;
    }
    let segment = format!("  ·  {}{}", tip_prefix(lang), text);
    if display_width(&segment) <= avail {
        return Some(segment);
    }
    let mut out = truncate_to_width(&segment, avail - 1);
    out.push('…');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(TIPS.len(), 40);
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
            assert!(display_width(&en) <= 70, "{} en {}: {en}", t.id, display_width(&en));
            assert!(display_width(&zh) <= 80, "{} zh {}: {zh}", t.id, display_width(&zh));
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
        let bt = |m| KeySpec { code: KeyCode::BackTab, mods: m };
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
        o.insert(ActionId::ExpandLastTool, "ctrl+shift+e".parse::<KeySpec>().unwrap());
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
}
