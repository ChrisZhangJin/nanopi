//! nanopi v0.5 — CLI entry point.
//!
//! Parses args with clap, dispatches to `mode::print` or `mode::interactive`.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use nanopi::account::{AccountStore, StartupOverrides};
use nanopi::config;
use nanopi::mode::{print, tui};
use nanopi::provider;
use nanopi::wizard;

/// Display name for an `ApiKind`, matching the strings accepted in
/// `api_kind` so a warning can be pasted straight back into config.
fn kind_str(k: provider::ApiKind) -> &'static str {
    match k {
        provider::ApiKind::Openai => "openai",
        provider::ApiKind::Anthropic => "anthropic",
    }
}

/// Version string baked in at compile time from the repo-root `VERSION`
/// file. Single source of truth so `nanopi -V` can't drift from what
/// CI ships.
/// `0.17.2 (49ab2ec, built 2026-11-28)`: the version, and which build of
/// it this is (`nanopi::build_id`).
fn nanopi_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{} ({})",
            include_str!("../VERSION").trim(),
            nanopi::build_id()
        )
    })
}

/// Minimal CLI — covers the v0.5 acceptance criteria.
#[derive(Parser, Debug)]
#[command(name = "nanopi", version = nanopi_version(), about = "minimal Pi port in Rust")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Record content-free local performance diagnostics into DIR
    /// (disabled by default; also `NANOPI_DIAGNOSTICS_DIR`).
    #[arg(long, value_name = "DIR", conflicts_with = "diagnostics_summary")]
    diagnostics: Option<PathBuf>,

    /// Diagnostics detail: `basic` (default; numbers and fixed categories
    /// only) or `detailed` (adds scrubbed tool, command-prefix, model,
    /// account, error and session fields). Also `NANOPI_DIAGNOSTICS_LEVEL`.
    #[arg(long, value_name = "LEVEL", value_parser = ["basic", "detailed"])]
    diagnostics_level: Option<String>,

    /// Summarize local diagnostic runs in DIR as JSON, without calling a model.
    #[arg(long, value_name = "DIR")]
    diagnostics_summary: Option<PathBuf>,

    /// OpenAI-compatible API base URL. Falls back to OPENAI_BASE_URL
    /// env var, then to https://api.openai.com/v1.
    #[arg(long)]
    base_url: Option<String>,

    /// Model identifier (provider-specific). Falls back to OPENAI_MODEL
    /// env var.
    #[arg(long)]
    model: Option<String>,

    /// API key. Falls back to OPENAI_API_KEY env var.
    #[arg(long)]
    api_key: Option<String>,

    /// User message. If absent in `-p` mode, read from piped stdin.
    /// Can also be passed as the first positional argument.
    #[arg(short = 'm', long)]
    message: Option<String>,

    /// Positional message (alternative to --message / -m).
    #[arg(value_name = "MESSAGE")]
    positional_message: Option<String>,

    /// Non-interactive print mode (Claude Code's -p semantics).
    #[arg(short = 'p', long = "print")]
    print: bool,

    /// Output format for -p mode.
    #[arg(long, default_value = "text", value_parser = ["text", "json"])]
    output: String,

    /// Disable all hooks (emergency switch). Also disables `[[watch]]`.
    #[arg(long)]
    no_hooks: bool,

    /// Do not start the `[[watch]]` background pollers this run.
    #[arg(long)]
    no_watch: bool,

    /// Trust project-local resources for this run.
    #[arg(short = 'a', long = "approve")]
    approve: bool,

    /// Distrust project-local resources for this run.
    #[arg(short = 'N', long = "distrust")]
    no_approve: bool,

    /// Resume the most recently used session for this cwd.
    /// The default with no arguments; starts fresh if no history exists.
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,

    /// Resume a specific session by id (full UUID or prefix).
    #[arg(long = "session", value_name = "SESSION_ID", conflicts_with_all = ["continue_session", "fork_id"])]
    session_id: Option<String>,

    /// Fork a session: copy its history into a new session (parent_id set),
    /// then use the new session. Original is untouched.
    #[arg(long = "fork", value_name = "SESSION_ID", conflicts_with_all = ["continue_session"])]
    fork_id: Option<String>,

    /// Use this exact session id, creating the session if it doesn't
    /// exist. For scripts that want a stable, self-chosen session to
    /// resume across runs without looking up a generated UUID.
    ///
    /// With `--fork` this names the NEW session instead, and must not
    /// already exist. Mutually exclusive with `--session`/`--continue`,
    /// which select an already-existing session.
    #[arg(long = "session-id", value_name = "ID", conflicts_with_all = ["continue_session", "session_id"])]
    exact_session_id: Option<String>,

    /// Which wire protocol to use against `base_url`. Overrides
    /// `api_kind` in config.toml. `openai` (default) talks to
    /// `/chat/completions`; `anthropic` talks to `/v1/messages`.
    /// Accepts `openai` or `anthropic` (aliases: `claude`).
    #[arg(long = "api-kind", value_name = "KIND")]
    api_kind: Option<String>,

    /// Override provider/vendor detection.
    #[arg(long, value_name = "VENDOR")]
    provider: Option<String>,

    /// Account label for an explicit endpoint (does not select credentials).
    #[arg(long, value_name = "ID")]
    account: Option<String>,

    /// Load a skill file or directory (repeatable). Additive:
    /// still loads even when `--no-skills` is set.
    /// Mirrors PI's `--skill` (`pi/packages/coding-agent/src/cli/args.ts:156`).
    #[arg(long = "skill", value_name = "PATH")]
    skill: Vec<PathBuf>,

    /// Disable user + project skill discovery. Explicit `--skill` paths
    /// still load. Mirrors PI's `--no-skills` / `-ns`.
    #[arg(long = "no-skills", short = 'S')]
    no_skills: bool,

    /// Disable AGENTS.md / CLAUDE.md discovery and loading. Mirrors PI's
    /// `--no-context-files` / `-nc`.
    #[arg(long = "no-context-files", short = 'C')]
    no_context_files: bool,

    /// Replace the built-in system prompt. Accepts literal text or a path
    /// to a file. Suppresses `.nanopi/SYSTEM.md` discovery.
    #[arg(long = "system-prompt", value_name = "TEXT_OR_PATH")]
    system_prompt: Option<String>,

    /// Append to the system prompt (repeatable; values joined by a blank
    /// line). Accepts literal text or a path. Suppresses
    /// `.nanopi/APPEND_SYSTEM.md` discovery.
    #[arg(long = "append-system-prompt", value_name = "TEXT_OR_PATH")]
    append_system_prompt: Vec<String>,

    /// Restrict the built-in tools available to the model for this run
    /// to this comma-separated allowlist (e.g. `--tools bash,read,grep`).
    /// Names are canonicalized (lowercase, `_tool` stripped). Absent =
    /// all tools load, as before. Mirrors PI's `--tools`
    /// (`pi/packages/coding-agent/src/cli/args.ts`).
    #[arg(long = "tools", value_name = "LIST", value_delimiter = ',')]
    tools: Vec<String>,

    /// Don't save session (ephemeral). Nothing is persisted to
    /// `~/.nanopi/sessions/` and this run does not become the cwd's
    /// active session. A supplied `--session-id` is still used as the
    /// id in the JSON envelope. Incompatible with
    /// `--continue`/`--fork`/`--session`, which resume from disk.
    /// Mirrors PI's `--no-session`
    /// (`pi/packages/coding-agent/src/cli/args.ts:121`; `main.ts:367`).
    #[arg(long = "no-session")]
    no_session: bool,

    /// Write this run's transcript to exactly this file (created, or
    /// resumed if it exists). Never touches the cwd's active-session
    /// pointer. Used by the parent when launching an agent child.
    #[arg(
        long = "session-file",
        value_name = "PATH",
        conflicts_with_all = ["session_id", "continue_session", "fork_id", "no_session", "exact_session_id"]
    )]
    session_file: Option<PathBuf>,

    /// Stop after N model turns in this run (status `limit_reached`).
    #[arg(long = "max-turns", value_name = "N")]
    max_turns: Option<u32>,

    /// Stop once this run has used K input+output tokens.
    #[arg(long = "token-budget", value_name = "N")]
    token_budget: Option<u64>,

    /// Brief file for an agent child. Its presence marks agent mode.
    #[arg(long = "brief", value_name = "PATH")]
    brief: Option<PathBuf>,

    /// Use the named config profile (`~/.nanopi/profiles/NAME/config.toml`) for
    /// this run, without changing the saved active profile. `default`
    /// is `~/.nanopi/config.toml`. Falls back to NANOPI_PROFILE, then
    /// the profile last chosen with `/profile use`.
    #[arg(long = "profile", value_name = "NAME")]
    profile: Option<String>,

    /// Bring a session sent to the background with `/background` back to
    /// the TUI: its worker stops after the current turn (Ctrl-C while
    /// waiting cancels that turn) and the goal / loop continues here.
    /// Without an id: the newest one started in this directory.
    #[arg(long = "foreground", value_name = "SESSION_ID", num_args = 0..=1, default_missing_value = "")]
    foreground: Option<String>,

    /// List the sessions working in the background (`/background`) and exit.
    #[arg(long = "background", conflicts_with = "foreground")]
    background: bool,

    /// Internal: the background worker for a session (`/background`).
    #[arg(long = "worker", value_name = "SESSION_ID", hide = true)]
    worker: Option<String>,

    /// Manage the user-level Dream timer: status, enable [HH:MM], pause, remove.
    #[arg(long, value_names = ["ACTION", "TIME"], num_args = 1..=2)]
    dream_schedule: Option<Vec<String>>,

    /// Internal: absolute config root supplied by the Dream timer.
    #[arg(long, hide = true, requires = "dream_schedule")]
    dream_home: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Browse provider models without opening a chat session.
    Models {
        account: Option<String>,
        #[arg(long)]
        refresh: bool,
        /// Also list non-chat models (speech, image, embeddings, …).
        #[arg(long)]
        all: bool,
    },
    /// Manage global provider accounts.
    Account {
        #[command(subcommand)]
        action: Option<AccountCommand>,
    },
    /// Encrypted backup of profiles, accounts, skills, MCP servers and memory.
    #[command(
        long_about = nanopi::backup::cli::USAGE,
    )]
    Backup {
        /// `export [options]` (writes a timestamped file in the current directory) or `import <FILE> [options]`; see the usage above.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<String>,
    },
    /// Statistics: `tools [--all] [filter]` | `model-response [filter]` |
    /// `compaction [filter]` | `outcomes [filter]` | `difficulty [history]` | `backfill-outcomes [dir]` (import finished agent
    /// archives, default `.nanopi/agents`, into the dispatch outcome store).
    Stats {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<String>,
    },
    /// Import legacy global profiles into accounts.toml without changing their live settings.
    Migrate {
        /// Show planned imports without writing any files.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AccountCommand {
    List,
    /// Add an account with an interactive wizard; asks for the id when omitted.
    Add {
        id: Option<String>,
    },
    /// Show an account using an offline discovery snapshot.
    Show {
        id: String,
    },
    /// Interactively edit an existing account, without a network probe.
    Edit {
        id: String,
    },
    Remove {
        id: String,
    },
    Test {
        id: String,
    },
    Import {
        #[arg(long)]
        dry_run: bool,
    },
}

async fn account_or_models(command: &Command, profile: Option<&str>) -> Result<bool, String> {
    use nanopi::{account_ui, discovery};
    let home = nanopi::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
    match command {
        Command::Account {
            action: Some(AccountCommand::Add { id }),
        } => wizard::run_account_wizard(&home, id.as_deref()).await?,
        Command::Account {
            action: Some(AccountCommand::Edit { id }),
        } => wizard::run_account_editor(&home, id)?,
        Command::Account {
            action: Some(AccountCommand::Show { id }),
        } => {
            let store = AccountStore::load_in(&home)?;
            for line in account_ui::account_show_lines(&home, &store, id)? {
                println!("{line}");
            }
        }
        Command::Account {
            action: Some(AccountCommand::Remove { id }),
        } => {
            AccountStore::remove_in(&home, id)?;
            println!("account `{id}` removed (credentials and profile references retained)");
        }
        Command::Account {
            action: Some(AccountCommand::Import { dry_run }),
        } => {
            let (lines, ok) = account_ui::import_lines(&home, *dry_run);
            for line in lines {
                println!("{line}");
            }
            return Ok(ok);
        }
        Command::Account {
            action: Some(AccountCommand::Test { id }),
        } => {
            let store = AccountStore::load_in(&home)?;
            let list = discovery::refresh_accounts(&home, &store, Some(id), true)
                .await?
                .remove(0);
            println!("{}", account_ui::test_line(&list));
            return Ok(list.source == discovery::Source::Api);
        }
        Command::Account { .. } => {
            let store = AccountStore::load_in(&home)?;
            for line in account_ui::account_lines(&home, &store) {
                println!("{line}");
            }
        }
        Command::Models {
            account,
            refresh,
            all,
        } => {
            if let Some(name) = profile {
                nanopi::profile::validate_name(name)?;
                nanopi::profile::set_current(name);
            }
            nanopi::model_catalogue::init(false);
            let cwd = std::env::current_dir().map_err(|_| "cannot resolve current directory")?;
            // Invalid chat config must not prevent account maintenance.
            let cfg = config::load_config(&cwd).unwrap_or_default();
            let store = AccountStore::load_in(&home)?;
            let lists = if *refresh {
                discovery::refresh_accounts(&home, &store, account.as_deref(), true).await?
            } else {
                discovery::snapshots(&home, &store, account.as_deref())?
            };
            let name = nanopi::profile::current();
            let implicit = format!("@{name}");
            let (default_account, model) = cfg.named_model().map_or(
                (implicit.as_str(), cfg.model.as_deref().unwrap_or("")),
                |m| (m.account_or(&implicit), m.model()),
            );
            for line in account_ui::model_lines(
                &lists,
                &cfg,
                default_account,
                (default_account, model),
                *all,
            ) {
                println!("{line}");
            }
        }
        Command::Migrate { .. } | Command::Backup { .. } | Command::Stats { .. } => {
            unreachable!("handled separately")
        }
    }
    Ok(true)
}

/// `--foreground`: pick the background session, stop its worker at a
/// turn boundary, and return its final state (the state file is
/// consumed; the log stays).
async fn foreground_prepare(
    home: &std::path::Path,
    id: &str,
) -> Result<nanopi::background::BgState, String> {
    use nanopi::background as bg;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let st = bg::pick(&bg::list_in(home), Some(id), &cwd)?;
    if let Some(pid) = st.pid.filter(|p| bg::pid_alive(*p)) {
        bg::signal_stop(pid);
        eprintln!(
            "nanopi: stopping background worker {pid} after its current turn… (Ctrl-C cancels the turn now)"
        );
        let started = std::time::Instant::now();
        let mut last_note = std::time::Instant::now();
        let mut cancelled = false;
        while bg::pid_alive(pid) {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                _ = tokio::signal::ctrl_c(), if !cancelled => {
                    cancelled = true;
                    bg::signal_stop(pid);
                    eprintln!("nanopi: cancelling the worker's current turn…");
                }
            }
            if last_note.elapsed() > std::time::Duration::from_secs(30) {
                last_note = std::time::Instant::now();
                eprintln!(
                    "nanopi: still waiting for the turn to finish ({}s)…",
                    started.elapsed().as_secs()
                );
            }
        }
    }
    let st = bg::read_in(home, &st.session_id).unwrap_or(st);
    bg::remove_in(home, &st.session_id);
    eprintln!(
        "nanopi: background session {} — {} after {} turn(s){}",
        st.short_id(),
        st.status.as_str(),
        st.worker_turns,
        st.note
            .as_deref()
            .map(|n| format!(": {n}"))
            .unwrap_or_default()
    );
    eprintln!("nanopi: its log: {}", st.log_path.display());
    Ok(st)
}

/// Agent (child) mode: launched by a parent nanopi as an agent.
fn is_agent_mode(args: &Args) -> bool {
    args.brief.is_some() || std::env::var_os("NANOPI_AGENT_ID").is_some()
}

/// Resolve on SIGTERM (-> 143) only.
///
/// SIGINT/Ctrl-C used to race here too (killing every agent child and
/// exiting 130 the instant the signal arrived), but that ALWAYS won
/// against `print_fut` finishing on its own — a whole-future race
/// against a bare `ctrl_c().await` has no way to lose — which made
/// `src/mode/print.rs`'s own drain-window `ctrl_c` handling (D-07,
/// Addendum 2) unreachable: the outer race tore down `print_fut` before
/// its internal `select!` ever got to run. `tokio::signal::ctrl_c()`
/// fans a SIGINT out to every live listener, so `print::run_print_mode`
/// now owns its own listener for the drain window and this function no
/// longer competes for the same signal. SIGTERM keeps the old
/// kill-everything-and-exit behavior; nothing inside `run_print_mode`
/// listens for it.
async fn wait_for_term_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
                143
            }
            // No terminate-signal support on this platform/kernel:
            // nothing left to race against, so stay pending forever
            // rather than falling back to the SIGINT race this
            // function used to also run.
            Err(_) => std::future::pending().await,
        }
    }
    #[cfg(not(unix))]
    {
        std::future::pending().await
    }
}

/// Tie a child's lifetime to its parent (D-12, T-01-10). On Linux the
/// kernel delivers SIGKILL when the parent dies; the getppid check
/// closes the race where the parent died before prctl ran. Returns
/// false if the parent is already gone.
///
/// Windows has no `PDEATHSIG` equivalent and no `libc` in the
/// dependency graph (it is declared under
/// `[target.'cfg(unix)'.dependencies]`), so the whole body is unix-only
/// and this is a no-op there. The `getppid` guard needs `cfg(unix)`
/// rather than `cfg(target_os = "linux")` — it is POSIX, and macOS
/// relies on it as its only parent-death check since `prctl` is
/// Linux-only.
fn install_parent_death_signal() -> bool {
    #[cfg(unix)]
    {
        let expected: Option<i32> = std::env::var("NANOPI_PARENT_PID")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        #[cfg(target_os = "linux")]
        unsafe {
            libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            );
        }
        if let Some(pid) = expected {
            // SAFETY: getppid has no preconditions.
            let ppid = unsafe { libc::getppid() };
            if ppid != pid {
                return false;
            }
        }
    }
    true
}

/// Set once this worker has been detached from its parent (SIGUSR1).
#[cfg(unix)]
static DETACHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Q2a: a worker survives its parent when told to (SIGUSR1). Handled on a
/// tokio signal stream rather than in a raw handler: besides `prctl`, the
/// detach opens a log, `dup2`s it over stdio and writes `detached.ack` —
/// file I/O that is not async-signal-safe. The ack is written only after
/// PDEATHSIG is cleared, so the parent's wait for it closes the race.
#[cfg(unix)]
fn install_detach_handler(agent_dir: Option<&std::path::Path>) {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut usr1) = signal(SignalKind::user_defined1()) else {
        return;
    };
    let dir = agent_dir.map(std::path::Path::to_path_buf);
    tokio::spawn(async move {
        while usr1.recv().await.is_some() {
            if DETACHED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            nanopi::agent_registry::detach_self(dir.as_deref());
        }
    });
}

fn parse_startup_args<T: Into<std::ffi::OsString>>(
    argv: impl IntoIterator<Item = T>,
) -> Result<Args, clap::Error> {
    let mut argv = argv.into_iter().map(Into::into).peekable();
    let program = argv.next();
    // Check the raw argv: even a lone `--` is an explicit invocation.
    let default = (program.is_some() && argv.peek().is_none()).then(|| "--continue".into());
    Args::try_parse_from(program.into_iter().chain(default).chain(argv))
}

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build Tokio runtime");
    let mut base_move = None;
    let code = runtime.block_on(run(&mut base_move));
    // A worker's timeline writer is a detached thread: drain its queued tail
    // (the final `end` records) before the process exits. Bounded; a no-op
    // outside a worker.
    nanopi::agent::worker_timeline::shutdown(std::time::Duration::from_secs(2));
    // Dropping the runtime joins blocking jobs and stops detached async
    // tasks, some of which have cached paths into the old data root.
    drop(runtime);
    if code == ExitCode::SUCCESS {
        if let Some(plan) = base_move {
            match plan.execute() {
                Ok(path) => eprintln!(
                    "nanopi: moved global data to {}. Restart nanopi to use it.",
                    path.display()
                ),
                Err(e) => {
                    eprintln!("nanopi: base migration failed: {e:#}");
                    return ExitCode::from(1);
                }
            }
        }
    }
    code
}

async fn run(base_move: &mut Option<nanopi::base::Move>) -> ExitCode {
    let mut args = parse_startup_args(std::env::args_os()).unwrap_or_else(|err| err.exit());
    if let Some(directory) = &args.diagnostics_summary {
        return match nanopi::diagnostics::summarize(directory) {
            Ok(summary) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).unwrap_or_default()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("diagnostics summary failed ({:?})", e.kind());
                ExitCode::from(1)
            }
        };
    }
    // Off unless asked for. Held until `run` returns; a failure to start
    // never fails the command itself.
    let diagnostics_dir = args.diagnostics.take().or_else(|| {
        std::env::var_os("NANOPI_DIAGNOSTICS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    let diagnostics_level = match args.diagnostics_level.as_deref() {
        Some(flag) => nanopi::diagnostics::Level::parse(flag).unwrap_or_default(),
        None => match std::env::var("NANOPI_DIAGNOSTICS_LEVEL") {
            Ok(value) if !value.trim().is_empty() => nanopi::diagnostics::Level::parse(&value)
                .unwrap_or_else(|| {
                    eprintln!(
                        "nanopi: NANOPI_DIAGNOSTICS_LEVEL must be basic or detailed; using basic"
                    );
                    nanopi::diagnostics::Level::Basic
                }),
            _ => nanopi::diagnostics::Level::Basic,
        },
    };
    let _diagnostics = diagnostics_dir.and_then(|directory| {
        match nanopi::diagnostics::init(&directory, diagnostics_level) {
            Ok(guard) => Some(guard),
            Err(e) => {
                eprintln!(
                    "diagnostics disabled: initialization failed ({:?})",
                    e.kind()
                );
                None
            }
        }
    });
    if args.command.is_none() && args.dream_schedule.is_some() {
        if let Some(home) = &args.dream_home {
            if !home.is_absolute() {
                eprintln!("error: --dream-home must be absolute");
                return ExitCode::from(2);
            }
            // A scheduler pin outranks inherited environment overrides.
            std::env::set_var("NANOPI_BASE", home);
            std::env::set_var("NANOPI_HOME", home);
        }
    }
    if let Err(e) = nanopi::base::check_locator() {
        eprintln!("nanopi: {e:#}");
        return ExitCode::from(2);
    }
    if let Some(Command::Migrate { dry_run }) = args.command {
        let home = match require_home() {
            Ok(home) => home,
            Err(code) => return code,
        };
        let (notes, errors) = nanopi::account_ui::migrate_lines(&home, dry_run);
        for note in notes {
            println!("{note}");
        }
        for error in &errors {
            eprintln!("nanopi: {error}");
        }
        return if errors.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }
    if let Some(Command::Backup { args: words }) = &args.command {
        let home = match require_home() {
            Ok(home) => home,
            Err(code) => return code,
        };
        return match nanopi::backup::cli::run_cli(&home, words) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(e) => {
                eprintln!("nanopi backup: {e}");
                ExitCode::from(1)
            }
        };
    }
    if let Some(Command::Stats { args: words }) = &args.command {
        let Ok(cwd) = std::env::current_dir() else {
            eprintln!("error: cannot resolve current directory");
            return ExitCode::from(2);
        };
        let (lines, ok) = nanopi::stats::command_lines(&words.join(" "), &cwd);
        for line in lines {
            if ok {
                println!("{line}")
            } else {
                eprintln!("{line}")
            }
        }
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }
    if let Some(command) = args.command.as_ref() {
        return match account_or_models(command, args.profile.as_deref()).await {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(e) => {
                eprintln!("nanopi: {e}");
                ExitCode::from(1)
            }
        };
    }
    if let Some(action) = &args.dream_schedule {
        if let Some(profile) = &args.profile {
            if let Err(e) = nanopi::profile::validate_name(profile) {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
            nanopi::profile::set_current(profile);
        }
        return match nanopi::memory::schedule::cli(action).await {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::from(1)
            }
        };
    }

    // Background sessions (`crate::background`): list, take one back,
    // or be one's worker. Before the profile and cwd are settled, since
    // `--foreground` adopts the worker's directory and profile.
    let mut worker_state: Option<nanopi::background::BgState> = None;
    if args.background || args.foreground.is_some() || args.worker.is_some() {
        let home = match require_home() {
            Ok(home) => home,
            Err(code) => return code,
        };
        if args.background {
            let states = nanopi::background::list_in(&home);
            let lines = nanopi::background::list_lines(
                &states,
                nanopi::background::unix_now(),
                nanopi::background::is_running,
            );
            for l in lines {
                println!("{l}");
            }
            return ExitCode::SUCCESS;
        }
        if let Some(id) = args.worker.clone() {
            match nanopi::background::read_in(&home, &id) {
                Ok(st) => {
                    if let Err(code) = enter_cwd(&st.cwd) {
                        return code;
                    }
                    args.print = true;
                    args.session_id = Some(st.session_id.clone());
                    worker_state = Some(st);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(1);
                }
            }
        } else if let Some(id) = args.foreground.clone() {
            match foreground_prepare(&home, &id).await {
                Ok(st) => {
                    if let Err(code) = enter_cwd(&st.cwd) {
                        return code;
                    }
                    args.session_id = Some(st.session_id.clone());
                    args.continue_session = false;
                    if args.profile.is_none() && st.profile != nanopi::profile::DEFAULT {
                        args.profile = Some(st.profile.clone());
                    }
                    nanopi::background::set_restore(st);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            }
        }
    }

    let agent_mode = is_agent_mode(&args);
    if agent_mode && !install_parent_death_signal() {
        eprintln!("nanopi: parent process is gone; exiting");
        return ExitCode::from(1);
    }
    #[cfg(unix)]
    if agent_mode {
        install_detach_handler(args.brief.as_deref().and_then(|b| b.parent()));
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    if agent_mode && std::env::var_os("NANOPI_PARENT_PID").is_some() {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if DETACHED.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                if unsafe { libc::getppid() } == 1 {
                    std::process::exit(1);
                }
            }
        });
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // `--no-session` makes a run ephemeral, so it cannot combine with the
    // flags that load/resume a session from disk. Reject early with a
    // clear message rather than silently ignoring one side (PI rejects
    // the same combo).
    if args.no_session
        && (args.continue_session || args.fork_id.is_some() || args.session_id.is_some())
    {
        eprintln!("error: --no-session cannot be combined with --continue/--fork/--session");
        return ExitCode::from(2);
    }

    // A routed worker receives its complete endpoint from its owner. Do
    // not import legacy keys, load accounts, or resolve profile credentials.
    let worker = is_agent_mode(&args) && std::env::var("NANOPI_ROLE").as_deref() == Ok("worker");
    // Pick the config profile before anything reads config (the wizard
    // included, so `nanopi --profile work init` configures `work`).
    if let Some(home) = nanopi::paths::nanopi_home() {
        if !worker {
            let report = nanopi::migration::migrate_in(&home, false);
            for note in report.notes.into_iter().chain(report.errors) {
                eprintln!("nanopi: {note}");
            }
        }
        // `nanopi --profile NAME init` configures NAME, creating its
        // folder first when it is new (it has no config.toml yet, so the
        // normal resolution below would reject it).
        let init_profile = args
            .profile
            .as_deref()
            .filter(|_| is_init_subcommand(&args));
        let selected = match init_profile {
            Some(name) if nanopi::profile::exists_in(&home, name) => Ok((name.to_string(), None)),
            Some(name) => nanopi::profile::prepare_dir_in(&home, name)
                .map(|_| (name.to_string(), None))
                .map_err(|e| format!("--profile: {e}")),
            None => {
                let env = std::env::var(nanopi::profile::ENV).ok();
                nanopi::profile::resolve_startup(&home, args.profile.as_deref(), env.as_deref())
            }
        };
        match selected {
            Ok((name, warning)) => {
                if let Some(w) = warning {
                    eprintln!("nanopi: {w}");
                }
                nanopi::profile::set_current(&name);
            }
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    }

    // `nanopi init` — explicit invocation of the first-run wizard.
    // Recognized as a positional message value with no other options
    // that would imply a real chat turn. Runs BEFORE load_config so
    // a broken config.toml doesn't block reconfiguration.
    if is_init_subcommand(&args) {
        return match wizard::run_wizard(true).await {
            Ok(()) => ExitCode::from(0),
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::from(2)
            }
        };
    }

    // Load ~/.nanopi/config.toml + ./.nanopi/config.toml (both optional).
    // Failures here (malformed TOML) are fatal — better to surface early
    // than to silently ignore user intent.
    let mut cfg = match load_startup_config(&cwd) {
        Ok(c) => c,
        Err(code) => return code,
    };

    let non_interactive = args.print || !std::io::stdin().is_terminal();
    let setup_home = (!non_interactive && !is_agent_mode(&args) && cfg.named_model().is_none())
        .then(nanopi::paths::nanopi_home)
        .flatten();
    let setup_models = setup_home
        .as_ref()
        .and_then(|home| {
            let store = AccountStore::load_in(home).ok()?;
            Some(nanopi::worker_routing::discovered(home, &store))
        })
        .unwrap_or_default();

    // First-run fallthrough: if the user provided no CLI creds, no env
    // creds, and no on-disk config, launch the wizard and then re-load
    // the config so the rest of main.rs can pick up the freshly-written
    // values. Only fires when ALL three axes (model, api_key, base_url)
    // are simultaneously unresolved — partial-config users get their
    // existing targeted error message so they know what to fix.
    let model_missing = args.model.is_none()
        && std::env::var("OPENAI_MODEL").is_err()
        && cfg.model.is_none()
        && cfg
            .orchestrator
            .as_ref()
            .and_then(|o| o.model.as_ref())
            .is_none();
    let key_missing = args.api_key.is_none()
        && std::env::var("OPENAI_API_KEY").is_err()
        && cfg.api_key.is_none()
        && cfg.api_key_file.is_none();
    let base_missing = args.base_url.is_none()
        && std::env::var("OPENAI_BASE_URL").is_err()
        && cfg.base_url.is_none();
    if !worker && setup_models.is_empty() && model_missing && key_missing && base_missing {
        eprintln!("nanopi: no config found — launching first-run wizard (Ctrl-C to abort)");
        if let Err(e) = wizard::run_wizard(false).await {
            eprintln!("error: {e:#}");
            return ExitCode::from(2);
        }
        // Reload config now that the wizard has (hopefully) written one.
        cfg = match load_startup_config(&cwd) {
            Ok(c) => c,
            Err(code) => return code,
        };
    }

    let env = |k: &str| std::env::var(k).ok();
    let overrides = StartupOverrides {
        model: args.model.clone().or_else(|| env("OPENAI_MODEL")),
        base_url: args.base_url.clone().or_else(|| env("OPENAI_BASE_URL")),
        api_key: args.api_key.clone().or_else(|| env("OPENAI_API_KEY")),
        api_kind: args.api_kind.clone(),
    };
    let store = if worker {
        AccountStore::default()
    } else {
        match nanopi::paths::nanopi_home()
            .as_deref()
            .map(AccountStore::load_in)
        {
            Some(Ok(store)) => store,
            Some(Err(e)) if cfg.named_model().is_some() => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
            Some(Err(e)) => {
                eprintln!("nanopi: {e}");
                AccountStore::default()
            }
            None => AccountStore::default(),
        }
    };
    let mut temporary_profile_endpoint = false;
    let resolved = if worker {
        match (
            args.model.clone(),
            args.base_url.clone(),
            env("OPENAI_API_KEY"),
        ) {
            (Some(model), Some(base_url), Some(api_key)) => Ok(nanopi::account::ResolvedEndpoint {
                account_id: args.account.clone().unwrap_or_else(|| "@worker".into()),
                model,
                base_url,
                api_key,
                provider: args.provider.clone(),
                api_kind: args.api_kind.clone(),
                inline_think_tags: cfg.inline_think_tags,
                legacy_inline_key: false,
            }),
            _ => Err("worker launch requires an explicit model, base URL and injected key".into()),
        }
    } else {
        store
            .resolve_profile(&nanopi::profile::current(), &cfg, env, overrides)
            .or_else(|err| {
                if args.model.is_some() || args.base_url.is_some() || args.api_key.is_some() {
                    return Err(err);
                }
                // A profile with only configured accounts can reach setup before
                // it has a saved orchestrator. This is a local resolution only.
                setup_models
                    .iter()
                    .find_map(|m| {
                        let reference = nanopi::discovery::model_ref(&m.account, &m.model)?;
                        store.resolve_model(&reference, "", env).ok()
                    })
                    .inspect(|_| temporary_profile_endpoint = true)
                    .ok_or(err)
            })
    };
    let mut ep = match resolved {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(provider) = &args.provider {
        ep.provider = Some(provider.clone());
    }
    if let Some(account) = &args.account {
        ep.account_id = account.clone();
    }
    if ep.legacy_inline_key {
        eprintln!("⚠ api_key is inline in config.toml — consider api_key_file or OPENAI_API_KEY env var to avoid accidental commits");
    }
    let startup_vendor = ep.vendor();
    let model = ep.model.clone();
    let base_url = ep.base_url.clone();
    let api_key = ep.api_key.clone();
    let api_kind_raw = ep.api_kind.as_deref();

    let approve = if args.approve {
        Some(true)
    } else if args.no_approve {
        Some(false)
    } else {
        None
    };

    // Project trust decides whether project-local `.nanopi/skills/` is
    // discovered. Precedence: explicit CLI (`-a`/`-N`) > persisted
    // decision in `~/.nanopi/trust/`. Default is untrusted — matches
    // PI's "trust prompt on first encounter" model with the prompt
    // stubbed out for now.
    let project_trusted = match approve {
        Some(v) => v,
        None => nanopi::trust::is_trusted(&cwd),
    };
    let skill_load = nanopi::agent::build::SkillLoadPolicy::from_cli(
        &cwd,
        args.skill.clone(),
        args.no_skills,
        project_trusted,
        cfg.skills.disabled.clone(),
    );
    let prompt_overrides = nanopi::agent::prompt_override::PromptOverrides::from_cli(
        args.system_prompt.clone(),
        args.append_system_prompt.clone(),
        project_trusted,
    );

    let output_format = if args.output == "json" {
        print::OutputFormat::Json
    } else {
        print::OutputFormat::Text
    };

    // Resolve wire-protocol kind: CLI --api-kind overrides config's
    // api_kind. `None` = the user didn't say, so the vendor sniff gets
    // to decide (see provider::build).
    let api_kind = provider::ApiKind::from_config_opt(api_kind_raw);
    if let Some(raw) = api_kind_raw {
        if api_kind.is_none() && !raw.trim().is_empty() {
            eprintln!(
                "nanopi: unknown api_kind `{raw}` (expected `openai` or `anthropic`) \
                 — falling through to vendor sniff"
            );
        }
    }

    // Announce the protocol we will ACTUALLY speak, resolved the same
    // way provider::build resolves it. Announcing the configured kind
    // instead used to print `/v1/messages` while the vendor sniff
    // quietly rerouted the request to `/chat/completions`.
    let effective_kind =
        provider::effective_kind(api_kind, Some(startup_vendor.as_ref()), &base_url);
    if !worker && matches!(effective_kind, provider::ApiKind::Anthropic) {
        eprintln!(
            "• api_kind = anthropic — talking to {}/v1/messages",
            base_url.trim_end_matches('/')
        );
    }
    // An explicit api_kind that contradicts the vendor's own surface is
    // usually a mistake (e.g. `api_kind = "openai"` against a
    // `/anthropic` base_url). We honor the config — it's explicit — but
    // say so, because the failure mode downstream is a bare 404.
    if let Some(k) = api_kind.filter(|_| !worker) {
        let vendor_says = startup_vendor.transport_for(&base_url);
        if vendor_says != k {
            eprintln!(
                "nanopi: warning: api_kind = `{}` but vendor `{}` expects `{}` for {} \
                 — honoring your api_kind",
                kind_str(k),
                startup_vendor.id(),
                kind_str(vendor_says),
                base_url.trim_end_matches('/'),
            );
        }
    }

    // Agent supervision (01-05): one registry per run, and the
    // resolved provider settings every child inherits (D-01). `new`
    // honors NANOPI_RUN_ID, so a second nanopi process can join an
    // existing run instead of always minting a fresh one (CTL-06).
    let agent_limits = cfg.agent_config();
    let agent_registry = nanopi::agent_registry::AgentRegistry::new(&agent_limits);
    nanopi::agent_registry::set_global(agent_registry.clone());

    // D-06/D-09: before any dispatch, mark stale non-terminal agents from
    // previous runs interrupted and prune runs older than
    // archive_keep_days. Best-effort — archive IO errors never abort
    // startup (T-02-18), and both functions return early if the agents
    // root doesn't exist yet.
    {
        let agents_root = nanopi::paths::project_agents_dir(&cwd);
        let run_id = agent_registry.run_id();
        if let Err(e) = nanopi::archive::mark_interrupted(&agents_root, run_id) {
            eprintln!(
                "nanopi: debug: mark_interrupted({}): {e}",
                agents_root.display()
            );
        }
        if let Err(e) =
            nanopi::archive::auto_prune(&agents_root, run_id, agent_limits.archive_keep_days)
        {
            eprintln!("nanopi: debug: auto_prune({}): {e}", agents_root.display());
        }
    }

    let mut launch = nanopi::tool::agent::ChildLaunchSpec {
        limits: nanopi::tool::agent::ChildLimits {
            trust: Some(project_trusted),
            max_turns: agent_limits.max_turns,
            token_budget: agent_limits.token_budget,
            timeout: std::time::Duration::from_secs(agent_limits.timeout_secs),
        },
        ..Default::default()
    };
    if !worker {
        nanopi::model_catalogue::init(!non_interactive);
        let routing_ep = if cfg.work_preference().is_some()
            && ep.account_id.starts_with('@')
            && cfg.named_model().is_some()
        {
            match store.resolve_profile(
                &nanopi::profile::current(),
                &cfg,
                env,
                StartupOverrides::default(),
            ) {
                Ok(saved) => saved,
                Err(e) => {
                    eprintln!("error: cannot resolve profile routing endpoint: {e}");
                    return ExitCode::from(2);
                }
            }
        } else {
            ep.clone()
        };
        launch.configure(
            &nanopi::paths::nanopi_home().unwrap_or_default(),
            store.clone(),
            &cfg,
            routing_ep,
        );
    }
    nanopi::tool::agent::set_launch_spec(launch);

    // The TUI needs a real terminal. `-p` is the explicit non-interactive
    // mode, but a piped invocation (`echo "..." | nanopi`) implies the
    // same thing — before, that case fell through to the rustyline mode;
    // now it routes here rather than letting ratatui fail against a pipe
    // with a bare "No such device or address".
    // Per-command sudo policy for the bash tool. Probed once, before any
    // prompt is composed, so the system prompt and the gate agree.
    {
        use nanopi::sudo::{self, Role};
        let role = if is_agent_mode(&args) {
            Role::Agent
        } else if non_interactive {
            Role::Print
        } else {
            Role::Tui
        };
        let mode = cfg.sudo.mode();
        let agents = cfg.sudo.agents();
        let availability = sudo::detect(mode, role, agents);
        sudo::set_policy(sudo::Policy {
            mode,
            agents,
            availability,
            role,
        });
    }

    if !non_interactive && !agent_mode && std::io::stderr().is_terminal() {
        if let Err(e) = nanopi::memory::schedule::offer() {
            eprintln!("Dream scheduling not configured: {e:#}. Manual /dream remains available.");
        }
    }

    let result = if non_interactive {
        let from_stdin: Option<String>;
        let message = match args
            .message
            .as_deref()
            .or(args.positional_message.as_deref())
        {
            Some(m) => m,
            // `--brief` alone: the brief file is the task (RT-09).
            None if args.brief.is_some() => "",
            // A background worker's work is in its state file.
            None if worker_state.is_some() => "",
            // No message argument: read the prompt from stdin, so
            // `echo "..." | nanopi -p` works. Only when stdin is
            // actually piped — on a TTY this would silently block
            // waiting for input the user doesn't know we want.
            None if !std::io::stdin().is_terminal() => {
                let mut buf = String::new();
                if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf) {
                    eprintln!("error: reading message from stdin: {e}");
                    return ExitCode::from(2);
                }
                if buf.trim().is_empty() {
                    eprintln!("error: no message (pass one as an argument or pipe it on stdin)");
                    return ExitCode::from(2);
                }
                from_stdin = Some(buf.trim_end().to_string());
                from_stdin.as_deref().unwrap()
            }
            None => {
                eprintln!("error: no message (pass one as an argument or pipe it on stdin)");
                return ExitCode::from(2);
            }
        };
        let print_fut = print::run_print_mode(
            api_kind,
            ep.provider.clone(),
            &base_url,
            &model,
            &api_key,
            message,
            output_format,
            cwd,
            args.no_hooks,
            project_trusted,
            approve,
            args.continue_session,
            args.session_id.clone(),
            args.fork_id.clone(),
            args.exact_session_id.clone(),
            skill_load.clone(),
            args.no_context_files,
            prompt_overrides.clone(),
            cfg.inline_think_tags,
            args.tools.clone(),
            args.no_session,
            print::ChildOptions {
                account: Some(ep.account_id.clone()),
                session_file: args.session_file.clone(),
                max_turns: args.max_turns,
                token_budget: args.token_budget,
                brief: args.brief.clone(),
                agent_id: std::env::var("NANOPI_AGENT_ID").ok(),
                agent_mode,
                routed_child: worker,
                worker: worker_state.clone(),
            },
        );
        // A background worker handles SIGTERM itself: stop after the
        // current turn, so `--foreground` finds a consistent session.
        if worker_state.is_some() {
            print_fut.await
        } else
        // SIGINT/SIGTERM in print mode: kill every agent child, then exit
        // 130/143. Dropping the print future also drops each child's guard.
        {
            tokio::select! {
                r = print_fut => r,
                code = wait_for_term_signal() => {
                    nanopi::agent_registry::kill_all_global();
                    Ok(code)
                }
            }
        }
    } else {
        // Ephemeral runs are only wired through the non-interactive print
        // path (which is where the agent tool and scripts use it). The
        // TUI persists across turns and has no clean single teardown to
        // hang temp-file cleanup on; rather than half-wire it, refuse.
        if args.no_session {
            eprintln!("error: --no-session is only supported in print mode (-p)");
            return ExitCode::from(2);
        }
        let discovery_refresh = (!agent_mode)
            .then(nanopi::paths::nanopi_home)
            .flatten()
            .map(|home| nanopi::discovery::spawn_refresh(home, store));
        // `[[watch]]`: TUI only (never `-p`, never an agent/worker child),
        // global entries always, project entries only when trusted;
        // `--no-watch` and `--no-hooks` turn the sidecar off.
        let watch_plan = nanopi::watch::plan_configs(
            &cfg.watch,
            &cfg.project_watch,
            project_trusted,
            args.no_watch || args.no_hooks || agent_mode,
        );
        if watch_plan.ignored_project > 0 {
            eprintln!(
                "nanopi: {}",
                nanopi::watch::ignored_project_message(watch_plan.ignored_project)
            );
        }
        tui::run_tui_mode(
            base_move,
            discovery_refresh,
            temporary_profile_endpoint,
            ep.account_id,
            api_kind,
            ep.provider.clone(),
            &base_url,
            &model,
            &api_key,
            cwd,
            args.no_hooks,
            project_trusted,
            approve,
            args.continue_session,
            args.session_id.clone(),
            args.fork_id.clone(),
            args.exact_session_id.clone(),
            skill_load.clone(),
            args.no_context_files,
            prompt_overrides.clone(),
            ep.inline_think_tags,
            args.tools.clone(),
            watch_plan.configs,
        )
        .await
    };

    // Never leave a running child behind on exit.
    nanopi::agent_registry::kill_all_global();
    match result {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

/// Detect `nanopi init`: the positional message is exactly "init" AND
/// no other flag that would imply a real chat turn is set. Keeping the
/// check narrow means a user who literally wants to send the word "init"
/// as a prompt can still do so with `-m init`.
fn is_init_subcommand(args: &Args) -> bool {
    if args.positional_message.as_deref() != Some("init") {
        return false;
    }
    args.message.is_none()
        && !args.print
        && !args.continue_session
        && args.session_id.is_none()
        && args.fork_id.is_none()
        && args.model.is_none()
        && args.base_url.is_none()
        && args.provider.is_none()
        && args.account.is_none()
        && args.api_key.is_none()
        && args.system_prompt.is_none()
        && args.append_system_prompt.is_empty()
}

#[cfg(test)]
mod args_tests {
    use super::*;

    #[test]
    fn startup_resumes_only_for_no_arguments_or_explicit_continue() {
        for argv in [
            &["nanopi"][..],
            &["nanopi", "--continue"],
            &["nanopi", "-c"],
        ] {
            assert!(
                parse_startup_args(argv.iter().copied())
                    .unwrap()
                    .continue_session
            );
        }
        for argv in [
            &["nanopi", "--"][..],
            &["nanopi", "--", "--continue"],
            &["nanopi", "-p", "hello"],
            &["nanopi", "--session", "id"],
            &["nanopi", "--model", "m"],
            &["nanopi", "hello"],
        ] {
            assert!(
                !parse_startup_args(argv.iter().copied())
                    .unwrap()
                    .continue_session
            );
        }
        assert_eq!(
            parse_startup_args(["nanopi", "--", "--continue"])
                .unwrap()
                .positional_message
                .as_deref(),
            Some("--continue")
        );
        for (arg, kind) in [
            ("--help", clap::error::ErrorKind::DisplayHelp),
            ("--version", clap::error::ErrorKind::DisplayVersion),
        ] {
            assert_eq!(
                parse_startup_args(["nanopi", arg]).unwrap_err().kind(),
                kind
            );
        }
    }

    #[test]
    fn args_parse_child_flags() {
        let a = Args::try_parse_from([
            "nanopi",
            "-p",
            "--output",
            "json",
            "--brief",
            "/b.md",
            "--session-file",
            "/t.jsonl",
            "--tools",
            "read,grep",
            "--max-turns",
            "3",
            "--token-budget",
            "1000",
            "hi",
        ])
        .unwrap();
        assert_eq!(
            a.session_file.as_deref(),
            Some(std::path::Path::new("/t.jsonl"))
        );
        assert_eq!(a.brief.as_deref(), Some(std::path::Path::new("/b.md")));
        assert_eq!(a.max_turns, Some(3));
        assert_eq!(a.token_budget, Some(1000));
        assert_eq!(a.tools, vec!["read", "grep"]);
        assert!(is_agent_mode(&a));
    }

    #[test]
    fn args_session_file_conflicts_with_session_selectors() {
        for extra in [
            &["--session", "x"][..],
            &["--continue"][..],
            &["--fork", "x"][..],
            &["--no-session"][..],
        ] {
            let mut v = vec!["nanopi", "-p", "--session-file", "/t.jsonl"];
            v.extend_from_slice(extra);
            assert!(
                Args::try_parse_from(v).is_err(),
                "{extra:?} should conflict"
            );
        }
    }
}

/// `[compaction] auto_compact` (config.toml) AND the `/settings`
/// toggle (settings.toml); either one off disables auto-compaction
/// beyond the near-window safety pass.
/// The nanopi home directory, or an error line on stderr and exit 2.
fn require_home() -> Result<PathBuf, ExitCode> {
    nanopi::paths::nanopi_home().ok_or_else(|| {
        eprintln!("error: cannot locate the nanopi home directory");
        ExitCode::from(2)
    })
}

/// Enter a background session's working directory, or report and exit 1.
fn enter_cwd(dir: &Path) -> Result<(), ExitCode> {
    std::env::set_current_dir(dir).map_err(|e| {
        eprintln!("error: cd {}: {e}", dir.display());
        ExitCode::from(1)
    })
}

/// Load the startup config (global + project) and apply its auto-compact
/// setting. A malformed config is fatal: error line on stderr and exit 2.
fn load_startup_config(cwd: &Path) -> Result<config::Config, ExitCode> {
    let cfg = config::load_config(cwd).map_err(|e| {
        eprintln!("error: {e}");
        ExitCode::from(2)
    })?;
    apply_auto_compact(&cfg);
    Ok(cfg)
}

fn apply_auto_compact(cfg: &config::Config) {
    let settings = nanopi::settings_toml::load().auto_compact.unwrap_or(true);
    nanopi::agent::compact::set_auto_compact(cfg.auto_compact() && settings);
}
