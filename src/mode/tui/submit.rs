use super::*;

/// The line shown when a turn ended because of a loop limit rather than
/// because the model finished.
pub(super) fn turn_limit_notice(hit: Option<&str>, max_turns: u32) -> Option<String> {
    match hit {
        Some("max_turns") => Some(format!(
            "[turn stopped after {max_turns} model rounds (the per-turn limit) — say \"continue\" to keep going]"
        )),
        Some("token_budget") => Some(
            "[turn stopped: its token budget is used up — say \"continue\" to keep going]".to_string(),
        ),
        _ => None,
    }
}

/// Hand a mid-stream message to the running turn.
///
/// `Ok(msg)` means it reached the turn; `Err(msg)` hands the text back
/// because the queue is full or the turn has ended — the caller queues it as the
/// next turn rather than dropping it. Both arms return the message so
/// the caller can echo it either way.
///
/// Extracted from `handle_action` purely so this decision is reachable
/// from a test: `handle_action` needs a live `Term` and agent slot,
/// which is why the silent-drop bug survived in there in the first
/// place.
pub(super) async fn try_steer(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    msg: String,
) -> Result<String, String> {
    let stx = match steer_tx {
        Some(s) => s,
        // No turn has ever run. Not reachable through the TUI today,
        // since steering is only offered while streaming, but handled
        // rather than assumed away.
        None => return Err(msg),
    };
    // Cloned so the message survives a failed send. `TrySendError` does
    // return the payload, but unwrapping it back out of the enum is
    // more code than copying a line of user input.
    // This runs on the TUI task, which must keep draining agent events.
    // Waiting for space here deadlocks when the agent is blocked sending
    // those events and cannot reach its next steer-consumption boundary.
    match stx.try_send(SteerMessage::Steering { text: msg.clone() }) {
        Ok(()) => Ok(msg),
        // Full, or the receiver is gone (`run_turn` returned between the
        // keypress and now): hand it back for the follow-up queue.
        Err(_) => Err(msg),
    }
}

/// Interpret a bare Enter submit (no capture mode active) as either
/// exit, compact, or a chat turn. Extracted so the Submit path in
/// interpret_key stays readable now that capture modes have their
/// own branches.
/// The scrollback block an unknown command produces.
///
/// Split from the handler so its wording is testable — `insert_line`
/// needs a live `Term`. Three lines at most, and the last one is not
/// optional: refusing input without saying how to send it anyway would
/// trade a wasted turn for a stuck user.
pub(super) fn unknown_command_lines(word: &str, suggestion: Option<&str>) -> Vec<Line<'static>> {
    let red = Style::default().fg(Color::Red);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![Line::from(vec![Span::styled(
        format!("Unknown command: /{word}"),
        red,
    )])];
    if let Some(s) = suggestion {
        lines.push(Line::from(vec![Span::styled(
            format!("  Did you mean /{s}?"),
            dim,
        )]));
    }
    lines.push(Line::from(vec![Span::styled(
        format!("  Type / to list commands, or //{word} to send it to the model as text."),
        dim,
    )]));
    lines
}

/// What a submission starting with `/` actually is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashVerdict {
    /// Send it. A leading `//` escape has had one slash removed, so
    /// what the model sees is what the user meant to write.
    Prose(String),
    /// It reads as a command invocation and nothing in the palette
    /// owns the name.
    Unknown {
        word: String,
        suggestion: Option<String>,
    },
}

/// Does `word` read as a command NAME, as opposed to the head of a
/// path or a sentence?
///
/// This is the whole reason an unknown-command error is safe to add.
/// PI never errors — an unmatched `/word` just goes to the model — and
/// the case that justifies its silence is real: "/etc/nginx/nginx.conf
/// is misconfigured" is a question, not a typo. So the refusal is
/// narrowed to names a command could actually have, which is the same
/// alphabet `command::name_problem` admits: no whitespace, no
/// `/`, and here also no `.`, because every filesystem path a user
/// pastes has one or the other.
pub(super) fn looks_like_command_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

/// Edit distance, capped by the caller's threshold rather than by
/// cleverness — the inputs are two command names, so the full matrix
/// is a few hundred bytes.
///
/// In-tree on purpose: a typo hint is not worth a dependency, and the
/// obvious twenty lines are easier to audit than a fuzzy matcher whose
/// scoring nobody can predict.
pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The closest known command to `word`, if one is close enough to be
/// worth naming.
///
/// Two edits, and never more than half the word — otherwise `/ab`
/// "suggests" `/cd`, which is noise dressed as help. Case-insensitive,
/// because `/Compact` is a typo the user would like fixed rather than
/// a different command.
pub(super) fn closest_command(word: &str, known: &[&str]) -> Option<String> {
    let lower = word.to_lowercase();
    let budget = 2.min(lower.chars().count().div_ceil(2));
    known
        .iter()
        .map(|k| (edit_distance(&lower, &k.to_lowercase()), *k))
        .filter(|(d, _)| *d <= budget)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k.to_string())
}

/// Classify one submission the palette declined.
///
/// `known` is the palette's vocabulary, bare names. Pure, so the whole
/// T4.6 decision is testable without a `Term`.
pub(super) fn classify_submission(text: &str, known: &[&str]) -> SlashVerdict {
    let t = text.trim();
    // A multi-line paste is prose whatever it starts with: the palette
    // only ever looked at the first line, and refusing a wall of text
    // over its first token would be a worse bug than the one being
    // fixed.
    if !t.starts_with('/') || t.contains('\n') {
        return SlashVerdict::Prose(t.to_string());
    }
    // `//foo` is the escape hatch the error message advertises: one
    // slash is eaten and the rest goes to the model verbatim. Needed
    // because a leading space no longer works — `slash_line` trims it.
    if let Some(rest) = t.strip_prefix("//") {
        return SlashVerdict::Prose(format!("/{rest}"));
    }
    let word = t[1..].split_whitespace().next().unwrap_or("");
    // Known, yet the palette declined it — only reachable if the two
    // ever disagree. Send it rather than refuse: the old behaviour is
    // the safer answer when the vocabulary is self-contradictory.
    if known.contains(&word) || !looks_like_command_word(word) {
        return SlashVerdict::Prose(t.to_string());
    }
    SlashVerdict::Unknown {
        word: word.to_string(),
        suggestion: closest_command(word, known),
    }
}

/// Only ever sees text the palette declined, so it still does not
/// RESOLVE command names — it used to carry its own list of three
/// (`/quit`, `/exit`, `/compact`), a third source of truth beside
/// `slash_items()` and `dispatch_slash`, and the reason a leading space
/// routed the other fourteen commands to the model. The palette is
/// still the only thing that resolves a command.
///
/// What it does do (T4.6) is REFUSE: text that reads as a command
/// invocation and matches nothing in [`known_command_names`] is an
/// error shown to the user, not a billed turn spent having the model
/// explain that it has never heard of `/greet`. The vocabulary it
/// checks against is the palette's own, built by [`palette_items`] —
/// no second list, and plugin commands count because they are in it.
pub(super) fn submit_from_editor(app: &mut App, draft: String) -> KeyAction {
    match submit_or_chat(app, &draft) {
        KeyAction::StartTurn(text) => {
            capture_pending_shown(app, &draft);
            KeyAction::ChatTurn {
                text,
                draft,
                sent_at: crate::util::time::now_iso8601(),
            }
        }
        other => {
            // Refused, queued or rerouted (command, steer, compaction
            // queue): the form never reaches this turn, so the staged
            // snapshot has no owner.
            app.pending_chat_shown = None;
            app.input.push_history(&draft);
            other
        }
    }
}

/// Snapshot the editor's SHOWN form (chips as their labels) just
/// before a submit clears the buffer — the chip table goes with it, so
/// the preview can only come from here. `None` without chips.
pub(super) fn stage_pending_shown(app: &mut App) {
    app.pending_chat_shown = app
        .input
        .has_chips()
        .then(|| app.input.display().0.join("\n"));
}

/// Keep the staged shown form for a submission that is about to become
/// a pending chat, if it differs from the prompt. Consumed when the
/// turn actually starts; everything else drops it.
pub(super) fn capture_pending_shown(app: &mut App, draft: &str) {
    app.pending_chat_shown = app.pending_chat_shown.take().filter(|shown| {
        // Trimmed the same way the prompt text is: a whitespace-only
        // difference must not decide which form previews.
        shown.trim() != draft.trim()
    });
}

pub(super) fn submit_or_chat(app: &App, text: &str) -> KeyAction {
    let t = text.trim();
    if t.is_empty() {
        return KeyAction::Nothing;
    }
    // A `/goal` line inside a longer message ("answer…\n/goal …"): set
    // the goal, and send what came before it along with the first turn.
    if let Some((preamble, condition)) = split_inline_goal(t) {
        return match crate::goal::parse_args(&condition) {
            Ok(crate::goal::GoalCmd::Set(condition)) => KeyAction::GoalInline {
                preamble,
                condition,
            },
            Ok(_) => KeyAction::StartTurn(t.to_string()),
            Err(msg) => KeyAction::GoalLoopUsage(format!("{msg}\n{}", crate::goal::USAGE)),
        };
    }
    let known = known_command_names(app);
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    // Aliases are resolved before classification, so `/agent …` is judged
    // (and refused or sent) exactly like `/agents …`.
    let t = apply_aliases(t);
    let t = match classify_submission(&t, &known) {
        // Never reaches the agent, so it cannot enter the transcript.
        SlashVerdict::Unknown { word, suggestion } => {
            return KeyAction::UnknownCommand { word, suggestion };
        }
        SlashVerdict::Prose(s) => s,
    };
    let t = t.as_str();
    if app.status == Status::Streaming && !app.chat_withdrawn {
        // v0.11.0: mid-stream Enter steers the running turn instead of
        // silently doing nothing.
        return KeyAction::SteerTurn(t.to_string());
    }
    KeyAction::StartTurn(t.to_string())
}

/// `(text before, condition)` when a multi-line message has a line that
/// starts with `/goal ` — the condition is the rest of that line plus
/// every line after it. One-line messages are the palette's business.
pub(super) fn split_inline_goal(text: &str) -> Option<(String, String)> {
    if !text.contains('\n') {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| {
        let l = l.trim_start();
        l.strip_prefix("/goal")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })?;
    let first = lines[at].trim_start().strip_prefix("/goal").unwrap_or("");
    let mut condition = first.trim().to_string();
    for l in &lines[at + 1..] {
        condition.push('\n');
        condition.push_str(l);
    }
    let condition = condition.trim().to_string();
    if condition.is_empty() {
        return None;
    }
    let preamble = lines[..at].join("\n").trim().to_string();
    Some((preamble, condition))
}

/// The single line every slash path parses: the first line of the
/// buffer, with leading whitespace removed.
///
/// Everything that inspects slash input MUST go through this.
/// `sync_palette` used to test the raw line while `submit_or_chat`
/// trimmed, so one leading space closed the palette and handed
/// `" /sessions"` to `submit_or_chat` — which knew only three command
/// names and forwarded the other fourteen to the model as chat text.
pub(super) fn slash_line(input: &str) -> &str {
    input.lines().next().unwrap_or("").trim_start()
}

/// Command aliases: `(alias, command)`, bare names. An alias is rewritten to
/// its command before anything else looks at the line, so the argument
/// parser, usage text and palette behave exactly as for the real name. They
/// are deliberately not palette rows (design §4.10): the menu stays short
/// and an alias is for forgiving a typo, not for recommending.
pub(super) const ALIASES: &[(&str, &str)] = &[("agent", "agents")];

/// `line` with a leading aliased command word replaced by the real one.
/// Anything that is not `/<alias>` followed by end or whitespace is returned
/// unchanged.
pub(super) fn apply_aliases(line: &str) -> std::borrow::Cow<'_, str> {
    let lead = line.len() - line.trim_start().len();
    let rest = &line[lead..];
    if let Some(after) = rest.strip_prefix('/') {
        let word_end = after.find(char::is_whitespace).unwrap_or(after.len());
        let (word, tail) = after.split_at(word_end);
        if let Some((_, real)) = ALIASES.iter().find(|(a, _)| *a == word) {
            return std::borrow::Cow::Owned(format!("{}/{real}{tail}", &line[..lead]));
        }
    }
    std::borrow::Cow::Borrowed(line)
}

// Account subcommands that already name EXACTLY ONE required account id.
pub(super) const ACCOUNT_ID_SUBS: &[&str] = &["show", "edit", "remove", "delete", "rm", "test"];

// The `/account` vocabulary exactly as the dispatcher accepts it.
pub(super) const ACCOUNT_SUBS: &[(&str, &str)] = &[
    (
        "list",
        "Show all accounts (no argument opens the settings panel)",
    ),
    ("show", "Show one account"),
    ("add", "Add an account (wizard asks for the id if omitted)"),
    ("edit", "Edit an account"),
    ("remove", "Remove an account (aliases: delete, rm)"),
    ("test", "Probe an account's endpoint"),
    ("import", "Import legacy profiles as accounts"),
];

/// Unfiltered candidate rows for one `(command, subcommand)` argument slot.
///
/// Filling the slot reads the disk (`accounts.toml`, or every profile and
/// its config), so `sync_palette` keeps the rows here and narrows them in
/// memory as the user types the partial argument. The cache is dropped
/// when the palette closes or the slot (command, subcommand, home, active
/// marker) changes.
pub(super) struct ArgCandidateCache {
    pub(super) key: (String, String, Option<PathBuf>, String),
    pub(super) items: Vec<MenuItem<SlashCmd>>,
}

/// Profile subcommands whose next argument names an existing profile.
pub(super) fn profile_arg_sub(sub: &str) -> bool {
    matches!(
        sub,
        "use" | "copy_as_new" | "edit" | "rename" | "mv" | "delete" | "rm"
    )
}

/// Every candidate for `<command> <sub> ` before partial-prefix filtering.
/// This is the only place argument completion touches the filesystem.
pub(super) fn slot_candidates(
    command: &str,
    sub: &str,
    home: Option<&std::path::Path>,
    active: &str,
) -> Vec<MenuItem<SlashCmd>> {
    if command == "/account" {
        // Read the map keys only; skip all account fields, including inline
        // credential values. Never resolve credentials or refresh discovery.
        #[derive(serde::Deserialize)]
        struct AccountIds {
            #[serde(default)]
            accounts: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
        }
        return home
            .and_then(|h| std::fs::read_to_string(h.join(crate::account::FILE_NAME)).ok())
            .and_then(|body| toml::from_str::<AccountIds>(&body).ok())
            .into_iter()
            .flat_map(|ids| ids.accounts.into_keys())
            .filter(|id| crate::account::validate_id(id).is_ok())
            .map(|id| {
                let desc = if id == active { "active account" } else { "" };
                MenuItem::new(id, desc, SlashCmd::Account)
            })
            .collect();
    }
    let names = home
        .map(crate::profile::list_in)
        .unwrap_or_else(|| vec![crate::profile::DEFAULT.into()]);
    names.into_iter().filter(|name| {
        (sub != "copy_as_new" || home.is_some_and(|h| crate::profile::config_path_in(h, name).is_file())) && (!matches!(sub, "delete" | "rm")
            || home.is_some_and(|h| check_profile_delete(h, name, active).is_ok()))
            // Only the first rename argument names an existing profile.
            && (!matches!(sub, "rename" | "mv") || name != crate::profile::DEFAULT)
    }).map(|name| {
        let model = match home.map(|home| crate::config::load_profile_config(&crate::profile::config_path_in(home, &name))) {
            Some(Ok(cfg)) => profile_model_label(&cfg),
            Some(Err(_)) => "config could not be loaded".into(),
            None => "not configured".into(),
        };
        let marker = if name == active { "active · " } else { "" };
        MenuItem::new(name, palette_desc(&format!("{marker}{}", agents_strip::sanitize(&model))), SlashCmd::Profile)
    }).collect()
}

/// Complete the final token only, never flags or free-form/multiline arguments.
/// Backed by `cache`: the disk is read once per
/// `(command, subcommand)` slot; each further keystroke filters in memory.
/// `/account` completes subcommands or existing local account IDs, never
/// credentials.
pub(super) fn argument_candidates_cached(
    line: &str,
    home: Option<&std::path::Path>,
    active: &str,
    cache: &mut Option<ArgCandidateCache>,
) -> Option<(String, Vec<MenuItem<SlashCmd>>)> {
    let (command, rest) = line.split_once(char::is_whitespace)?;
    let (cmd, subs): (_, &[(&str, &str)]) = match command {
        "/account" => (SlashCmd::Account, ACCOUNT_SUBS),
        "/orchestrator" => (SlashCmd::Orchestrator, &[
            ("on", "Enable orchestrator mode"), ("off", "Disable orchestrator mode"),
        ]),
        "/personality" => (SlashCmd::Personality, &[
            ("efficient", "Batch checks at the end, record results as you go"),
            ("cautious", "Verify each step before moving on"),
            ("off", "Clear the session personality"),
        ]),
        "/profile" => (SlashCmd::Profile, &[
            ("use", "Switch profiles (no name opens the picker)"), ("show", "Show the active profile and routing"),
            ("list", "Show all profiles"), ("create", "Create a profile"),
            ("edit", "Edit a profile"), ("copy_as_new", "Copy a saved profile"), ("rename", "Rename a profile"),
            ("delete", "Delete a profile (asks for confirmation)"),
        ]),
        "/agents" => (SlashCmd::Agents, &[
            ("list", "List agents"),
            ("close-panel", "Close the agent panel"),
            ("stop", "Stop an agent or all agents"),
            ("continue", "Continue an agent"),
            ("transfer", "Move an agent to another model: transfer <id> [model]"),
            ("merge", "Retry an agent worktree merge"),
            ("resolve", "Resolve an agent merge conflict"),
            ("clean", "Clean agent archives"),
        ]),
        "/jobs" => (SlashCmd::Jobs, &[
            ("list", "List background jobs"),
            ("cancel", "Cancel a job: cancel <id|all> (asks first while a turn is streaming)"),
            ("clean", "Hide finished jobs and clear the failure mark"),
        ]),
        "/watch" => (SlashCmd::Watch, &[
            ("list", "One line per watch: state, last poll, count, notices/limit, pending, failures"),
            ("pause", "Pause a watch: pause <name|all>"),
            ("resume", "Resume a watch (clears failures, polls now): resume <name|all>"),
            ("run", "Poll a watch now (cooldown still applies): run <name>"),
        ]),
        "/base" => (SlashCmd::Base, &[("migrate", "Move the global data directory (asks for confirmation)")]),
        STATS_SLASH => (SlashCmd::Stats, &[
            ("tools", "Tool call durations per class: [--all] [filter]"),
            ("model-response", "Model response times across sessions: [filter]"),
            ("compaction", "Recent compaction and continuation measurements: [filter]"),
            ("outcomes", "Dispatch success per account/model × difficulty: [--unknown] [filter]"),
            ("difficulty", "Task difficulty points and calibration: [history | set <key> <value> | apply | dismiss | rollback]"),
            ("backfill-outcomes", "Import finished agent archives into outcomes: [dir]"),
        ]),
        "/backup" => (SlashCmd::Backup, &[
            ("export", "Write a timestamped encrypted backup in the current directory (asks for a password)"),
            ("import", "Compare, choose skip/merge/overwrite per group, then restore (asks for a password)"),
        ]),
        _ => return None,
    };
    // `/account` always answers (an empty list keeps its palette open so
    // Enter dispatches); other commands close the palette with no rows.
    let account = cmd == SlashCmd::Account;
    let rest = rest.trim_start();
    if let Some((sub, partial)) = rest.split_once(char::is_whitespace) {
        let partial = partial.trim_start();
        let prefix = format!("{command} {sub} ");
        if cmd == SlashCmd::Agents && sub == "clean" && !partial.contains(char::is_whitespace) {
            let items: Vec<_> = [
                ("--older", "Clean archives older than a number of days"),
                ("--keep", "Keep a number of recent archives"),
            ]
            .into_iter()
            .filter(|(flag, _)| flag.starts_with(partial))
            .map(|(flag, desc)| MenuItem::new(flag, desc, SlashCmd::Agents))
            .collect();
            return (!items.is_empty()).then_some((prefix, items));
        }
        let completes = match cmd {
            SlashCmd::Account => ACCOUNT_ID_SUBS.contains(&sub),
            SlashCmd::Profile => profile_arg_sub(sub),
            _ => false,
        };
        if cmd == SlashCmd::Jobs && sub == "cancel" && !partial.contains(char::is_whitespace) {
            // Live job ids change under us: never cached.
            *cache = None;
            let mut items = job_id_items(partial);
            if "all".starts_with(partial) {
                items.push(MenuItem::new("all", "every running job", SlashCmd::Jobs));
            }
            return (!items.is_empty()).then_some((prefix, items));
        }
        if !completes || partial.contains(char::is_whitespace) {
            *cache = None;
            return account.then_some((prefix, Vec::new()));
        }
        let key = (
            command.to_owned(),
            sub.to_owned(),
            home.map(|h| h.to_path_buf()),
            active.to_owned(),
        );
        if cache.as_ref().map_or(true, |c| c.key != key) {
            let items = slot_candidates(command, sub, home, active);
            *cache = Some(ArgCandidateCache { key, items });
        }
        let items: Vec<_> = cache
            .as_ref()
            .map_or(&[][..], |c| &c.items[..])
            .iter()
            .filter(|item| item.label.starts_with(partial))
            .cloned()
            .collect();
        return (account || !items.is_empty()).then_some((prefix, items));
    }
    *cache = None;
    let items: Vec<_> = subs
        .iter()
        .filter(|(name, _)| {
            name.starts_with(rest)
                || (account
                    && *name == "remove"
                    && ["delete", "rm"].iter().any(|alias| alias.starts_with(rest)))
        })
        .map(|&(name, desc)| MenuItem::new(name, desc, cmd.clone()))
        .collect();
    let mut items = items;
    if cmd == SlashCmd::Jobs {
        items.extend(job_id_items(rest));
    }
    (account || !items.is_empty()).then_some((format!("{command} "), items))
}

/// Short ids of this session's jobs (not cleaned) starting with `partial`,
/// with a state hint. Nothing when this process never ran a job.
fn job_id_items(partial: &str) -> Vec<MenuItem<SlashCmd>> {
    let Some(manager) = crate::tool::job::JobManager::shared_peeked() else {
        return Vec::new();
    };
    manager
        .views()
        .into_iter()
        .filter(|v| !v.dismissed && v.short_id.starts_with(&partial.to_ascii_lowercase()))
        .map(|v| MenuItem::new(v.short_id.clone(), v.state.as_str(), SlashCmd::Jobs))
        .collect()
}

/// Sync palette state with the input buffer: open if the first line
/// starts with `/`, else close. Also refreshes the filter query. When
/// skills are loaded, their `/skill:<name>` entries are appended to
/// the built-in list — mirrors PI's autocomplete provider
/// (interactive-mode.ts:649-661).
pub(super) fn sync_palette(app: &mut App) {
    if app.base_confirm.is_some()
        || app.jobs_confirm.is_some()
        || app.quit_confirm.is_some()
        || app.profile_delete.is_some()
        || app.profile_wizard.is_some()
        || app.account_editor.is_some()
        || app.backup_prompt.is_some()
        || app.backup_import.is_some()
        || app.profile_editor.is_some()
        || app.account_panel.is_some()
        || app.profile_picker.is_some()
        || app.ask_user.is_some()
    {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
        return;
    }
    // The palette was closed since the last sync (dispatch, Esc, a modal):
    // whatever it cached may be stale now, e.g. after `/account remove`.
    if app.palette.is_none() {
        app.palette_arg_cache = None;
    }
    // A buffer that opens with a paste/image chip starts with an object,
    // not a command, whatever the text behind the chip begins with.
    if app.input.starts_with_chip() {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
        return;
    }
    let full = app.input.as_string();
    let first_line = apply_aliases(slash_line(&full));
    let first_line = first_line.as_ref();
    // A filesystem path is not a command. `slash_line` trims, so the
    // pasted line `␣/tmp/nexusterm-paste-….png` used to read as a
    // `/tmp/…` command here: the palette opened with filter
    // `tmp/…png`, showed "(no matches)", and — the worse half — the
    // open overlay squeezed the input box to one row that rendered
    // only the LAST wrapped segment (`…3ce42b.png (line 1/1)`). The
    // buffer was intact; the display lied about what would be sent.
    // Gate on the same vocabulary `classify_submission` refuses on, so
    // the palette and dispatch can no longer disagree about what a
    // command looks like: the first token must be absent (bare `/`
    // while typing) or a name a command could actually have —
    // `looks_like_command_word` rejects `/` and `.`, i.e. every
    // filesystem path. `␣/sessions` (leading whitespace stays
    // meaningless) and `/image /tmp/x.png` (only the FIRST token is
    // judged) still open the palette.
    let first_token = first_line
        .strip_prefix('/')
        .and_then(|r| r.split_whitespace().next());
    let command_shaped = first_token.map_or(true, looks_like_command_word);
    if let Some((prefix, items)) =
        (first_line.starts_with('/') && command_shaped && !full.contains('\n'))
            .then(|| {
                // Tool names come from the live registry, not from disk.
                if let Some(found) = tool_list::name_candidates(first_line, &app.tools_cache) {
                    return Some(found);
                }
                let active = if first_token == Some("account") {
                    app.account_id.clone()
                } else {
                    crate::profile::current()
                };
                argument_candidates_cached(
                    first_line,
                    crate::paths::nanopi_home().as_deref(),
                    &active,
                    &mut app.palette_arg_cache,
                )
            })
            .flatten()
    {
        app.palette = Some(MenuState::new(items));
        app.palette_arg_prefix = Some(prefix);
    } else if let Some(after_slash) = first_line.strip_prefix('/') {
        if !command_shaped {
            // Not command-shaped at all (first token is a path): close
            // any palette a previous state left open instead of
            // filtering it down to "(no matches)".
            app.palette = None;
            app.palette_arg_prefix = None;
            app.palette_arg_cache = None;
        } else {
            if app.palette_arg_prefix.take().is_some() || app.palette.is_none() {
                app.palette = Some(MenuState::new(palette_items(app)));
            }
            if let Some(m) = app.palette.as_mut() {
                m.set_filter(after_slash.split_whitespace().next().unwrap_or(""));
            }
        }
    } else {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
    }
}
