//! The two front ends of [`crate::backup`]: `nanopi backup …` and the
//! TUI's `/backup …`. They share one argument parser ([`parse_words`])
//! and one sequence of steps ([`Prompt`]), so the terminal and the TUI
//! cannot drift apart. Passwords are only ever read without echo (or,
//! explicitly, from stdin); never from argv, never into history.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use super::{
    crypto, Choice, ExportOptions, Group, ImportOptions, ImportPlan, Phase, Sections, SnapshotTo,
};

pub const USAGE: &str = "\
usage:
  backup export [--only SECTIONS] [--profile NAME]... [--skill NAME]... [--without-secrets] [--include-sessions]
  backup import <FILE> [--dry-run] [--yes] [--only SECTIONS] [--rename-profile FROM=TO]...
                [--profiles C] [--skills C] [--memory C] [--sessions C]
SECTIONS: comma-separated profiles, accounts, skills, mcp, memory, sessions (default: all but sessions).
C: skip | merge | overwrite. merge (the default) adds what is missing and keeps your items with the
same name/id; overwrite replaces only those; nothing unrelated is ever deleted.
Export writes nanopi-backup-YYYYMMDD-HHMMSS.npbak (-2, -3, … if taken) in the current
directory, compressed then encrypted, and prints its full path; it never overwrites a file.
Bundles are always encrypted; you are asked for a password (never pass it as an argument).
Credentials are included by default (account key files and inline keys, profile api_key files and inline
keys, literal MCP env/header values, environment memory); environment variables and Keychain items stay
references. --without-secrets leaves every secret value out.
--include-sessions adds conversation files (they may contain sensitive content; never worker transcripts).
Import shows what the backup contains and what already exists, asks skip/merge/overwrite for each
group present (profiles+accounts, skills+MCP, memory, sessions), then asks you to type `import`.
--yes applies with merge for every group not given; --dry-run writes nothing. Before replacing
anything, an encrypted rollback snapshot (nanopi-rollback-….npbak) is saved in the current directory.
Skills, MCP servers and profile hooks are installed live and take effect on the next reload/restart;
nothing runs during import, no trust/sudo settings are imported and no profile is activated.
CLI only: --password-stdin reads the password from standard input.";

#[derive(Debug)]
pub enum Request {
    /// Writes a new timestamped file in `dir` (the working directory).
    Export {
        dir: PathBuf,
        opts: ExportOptions,
        password_stdin: bool,
    },
    /// `dir` (the working directory) receives any rollback snapshot.
    Import {
        file: PathBuf,
        dir: PathBuf,
        opts: ImportOptions,
        dry_run: bool,
        yes: bool,
        password_stdin: bool,
    },
}

fn resolve(path: &str, cwd: &Path) -> PathBuf {
    let p = crate::paths::expand_home(path);
    if p.is_absolute() {
        p
    } else {
        cwd.join(p)
    }
}

/// Parse `export …` / `import …` words. Shared by the CLI and the TUI.
pub fn parse_words(words: &[String], cwd: &Path) -> Result<Request, String> {
    let (cmd, rest) = words.split_first().ok_or(USAGE)?;
    let mut file = None;
    let mut sections = Sections::all();
    let (mut profiles, mut skills, mut renames) = (Vec::new(), Vec::new(), Vec::new());
    let (mut secrets, mut dry_run, mut yes, mut stdin) = (true, false, false, false);
    let mut with_sessions = false;
    let mut choices = super::Choices::default();
    let mut it = rest.iter();
    let export = match cmd.as_str() {
        "export" => true,
        "import" => false,
        _ => return Err(USAGE.into()),
    };
    while let Some(w) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match (w.as_str(), export) {
            ("--only", _) => sections = Sections::parse(&value("--only")?)?,
            ("--password-stdin", _) => stdin = true,
            ("--profile", true) => {
                let n = value("--profile")?;
                crate::profile::validate_name(&n)?;
                profiles.push(n);
            }
            ("--skill", true) => skills.push(value("--skill")?),
            ("--without-secrets", true) => secrets = false,
            ("--include-secrets", true) => {
                return Err("--include-secrets was removed: credentials are now included by default (bundles are always encrypted); \
                            pass --without-secrets to leave them out"
                    .into())
            }
            ("--include-sessions", true) => with_sessions = true,
            (flag @ ("--profiles" | "--skills" | "--memory" | "--sessions"), false) => {
                let group = Group::from_flag(flag).expect("listed flag");
                choices.set(group, Choice::parse(&value(flag)?).map_err(|e| format!("{flag}: {e}"))?);
            }
            ("--rename-profile", false) => renames.push(super::parse_rename(&value("--rename-profile")?)?),
            ("--dry-run", false) => dry_run = true,
            ("--yes", false) => yes = true,
            ("--password" | "-p", _) => {
                return Err("passwords are never accepted as arguments; you will be prompted (or use --password-stdin)".into())
            }
            (flag, _) if flag.starts_with('-') => return Err(format!("unknown option {}\n{USAGE}", super::shown(flag))),
            (_, true) => {
                return Err(format!(
                    "export does not take a file name; it writes nanopi-backup-<timestamp>.{} in the current directory\n{USAGE}",
                    super::EXTENSION
                ))
            }
            (path, false) if file.is_none() => file = Some(resolve(path, cwd)),
            _ => return Err(format!("unexpected argument\n{USAGE}")),
        }
    }
    if export {
        if with_sessions {
            sections.sessions = true;
        }
        return Ok(Request::Export {
            dir: cwd.to_owned(),
            opts: ExportOptions {
                sections,
                profiles,
                skills,
                include_secrets: secrets,
            },
            password_stdin: stdin,
        });
    }
    let file = file.ok_or_else(|| format!("missing <FILE>\n{USAGE}"))?;
    // Without --only, import considers every section in the bundle.
    let sections = if rest.iter().any(|w| w == "--only") {
        sections
    } else {
        Sections::everything()
    };
    Ok(Request::Import {
        file,
        dir: cwd.to_owned(),
        opts: ImportOptions {
            sections,
            renames,
            choices,
        },
        dry_run,
        yes,
        password_stdin: stdin,
    })
}

/// One backup operation driven as a sequence of answers. The CLI feeds it
/// from the terminal; the TUI from its masked input line.
pub(crate) struct Prompt {
    home: PathBuf,
    request: Request,
    step: Step,
    password: Option<Zeroizing<String>>,
    plan: Option<ImportPlan>,
    iterations: u32,
    /// Fixed file stem instead of the timestamp (tests).
    stem: Option<String>,
    /// TUI: after reading the bundle, hand the plan to an interactive
    /// review ([`Prompt::take_review`]) instead of asking per group.
    review: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Password,
    ConfirmPassword,
    /// Import: skip / merge / overwrite for this group.
    Choose(Group),
    ConfirmApply,
    /// TUI: the plan waits in an interactive review.
    Review,
}

pub(crate) enum Reply {
    /// Show these lines, then the next [`Prompt::prompt`].
    Ask(Vec<String>),
    /// Finished (successfully or not): show these lines and drop the prompt.
    Done { lines: Vec<String>, ok: bool },
}

const CONFIRM_WORD: &str = "import";

impl Prompt {
    pub(crate) fn new(home: &Path, request: Request) -> Self {
        Self {
            home: home.to_owned(),
            request,
            step: Step::Password,
            password: None,
            plan: None,
            iterations: crypto::DEFAULT_ITERATIONS,
            stem: None,
            review: false,
        }
    }

    /// Review the import plan interactively (TUI) instead of answering
    /// skip/merge/overwrite as text. `--dry-run`/`--yes` are unaffected.
    pub(crate) fn interactive_review(mut self) -> Self {
        self.review = true;
        self
    }

    /// `(bundle file, snapshot directory)` of an import.
    pub(crate) fn import_paths(&self) -> Option<(&Path, &Path)> {
        match &self.request {
            Request::Import { file, dir, .. } => Some((file, dir)),
            Request::Export { .. } => None,
        }
    }

    /// The plan, once the bundle is read, when reviewing interactively.
    pub(crate) fn take_review(&mut self) -> Option<ImportPlan> {
        if self.step == Step::Review {
            self.plan.take()
        } else {
            None
        }
    }

    /// Apply a reviewed plan (TUI). Sealing the rollback snapshot uses the
    /// password given for the bundle.
    pub(crate) fn apply_reviewed(
        &mut self,
        plan: ImportPlan,
        progress: &mut dyn FnMut(Phase),
    ) -> Result<super::ImportReport, String> {
        let Request::Import { dir, .. } = &self.request else {
            return Err("internal: not an import".into());
        };
        let password = self.password.take().unwrap_or_default();
        let to = SnapshotTo {
            dir,
            password: &password,
            iterations: self.iterations,
        };
        super::apply_import_report(&self.home, plan, &to, progress)
    }

    #[cfg(test)]
    pub(crate) fn with_iterations(mut self, n: u32) -> Self {
        self.iterations = n;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_stem(mut self, stem: &str) -> Self {
        self.stem = Some(stem.into());
        self
    }

    /// Whether the current answer is a secret (render it masked).
    pub(crate) fn masked(&self) -> bool {
        matches!(self.step, Step::Password | Step::ConfirmPassword)
    }

    pub(crate) fn title(&self) -> &'static str {
        match self.request {
            Request::Export { .. } => {
                "Backup export · compressed + encrypted into the current directory"
            }
            Request::Import { .. } => "Backup import · nothing is written before you confirm",
        }
    }

    pub(crate) fn prompt(&self) -> String {
        match (self.step, &self.request) {
            (Step::Password, Request::Export { .. }) => {
                format!(
                    "New backup password (at least {} characters, input hidden):",
                    crypto::MIN_PASSWORD_CHARS
                )
            }
            (Step::Password, Request::Import { .. }) => "Backup password (input hidden):".into(),
            (Step::ConfirmPassword, _) => "Repeat the password (input hidden):".into(),
            (Step::Choose(g), _) => {
                format!("{}: skip, merge or overwrite? (Enter = merge)", g.label())
            }
            (Step::ConfirmApply, _) => {
                format!("Type `{CONFIRM_WORD}` to apply the plan above (anything else cancels):")
            }
            (Step::Review, _) => "Review the import plan.".into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn answer(&mut self, input: &str) -> Reply {
        self.answer_with_progress(input, &mut |_| {})
    }

    /// Like `answer`; long steps report each [`Phase`] as it starts.
    pub(crate) fn answer_with_progress(
        &mut self,
        input: &str,
        progress: &mut dyn FnMut(Phase),
    ) -> Reply {
        let fail = |e: String| Reply::Done {
            lines: vec![format!("backup: {e}")],
            ok: false,
        };
        match self.step {
            Step::Password => {
                let password = Zeroizing::new(input.trim_end_matches(['\r', '\n']).to_owned());
                match &self.request {
                    Request::Export { .. } => {
                        if let Err(e) = crypto::check_password(&password) {
                            return Reply::Ask(vec![format!("backup: {e}")]);
                        }
                        self.password = Some(password);
                        self.step = Step::ConfirmPassword;
                        Reply::Ask(Vec::new())
                    }
                    Request::Import {
                        file,
                        opts,
                        dry_run,
                        yes,
                        ..
                    } => {
                        let mut plan = match super::read_bundle_with(file, &password, progress)
                            .and_then(|b| super::plan_import(&self.home, b, opts.clone()))
                        {
                            Ok(p) => p,
                            Err(e) => return fail(e),
                        };
                        let (dry_run, yes) = (*dry_run, *yes);
                        self.password = Some(password);
                        if dry_run || yes {
                            plan.default_choices();
                            let mut lines = plan.overview();
                            lines.extend(plan.summary());
                            if dry_run {
                                lines.push("Dry run: nothing was written.".into());
                                return Reply::Done { lines, ok: true };
                            }
                            return self.apply(plan, lines, progress);
                        }
                        if self.review {
                            self.plan = Some(plan);
                            self.step = Step::Review;
                            return Reply::Ask(Vec::new());
                        }
                        let lines = plan.overview();
                        self.plan = Some(plan);
                        self.next_choice(lines)
                    }
                }
            }
            Step::ConfirmPassword => {
                let first = self.password.take().unwrap_or_default();
                if first.as_str() != input.trim_end_matches(['\r', '\n']) {
                    self.step = Step::Password;
                    return Reply::Ask(vec!["backup: the passwords differ; try again.".into()]);
                }
                let Request::Export { dir, opts, .. } = &self.request else {
                    unreachable!()
                };
                let stem = self.stem.clone().unwrap_or_else(super::default_stem);
                match super::export_with_iterations(
                    &self.home,
                    dir,
                    &stem,
                    opts,
                    &first,
                    self.iterations,
                    progress,
                ) {
                    Ok(report) => Reply::Done {
                        lines: report.lines,
                        ok: true,
                    },
                    Err(e) => fail(e),
                }
            }
            Step::Choose(g) => {
                let answer = input.trim();
                let choice = if answer.is_empty() {
                    Ok(Choice::Merge)
                } else {
                    Choice::parse(answer)
                };
                match (choice, self.plan.as_mut()) {
                    (Ok(c), Some(plan)) => {
                        plan.choose(g, c);
                        self.next_choice(Vec::new())
                    }
                    (Err(e), Some(_)) => Reply::Ask(vec![format!("backup: {e}")]),
                    (_, None) => fail("internal: no import plan".into()),
                }
            }
            Step::Review => Reply::Done {
                lines: vec!["Backup import cancelled; nothing was written.".into()],
                ok: false,
            },
            Step::ConfirmApply => {
                let plan = self.plan.take();
                match plan {
                    Some(plan) if input.trim() == CONFIRM_WORD => {
                        self.apply(plan, Vec::new(), progress)
                    }
                    _ => Reply::Done {
                        lines: vec!["Backup import cancelled; nothing was written.".into()],
                        ok: false,
                    },
                }
            }
        }
    }

    /// Ask about the next undecided group, or show the final plan.
    fn next_choice(&mut self, mut lines: Vec<String>) -> Reply {
        let Some(plan) = self.plan.as_ref() else {
            return Reply::Done {
                lines: vec!["backup: internal: no import plan".into()],
                ok: false,
            };
        };
        if let Some(g) = plan.undecided().first().copied() {
            lines.extend(plan.group_details(g));
            self.step = Step::Choose(g);
        } else {
            lines.extend(plan.summary());
            self.step = Step::ConfirmApply;
        }
        Reply::Ask(lines)
    }

    fn apply(
        &mut self,
        plan: ImportPlan,
        mut lines: Vec<String>,
        progress: &mut dyn FnMut(Phase),
    ) -> Reply {
        let Request::Import { dir, .. } = &self.request else {
            unreachable!()
        };
        let password = self.password.take().unwrap_or_default();
        let to = SnapshotTo {
            dir,
            password: &password,
            iterations: self.iterations,
        };
        match super::apply_import(&self.home, plan, &to, progress) {
            Ok(done) => {
                lines.extend(done);
                Reply::Done { lines, ok: true }
            }
            Err(e) => {
                lines.push(format!("backup: {e}"));
                Reply::Done { lines, ok: false }
            }
        }
    }
}

// ── terminal front end ───────────────────────────────────────────────

/// Read a line without echo. Requires a terminal.
fn read_hidden(prompt: &str) -> Result<Zeroizing<String>, String> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };
    if !io::stdin().is_terminal() {
        return Err("password input needs a terminal (or pass --password-stdin)".into());
    }
    eprint!("{prompt} ");
    let _ = io::stderr().flush();
    terminal::enable_raw_mode().map_err(|_| "cannot switch the terminal to hidden input")?;
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }
    let _raw = Raw;
    let mut secret = Zeroizing::new(String::new());
    loop {
        match event::read().map_err(|_| "cannot read from the terminal")? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => return Ok(secret),
                KeyCode::Backspace => {
                    secret.pop();
                }
                KeyCode::Esc => return Err("cancelled".into()),
                KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err("cancelled".into())
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => secret.push(c),
                _ => {}
            },
            Event::Paste(s) => secret.push_str(&s),
            _ => {}
        }
        if secret.len() > crypto::MAX_PASSWORD_BYTES {
            return Err("password is too long".into());
        }
    }
}

/// One live status line on stderr (a terminal), cleared when done.
struct TermProgress {
    live: bool,
    shown: bool,
}

impl TermProgress {
    fn show(&mut self, phase: Phase) {
        if !self.live {
            return;
        }
        eprint!("\r\x1b[2Kbackup: {}", phase.describe());
        let _ = io::stderr().flush();
        self.shown = true;
    }

    fn clear(&mut self) {
        if std::mem::take(&mut self.shown) {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
        }
    }
}

impl Drop for TermProgress {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `nanopi backup …`. Returns whether the operation succeeded.
pub fn run_cli(home: &Path, words: &[String]) -> Result<bool, String> {
    use std::io::Read as _;
    let cwd = std::env::current_dir().map_err(|_| "cannot resolve the current directory")?;
    let request = parse_words(words, &cwd)?;
    let stdin = match &request {
        Request::Export { password_stdin, .. } => *password_stdin,
        Request::Import {
            password_stdin,
            yes,
            dry_run,
            ..
        } => {
            if *password_stdin && !*yes && !*dry_run {
                return Err("with --password-stdin, review with --dry-run first and then pass --yes to apply".into());
            }
            *password_stdin
        }
    };
    // Read once; an export's confirmation step gets the same value.
    let stdin_password = if stdin {
        let mut line = Zeroizing::new(String::new());
        io::stdin()
            .lock()
            .take(crypto::MAX_PASSWORD_BYTES as u64 + 2)
            .read_line(&mut line)
            .map_err(|_| "cannot read the password from stdin")?;
        Some(Zeroizing::new(
            line.trim_end_matches(['\r', '\n']).to_owned(),
        ))
    } else {
        None
    };
    let mut prompt = Prompt::new(home, request);
    eprintln!("{}", prompt.title());
    // Progress overwrites one stderr line on a terminal; scripts and pipes
    // get only the final summary.
    let mut progress = TermProgress {
        live: io::stderr().is_terminal(),
        shown: false,
    };
    loop {
        let answer = if prompt.masked() {
            match &stdin_password {
                Some(p) => p.clone(),
                None => read_hidden(&prompt.prompt())?,
            }
        } else {
            if !io::stdin().is_terminal() {
                return Err(
                    "confirmation needs a terminal; review with --dry-run, then pass --yes".into(),
                );
            }
            eprint!("{} ", prompt.prompt());
            let _ = io::stderr().flush();
            let mut line = String::new();
            io::stdin()
                .lock()
                .read_line(&mut line)
                .map_err(|_| "cannot read confirmation")?;
            Zeroizing::new(line)
        };
        let reply = prompt.answer_with_progress(&answer, &mut |phase| progress.show(phase));
        progress.clear();
        match reply {
            Reply::Ask(lines) => {
                for l in lines {
                    println!("{l}");
                }
                if stdin_password.is_some() && prompt.step == Step::Password {
                    return Err("the password from stdin was rejected".into());
                }
            }
            Reply::Done { lines, ok } => {
                for l in lines {
                    println!("{l}");
                }
                return Ok(ok);
            }
        }
    }
}

#[cfg(test)]
mod tests;
