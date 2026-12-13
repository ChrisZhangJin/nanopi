use super::*;
use crate::backup::cli::{parse_words, Prompt};
use std::fs;

const PW: &str = "synthetic-password-1";

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// A backup of a home with a default profile, a key-less account, a
/// skill and a memory entry; a destination where the profile and the
/// skill already exist with different content.
pub(crate) struct Fixture {
    _src: tempfile::TempDir,
    _out: tempfile::TempDir,
    pub(crate) dst: tempfile::TempDir,
    pub(crate) cwd: tempfile::TempDir,
    pub(crate) file: PathBuf,
}

pub(crate) fn fixture() -> Fixture {
    let src = tempfile::tempdir().unwrap();
    let s = src.path();
    write(&s.join("config.toml"), "model = \"m-imported\"\nbase_url = \"https://x.example.invalid/v1\"\napi_key_file = \"~/.nanopi/api_key\"\n");
    write(&s.join("api_key"), "SYNTHETIC-SECRET-KEY-VALUE");
    write(&s.join("accounts/acme-1.key"), "SYNTHETIC-ACCOUNT-SECRET");
    write(
        &s.join("accounts.toml"),
        "[accounts.acme]\nbase_url = \"https://acme.example.invalid/v1\"\nkey_source = \"file\"\nkey_file = \"accounts/acme-1.key\"\n",
    );
    write(
        &s.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: synthetic\n---\nimported\n",
    );
    write(
        &s.join("skills/beta/SKILL.md"),
        "---\nname: beta\ndescription: synthetic\n---\nbody\n",
    );
    let out = tempfile::tempdir().unwrap();
    let report = crate::backup::export_with_iterations(
        s,
        out.path(),
        "b",
        &crate::backup::ExportOptions::without_secrets(), // no secrets
        PW,
        crate::backup::crypto::MIN_ITERATIONS,
        &mut |_| {},
    )
    .unwrap();
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    write(
        &d.join("config.toml"),
        "model = \"mine\"\napi_key_file = \"~/.nanopi/api_key\"\n",
    );
    write(&d.join("api_key"), "LOCAL-KEY");
    write(&d.join("skills/alpha/SKILL.md"), "mine");
    Fixture {
        _src: src,
        _out: out,
        dst,
        cwd: tempfile::tempdir().unwrap(),
        file: report.path,
    }
}

fn prompt(f: &Fixture) -> Prompt {
    let words = vec!["import".to_string(), f.file.display().to_string()];
    let request = parse_words(&words, f.cwd.path()).unwrap();
    Prompt::new(f.dst.path(), request)
        .with_iterations(crate::backup::crypto::MIN_ITERATIONS)
        .interactive_review()
}

pub(crate) fn open(f: &Fixture) -> (Prompt, ImportView) {
    let mut p = prompt(f);
    match p.answer(PW) {
        crate::backup::cli::Reply::Ask(lines) => assert!(lines.is_empty(), "{lines:?}"),
        crate::backup::cli::Reply::Done { lines, .. } => panic!("{lines:?}"),
    }
    let plan = p.take_review().expect("plan handed to the review");
    let view = ImportView::new(plan, &f.file, f.cwd.path());
    (p, view)
}

pub(crate) fn render(view: &ImportView, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    view.draw(&mut buf, area);
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(tree(&p));
        } else {
            out.push((p.clone(), fs::read(&p).unwrap_or_default()));
        }
    }
    out.sort();
    out
}

fn snapshot_files(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn sections_list_counts_and_choices_change_with_arrows() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    let text = render(&v, 110, 20);
    assert!(
        text.contains("Profiles & accounts") && text.contains("Skills & MCP servers"),
        "{text}"
    );
    assert!(text.contains("1 new · 1 conflict"), "{text}");
    assert!(
        text.contains("● merge") && text.contains("Review plan"),
        "{text}"
    );
    assert!(text.contains("Esc cancel"), "hints visible: {text}");
    assert_eq!(v.choice(Group::Profiles), Some(Choice::Merge));
    v.handle_key(key(KeyCode::Right));
    assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
    v.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(v.choice(Group::Profiles), Some(Choice::Skip));
    v.handle_key(key(KeyCode::Left));
    assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
    v.handle_key(key(KeyCode::Down));
    v.handle_key(key(KeyCode::Left));
    assert_eq!(v.choice(Group::Skills), Some(Choice::Skip));
    assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
    let text = render(&v, 110, 20);
    assert!(
        text.contains("REPLACES") || text.contains("skip: nothing"),
        "{text}"
    );
    // Wrapping navigation reaches "Review plan" and back.
    v.handle_key(key(KeyCode::Up));
    v.handle_key(key(KeyCode::Up));
    assert!(render(&v, 110, 20).contains("▸ Review plan"));
}

#[test]
fn details_show_statuses_without_secrets() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    v.handle_key(key(KeyCode::Down)); // Skills
    v.handle_key(key(KeyCode::Enter));
    assert_eq!(v.screen(), &Screen::Details(Group::Skills));
    let text = render(&v, 110, 20);
    assert!(
        text.contains("! skill")
            && text.contains("alpha")
            && text.contains("conflict · yours kept"),
        "{text}"
    );
    assert!(
        text.contains("+ skill") && text.contains("beta") && text.contains("new · will add"),
        "{text}"
    );
    assert!(text.contains("⚙"), "executable flag: {text}");
    v.handle_key(key(KeyCode::Right)); // overwrite from details
    let text = render(&v, 110, 20);
    assert!(
        text.contains("~ skill") && text.contains("will replace"),
        "{text}"
    );
    v.handle_key(key(KeyCode::Esc));
    assert_eq!(v.screen(), &Screen::Sections);
    // Profiles: account without a key is flagged; no key or config text anywhere.
    v.handle_key(key(KeyCode::Up));
    v.handle_key(key(KeyCode::Enter));
    let text = render(&v, 110, 20);
    assert!(
        text.contains("account") && text.contains("acme") && text.contains("⚠ no credential"),
        "{text}"
    );
    for secret in [
        "SYNTHETIC-SECRET-KEY-VALUE",
        "SYNTHETIC-ACCOUNT-SECRET",
        "LOCAL-KEY",
        "m-imported",
        "https://",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[test]
fn plan_starts_on_back_and_cancel_writes_nothing() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    let before = tree(f.dst.path());
    v.handle_key(key(KeyCode::Char('p')));
    assert_eq!(v.screen(), &Screen::Plan);
    assert_eq!(v.focus(), PlanButton::Back);
    let text = render(&v, 110, 24);
    assert!(
        text.contains("[ Back ]") && text.contains("[ Cancel ]") && text.contains("[ Import ]"),
        "{text}"
    );
    assert!(
        text.contains("to add") && text.contains("No profile is activated"),
        "{text}"
    );
    assert!(text.contains("LIVE executable"), "{text}");
    assert!(
        text.contains("carries no keys"),
        "secret-less bundle is flagged: {text}"
    );
    assert!(
        text.contains("Added without a credential") && text.contains("account `acme`"),
        "{text}"
    );
    // An Enter straight away goes Back, never imports.
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::None);
    assert_eq!(v.screen(), &Screen::Sections);
    v.handle_key(key(KeyCode::Char('p')));
    v.handle_key(key(KeyCode::Right));
    assert_eq!(v.focus(), PlanButton::Cancel);
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Cancel);
    assert_eq!(
        v.transcript(),
        ["Backup import cancelled; nothing was written."]
    );
    // Esc on the sections screen cancels too.
    let (_p2, mut v2) = open(&f);
    assert_eq!(v2.handle_key(key(KeyCode::Esc)), ImportEvent::Cancel);
    assert_eq!(tree(f.dst.path()), before);
    assert!(snapshot_files(f.cwd.path()).is_empty());
}

#[test]
fn held_enter_never_imports() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    let mut repeat = key(KeyCode::Enter);
    repeat.kind = KeyEventKind::Repeat;
    v.handle_key(key(KeyCode::Char('p')));
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Right));
    assert_eq!(v.focus(), PlanButton::Import);
    assert_eq!(v.handle_key(repeat), ImportEvent::None);
    assert_eq!(v.screen(), &Screen::Plan);
}

#[test]
fn overwrite_requires_confirmation_then_applies_with_snapshot() {
    let f = fixture();
    let (mut p, mut v) = open(&f);
    v.handle_key(key(KeyCode::Down));
    v.handle_key(key(KeyCode::Right)); // Skills: overwrite
    v.handle_key(key(KeyCode::Char('p')));
    let text = render(&v, 110, 24);
    assert!(
        text.contains("[ Import… ]") && text.contains("rollback snapshot"),
        "{text}"
    );
    v.handle_key(key(KeyCode::Tab));
    v.handle_key(key(KeyCode::Tab));
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::None);
    assert_eq!(v.screen(), &Screen::Confirm(false));
    let text = render(&v, 110, 24);
    assert!(
        text.contains("Replace 1 local item(s)?") && text.contains("skill `alpha`"),
        "{text}"
    );
    // Default focus is Cancel: Enter returns to the plan.
    v.handle_key(key(KeyCode::Enter));
    assert_eq!(v.screen(), &Screen::Plan);
    assert_eq!(
        v.handle_key(key(KeyCode::Enter)),
        ImportEvent::None,
        "focus stays on Import"
    );
    assert_eq!(v.screen(), &Screen::Confirm(false));
    v.handle_key(key(KeyCode::Right));
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Apply);
    let plan = v.begin_apply().unwrap();
    assert!(v.busy());
    assert_eq!(
        v.handle_key(key(KeyCode::Esc)),
        ImportEvent::None,
        "no cancel while applying"
    );
    v.set_phase("Applying the import…".into());
    assert!(render(&v, 80, 10).contains("Applying the import"));
    let result = p.apply_reviewed(plan, &mut |_| {});
    v.finish(result);
    let fin = v.finished().unwrap();
    assert!(fin.ok);
    let snap = fin.snapshot.clone().unwrap();
    assert!(snap.is_absolute() && snap.starts_with(std::path::absolute(f.cwd.path()).unwrap()));
    assert!(
        fs::read_to_string(f.dst.path().join("skills/alpha/SKILL.md"))
            .unwrap()
            .contains("imported")
    );
    let text = render(&v, 200, 24);
    assert!(
        text.contains("✓ Import complete") && text.contains(&snap.display().to_string()),
        "{text}"
    );
    assert!(
        text.contains("/account edit acme") && text.contains("not reloaded"),
        "{text}"
    );
    let t = v.transcript().join("\n");
    assert!(
        t.contains(&snap.display().to_string()) && t.contains("next: account `acme`"),
        "{t}"
    );
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Close);
}

#[test]
fn merge_only_imports_without_confirmation() {
    let f = fixture();
    let (mut p, mut v) = open(&f);
    v.handle_key(key(KeyCode::Char('p')));
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Right));
    assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Apply);
    let plan = v.begin_apply().unwrap();
    v.finish(p.apply_reviewed(plan, &mut |_| {}));
    let fin = v.finished().unwrap();
    assert!(fin.ok && fin.snapshot.is_none(), "{:?}", fin.lines);
    assert_eq!(
        fs::read_to_string(f.dst.path().join("skills/alpha/SKILL.md")).unwrap(),
        "mine"
    );
    assert!(f.dst.path().join("skills/beta/SKILL.md").is_file());
    assert!(snapshot_files(f.cwd.path()).is_empty());
}

#[test]
#[ignore = "prints renderings for review"]
fn print_renderings() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    let show = |v: &ImportView, w, h, what: &str| {
        println!("── {what} ({w}x{h}) ──\n{}\n", render(v, w, h))
    };
    show(&v, 100, 14, "sections");
    show(&v, 46, 16, "sections compact");
    v.handle_key(key(KeyCode::Down));
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Enter));
    show(&v, 100, 10, "details skills (overwrite)");
    v.handle_key(key(KeyCode::Esc));
    v.handle_key(key(KeyCode::Up));
    v.handle_key(key(KeyCode::Enter));
    show(&v, 100, 10, "details profiles");
    show(&v, 46, 12, "details profiles compact");
    v.handle_key(key(KeyCode::Esc));
    v.handle_key(key(KeyCode::Char('p')));
    show(&v, 100, 18, "plan");
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Enter));
    show(&v, 100, 10, "confirm");
    v.handle_key(key(KeyCode::Right));
    v.handle_key(key(KeyCode::Enter));
    let plan = v.begin_apply().unwrap();
    v.set_phase("Saving the rollback snapshot…".into());
    show(&v, 100, 6, "applying");
    let mut p = _p;
    v.finish(p.apply_reviewed(plan, &mut |_| {}));
    show(&v, 100, 14, "done");
}

#[test]
fn narrow_terminal_uses_compact_layout() {
    let f = fixture();
    let (_p, mut v) = open(&f);
    let text = render(&v, 50, 16);
    let lines: Vec<&str> = text.lines().collect();
    let row = lines
        .iter()
        .position(|l| l.contains("Profiles & accounts"))
        .unwrap();
    assert!(
        !lines[row].contains("merge"),
        "label on its own row: {text}"
    );
    assert!(lines[row + 1].contains("● merge"), "{text}");
    assert!(lines.last().unwrap().contains("Esc cancel"), "{text}");
    v.handle_key(key(KeyCode::Enter));
    let text = render(&v, 50, 16);
    assert!(
        text.contains("new · will add") || text.contains("conflict"),
        "{text}"
    );
}
