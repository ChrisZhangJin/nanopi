use super::*;

// ─────────────────────────────────────────────────────────────────────
// Key → action
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub(super) enum KeyAction {
    Nothing,
    StartTurn(String),
    ChatTurn {
        text: String,
        draft: String,
    },
    /// v0.11.0: user typed + hit Enter WHILE the agent was streaming.
    /// The text is routed into the running turn's steer channel as a
    /// `SteerMessage::Steering` instead of starting a new turn.
    /// Matches Pi's behavior (type mid-stream → steer the agent).
    SteerTurn(String),
    /// v0.11.0: the user picked a plugin command out of the palette.
    RunPluginCommand {
        name: String,
        args: String,
    },
    /// v0.11.0: the blocking plugin-command task finished. Dispatched
    /// by the main loop's tick, the same way `SummaryFinished` is.
    PluginCommandFinished {
        name: String,
        outcome: Result<crate::command::CommandAction, String>,
    },
    CancelTurn,
    /// Leave now, unconditionally (the old quit; also the end of
    /// `RequestQuit` when nothing is in flight).
    Exit,
    /// `/quit`, `/exit`, idle Ctrl+C, empty-line Ctrl+D: exit, unless work
    /// is still running — then ask first (`quit.rs`).
    RequestQuit,
    /// Quit and stop the listed in-flight work (overlay "Stop", Ctrl+C in
    /// the overlay, or `on_quit_with_work = "stop"`).
    QuitStop(LiveWork),
    /// Quit leaving the live agents running, detached (overlay "Keep", the
    /// default, or `on_quit_with_work = "keep"`; unix only).
    #[cfg_attr(not(unix), allow(dead_code))]
    QuitKeep(LiveWork),
    ShowBase,
    RequestBaseMove(String),
    ConfirmBaseMove(crate::base::Move),
    CancelBaseMove,
    BaseUsage,
    Compact,
    OpenModelPicker,
    SwapModel(ModelChoice),
    Account(String),
    /// `/stats …` (raw argument string).
    Stats(String),
    Backup(String),
    /// A decision in the backup import review overlay.
    BackupImport(crate::mode::backup_import::ImportEvent),
    /// A decision in the `/profile edit|create` overlay.
    ProfileEditor(crate::mode::profile_editor::EditorEvent),
    /// A change or close in the `/account` settings overlay.
    AccountPanel(crate::mode::account_panel::PanelEvent),
    /// `/model refresh [account]`: force model discovery, then open the picker.
    RefreshModels(Option<String>),
    /// Shift+Tab (PI's `app.thinking.cycle`): step through Off →
    /// Minimal → Low → Medium → High → Xhigh → Max → Off and apply
    /// the next level to the current Agent.
    CycleThinking,
    ExpandLastTool,
    /// Ctrl+G (UI-02): flip `agents_strip_expanded`. A no-op when the
    /// agents strip is empty — nothing to expand (D-05, display-only).
    ToggleAgentsStrip,
    /// Esc, when the strip is expanded and no turn/tool is running
    /// (05-03-PLAN.md interfaces: must consume the Esc so it doesn't
    /// also arm the double-Esc fork-picker timer).
    CollapseAgentsStrip,
    /// `/new`: swap the Agent for a fresh session in the same cwd.
    NewSession,
    /// `/resume`: open a picker over sessions on disk.
    OpenResumePicker,
    /// User picked a session in the resume picker.
    ResumeSession(PathBuf),
    /// `/hotkeys`: dump keybinding help into scrollback.
    ShowHotkeys,
    ShowTestImage,
    /// `/image <path>` (the raw argument; empty shows usage).
    ShowImage(String),
    /// v0.9.3: `/settings` — dump interaction settings + toml path.
    ShowSettings,
    /// v0.9.3: `/keybindings` — dump keybindings + toml override key.
    ShowKeybindings,
    /// `/skills`: dump the loaded skill list into scrollback.
    ShowSkills,
    /// `/tools`: dump the live tool registry into scrollback.
    ShowTools,
    /// `/mcp`: print the MCP server report into scrollback.
    ShowMcp,
    ShowWorkerUsage,
    /// Bare `/name` — print the session's current name to scrollback.
    ShowCurrentName,
    /// `/name X` — set the session name to `X` on the header.
    ApplyName(String),
    /// `/agents clean ...` parsed successfully — run the prune.
    CleanAgents(crate::archive::CleanMode),
    /// `/sessions` / `/sessions list` — list every session file.
    ListSessions,
    /// `/sessions clean ...` parsed successfully — run the prune.
    CleanSessions(SessionsClean),
    /// `/sessions ...` with bad arguments — print usage, delete nothing.
    SessionsUsage(String),
    /// `/agents list` — print the agents with id, name and state, the
    /// finished ones of this run marked as such.
    ListAgents,
    /// `/jobs ...` parsed successfully (design §5.6).
    Jobs(JobsCmd),
    /// `/jobs ...` with bad arguments: print the usage line.
    JobsUsage(String),
    /// `/watch ...` parsed successfully (watch-sidecar §8.2).
    Watch(WatchCmd),
    /// `/watch ...` with bad arguments: print the usage line.
    WatchUsage(String),
    /// The streaming-time `/jobs cancel` question was answered `y`.
    JobsCancelConfirmed(JobsCancelTarget),
    /// ... or declined.
    JobsCancelDeclined,
    /// Bare `/agents` — open the picker over every agent of this run.
    OpenAgentsPicker,
    /// `/agents continue <agent> [message]`.
    ContinueAgent {
        query: String,
        message: Option<String>,
    },
    /// `/agents merge <agent>` / `/agents resolve <agent>` (M5).
    MergeAgent(String),
    ResolveAgent(String),
    /// `/agents stop <id|name-prefix|all>` — stop agents. Works while a
    /// turn is streaming; never touches the turn.
    StopAgents(AgentStopTarget),
    /// `/agents ...` with bad/missing arguments — print the usage
    /// line, delete nothing (T-02-19).
    AgentsUsage(String),
    /// `/orchestrator on/off` parsed successfully;
    /// `Some(bool)` = explicit `on`/`off`. Runs the in-place
    /// registry/prompt swap on the current Agent and takes effect from
    /// the next turn (D-02).
    SetOrchestrator(bool),
    /// Bare `/orchestrator`: report the current mode, change nothing.
    ShowOrchestrator,
    /// `/orchestrator <bad arg>` — print the usage line, change
    /// nothing (T-06-05).
    OrchestratorUsage(String),
    /// `/profile ...` parsed successfully.
    Profile(ProfileCmd),
    /// `/profile ...` with bad arguments — print usage, change nothing.
    ProfileUsage(String),
    /// Enter while the profile wizard runs: the answer to its question.
    ProfileWizardInput(String),
    /// Esc / Ctrl-C while the profile wizard runs.
    ProfileWizardCancel,
    /// `/goal …` parsed.
    Goal(crate::goal::GoalCmd),
    /// `/loop …` parsed (Esc on an empty idle prompt sends `Stop`).
    Loop(crate::loops::LoopCmd),
    /// `/schedule …` parsed.
    Schedule(crate::schedule::ScheduleCmd),
    /// `/goal` or `/loop` with bad arguments.
    GoalLoopUsage(String),
    /// `/background [list]`.
    Background(String),
    /// `/effort …` parsed.
    Effort(EffortCmd),
    /// `/personality …` parsed (todo-0.19.1 #7).
    Personality(PersonalityCmd),
    /// Picker Enter: open the read-only live panel for this agent.
    OpenAgentPanel(String),
    /// Esc with the panel focused, or `/agents close-panel`.
    CloseAgentPanel,
    /// Esc on an empty idle prompt (or `/goal clear`) while a `/goal`
    /// alignment interview is still asking: nothing was started.
    CancelGoalPrep,
    /// PgUp (+1) / PgDn (-1), or Shift+↑/↓ while the prompt is empty:
    /// scroll the panel by a page.
    ScrollAgentPanel(i32),
    /// ↑ / ↓ with the panel focused: scroll the content one row at a
    /// time (the input box is not receiving keys then).
    ScrollAgentPanelLines(i32),
    /// Home with an empty prompt: jump the panel to the top.
    ScrollAgentPanelTop,
    /// End with an empty prompt: back to the panel's live bottom.
    ScrollAgentPanelBottom,
    /// Tab (empty prompt): cycle the panel between activity and timeline.
    SwitchAgentPanelTab,
    /// ← (-1) / → (+1) with the panel focused: the previous / next tab
    /// of the resident tab bar (`Tab` keeps cycling forward).
    CyclePanelTab(i32),
    /// `/agents close`: close the panel and point at `/agents close-panel`.
    CloseAgentPanelLegacy,
    /// `[` (-1) / `]` (+1) with the panel focused: show the previous / next
    /// agent in the same panel.
    CycleAgentPanel(i32),
    /// `d` with the panel focused: show / hide the Timeline tab's
    /// drill-down detail (request numbers, batches, critical spans) or
    /// the Model Requests tab's selected-row detail.
    ToggleAgentPanelDetail,
    /// `n` (+1) / `p` (-1) on the Model Requests tab: move the selected
    /// request — the row `d` expands. Claimed only on that tab.
    SelectAgentPanelRequest(i32),
    /// `/memory …` (raw arguments).
    Memory(String),
    /// `/dream …` (raw arguments).
    Dream(String),
    /// A Dream run finished.
    DreamFinished(Result<crate::memory::DreamReport, String>),
    /// A background `/compact` finished.
    CompactFinished(CompactOutcome),
    /// A `/goal` line inside a longer message: set the goal; the text
    /// before it goes with the first goal turn.
    GoalInline {
        preamble: String,
        condition: String,
    },
    /// `/copy`: copy the last assistant message via OSC 52.
    CopyLastReply,
    /// `/export [path]` — write the current session to a file.
    /// Empty path auto-generates `./nanopi-session-<ts>_<8>.html`.
    /// `.jsonl` extension picks JSONL, everything else defaults to HTML.
    ApplyExport(String),
    /// `/import <path>` — load a JSONL and switch to it. Bare
    /// `/import` (empty) prints a usage warning.
    ApplyImport(String),
    /// User double-tapped Esc on an empty editor — build the
    /// user-message picker from the current session.
    OpenForkPicker,
    /// User selected a fork target in the picker — but the fork isn't
    /// executed yet. If the target sits inside the current session and
    /// isn't the very last entry, we open the "Summarize branch?"
    /// modal first (PendingFork stashed on the App). Otherwise the
    /// fork runs immediately as if the user picked "No summary".
    ForkChosen(PathBuf, usize),
    /// User picked one of the 3 summary options. `Custom` transitions
    /// into capture mode, waiting for the user to type instructions.
    SummaryChosen(SummaryChoice),
    /// While capture_custom_prompt is on, the input box's Enter fires
    /// this instead of a chat turn: the typed text is the custom
    /// summarization prompt.
    RunCustomSummary(String),
    /// A queued summarize task finished; commit its output to a fork.
    /// Dispatched by the main loop's tick when `summarize_task.
    /// is_finished()`.
    SummaryFinished(SummarizeOutcome),
    /// User pressed Esc in the summary modal — abandon the pending
    /// fork, don't switch sessions.
    CancelPendingFork,
    /// `/reload`: re-read config.toml / settings.toml / skills without
    /// exiting the session. New skills become visible on the next turn.
    Reload,
    /// T4.6: the submission read as a command and the palette has no
    /// such name. Scrollback only — it never reaches the model and
    /// never enters the session transcript, the same rule
    /// [`crate::command::CommandAction::Error`] follows.
    UnknownCommand {
        word: String,
        suggestion: Option<String>,
    },
    /// todo-0.19.1 §5 (T6): force-insert the oldest Queued prompt —
    /// cancel the running model request and resend its prompt merged
    /// with the queued one as a single request. Only ever produced
    /// while a cancellable request is streaming and the Queued area
    /// holds something; anywhere else the chord is consumed as a
    /// no-op.
    ForceInsertQueued,
}

/// Dispatch one key event. Palette (if open) claims navigation keys
/// first; everything else flows through TextBuffer. After the key is
/// handled, the palette's open/closed state is re-synced against the
/// input buffer (open ⇔ first line starts with `/`).
pub(super) fn interpret_key(app: &mut App, k: KeyEvent) -> KeyAction {
    if app.quit_confirm.is_some() {
        return quit_confirm_key(app, k);
    }
    if app.jobs_confirm.is_some() {
        return match sudo_key_decision(k) {
            Some(true) => KeyAction::JobsCancelConfirmed(app.jobs_confirm.take().unwrap()),
            Some(false) => {
                app.jobs_confirm = None;
                KeyAction::JobsCancelDeclined
            }
            None => KeyAction::Nothing,
        };
    }
    if app.base_confirm.is_some() {
        return match sudo_key_decision(k) {
            Some(true) => KeyAction::ConfirmBaseMove(app.base_confirm.take().unwrap()),
            Some(false) => {
                app.base_confirm = None;
                KeyAction::CancelBaseMove
            }
            None => KeyAction::Nothing,
        };
    }
    if let Some(confirm) = app.profile_delete.as_mut() {
        return match confirm.menu.handle_key(k) {
            MenuAction::Chosen(ProfileDeleteChoice::Delete) => {
                let name = app.profile_delete.take().unwrap().name;
                KeyAction::Profile(ProfileCmd::Delete {
                    name,
                    confirmed: true,
                })
            }
            MenuAction::Chosen(ProfileDeleteChoice::Cancel) | MenuAction::Cancel => {
                app.profile_delete = None;
                KeyAction::Nothing
            }
            _ => KeyAction::Nothing,
        };
    }
    if let Some(b) = app.backup_import.as_mut() {
        return match b.view.handle_key(k) {
            crate::mode::backup_import::ImportEvent::None => KeyAction::Nothing,
            ev => KeyAction::BackupImport(ev),
        };
    }
    if let Some(e) = app.profile_editor.as_mut() {
        return match e.handle_key(k) {
            crate::mode::profile_editor::EditorEvent::None => KeyAction::Nothing,
            ev => KeyAction::ProfileEditor(ev),
        };
    }
    if let Some(p) = app.account_panel.as_mut() {
        return match p.handle_key(k) {
            crate::mode::account_panel::PanelEvent::None => KeyAction::Nothing,
            ev => KeyAction::AccountPanel(ev),
        };
    }
    if let Some(form) = app.account_editor.as_mut() {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('c')) {
            app.input.clear();
            return KeyAction::ProfileWizardCancel;
        }
        if form.confirm {
            if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return KeyAction::ProfileWizardInput("y".into());
            }
            if matches!(k.code, KeyCode::Char('n') | KeyCode::Char('N')) {
                form.confirm = false;
            }
            return KeyAction::Nothing;
        }
        if ctrl && k.code == KeyCode::Char('s') && !form.editing {
            match form.editor.form_confirm() {
                Ok(()) => {
                    form.confirm = true;
                    form.error = None;
                }
                Err(e) => form.error = Some(e),
            }
            return KeyAction::Nothing;
        }
        if form.editing {
            if k.code == KeyCode::Enter && k.modifiers.is_empty() {
                let text = app.input.as_string();
                app.input.clear();
                return KeyAction::ProfileWizardInput(text);
            }
            match k.code {
                KeyCode::Char(_)
                    if !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.input.handle_key(k);
                }
                KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
                    if k.modifiers.is_empty() =>
                {
                    app.input.handle_key(k);
                }
                _ => {}
            }
        } else {
            match k.code {
                KeyCode::Up | KeyCode::BackTab => form.focus = (form.focus + 3) % 4,
                KeyCode::Down | KeyCode::Tab => form.focus = (form.focus + 1) % 4,
                KeyCode::Enter => {
                    form.editor.form_select(form.focus);
                    form.editing = true;
                    form.error = None;
                }
                _ => {}
            }
        }
        return KeyAction::Nothing;
    }
    if app.profile_wizard.is_some()
        || app.account_editor.is_some()
        || app.account_panel.is_some()
        || app.backup_prompt.is_some()
        || app.profile_picker.is_some()
    {
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        if (k.code == KeyCode::Esc && k.modifiers.is_empty()) || ctrl_c {
            app.input.clear();
            return KeyAction::ProfileWizardCancel;
        }
        // Own all keys, including a leading '/', and never record an answer in history.
        if k.code == KeyCode::Enter && k.modifiers.is_empty() {
            let text = app.input.as_string();
            app.input.clear();
            return KeyAction::ProfileWizardInput(text);
        }
        match k.code {
            KeyCode::Char(_)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.input.handle_key(k);
            }
            KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
                if k.modifiers.is_empty() =>
            {
                app.input.handle_key(k);
            }
            _ => {}
        }
        return KeyAction::Nothing;
    }
    if let Some(action) = app.capture_key_for {
        if k.code == KeyCode::Esc {
            app.capture_key_for = None;
            app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
            return KeyAction::Nothing;
        }
        let spec = crate::keys::KeySpec {
            code: k.code,
            mods: k.modifiers,
        };
        app.bindings.set(action, spec);
        app.settings_file.keybindings = app.bindings.overrides();
        let _ = crate::settings_toml::save(&app.settings_file);
        app.capture_key_for = None;
        app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
        return KeyAction::Nothing;
    }
    if app.keybindings_menu.is_some() {
        let m = app.keybindings_menu.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(action) => {
                app.keybindings_menu = None;
                app.capture_key_for = Some(action);
                return KeyAction::Nothing;
            }
            MenuAction::Cancel => {
                app.keybindings_menu = None;
                app.settings_menu = Some(build_settings_menu(&app.settings_file));
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    if app.settings_menu.is_some() {
        let m = app.settings_menu.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(row) => {
                if row == SettingsRow::Keybindings {
                    app.settings_menu = None;
                    app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
                } else {
                    cycle_settings_row(app, row);
                    app.settings_menu = Some(build_settings_menu(&app.settings_file));
                }
                return KeyAction::Nothing;
            }
            MenuAction::Cancel => {
                app.settings_menu = None;
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // Ctrl+O — expand the last tool output (PI's `app.tools.expand`).
    if app
        .bindings
        .matches(crate::keys::ActionId::ExpandLastTool, k)
    {
        return KeyAction::ExpandLastTool;
    }
    // Ctrl+G — toggle the agents strip (UI-02, D-05: the ONLY strip key;
    // no key here ever stops/approves/messages an agent).
    if app
        .bindings
        .matches(crate::keys::ActionId::ToggleAgentsStrip, k)
    {
        return KeyAction::ToggleAgentsStrip;
    }

    // ── Summary modal (highest priority once open) ──────────────────
    if app.summary_prompt.is_some() {
        let m = app.summary_prompt.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(choice) => {
                app.summary_prompt = None;
                return KeyAction::SummaryChosen(choice);
            }
            MenuAction::Cancel => {
                app.summary_prompt = None;
                return KeyAction::CancelPendingFork;
            }
            // Tab in a modal picker is a no-op — nothing to autocomplete
            // when the user is choosing one of a fixed short list.
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Resume picker ───────────────────────────────────────────────
    if app.resume_picker.is_some() {
        let m = app.resume_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(path) => {
                app.resume_picker = None;
                app.input.clear();
                return KeyAction::ResumeSession(path);
            }
            MenuAction::Cancel => {
                app.resume_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Agents picker ───────────────────────────────────────────────
    // Handled here, ahead of the "Esc during a streaming turn" rule below,
    // so that Esc closes the picker and nothing else: it must not reach
    // `CancelTurn`, and no key in here touches the registry. Enter hands
    // the chosen id to `OpenAgentPanel`, which only reads.
    if app.agents_picker.is_some() {
        let m = app.agents_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(id) => {
                app.agents_picker = None;
                app.input.clear();
                return KeyAction::OpenAgentPanel(id);
            }
            MenuAction::Cancel => {
                app.agents_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            // `ChosenRaw`: Enter on a filter that matches no agent. There is
            // nothing to open, so the picker stays and the filter can be
            // edited.
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Live agent panel (read-only) ───────────────────────────────
    // Two focuses (design §4.3). `Console`: the panel claims nothing except
    // the focus-switch key, so every key behaves as without a panel (Esc
    // still interrupts a streaming turn). `Panel`: the panel owns the
    // keyboard below, and Esc only closes it — never the turn, whatever the
    // streaming state or the input box holds. Ctrl+C and every other
    // Ctrl/Alt chord are not claimed in either focus.
    if app.agent_panel_id.is_some()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.fork_picker.is_none()
        && app.resume_picker.is_none()
    {
        use crate::mode::agent_panel::Focus;
        if app.bindings.matches(crate::keys::ActionId::FocusSwitch, k) {
            app.agent_focus = match app.agent_focus {
                Focus::Console => Focus::Panel,
                Focus::Panel => Focus::Console,
            };
            app.status_note = None;
            app.panel_note_until = None;
            return KeyAction::Nothing;
        }
        if app.agent_focus == Focus::Panel {
            let plain = !k
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            match k.code {
                KeyCode::Esc if k.modifiers.is_empty() => return KeyAction::CloseAgentPanel,
                KeyCode::PageUp => return KeyAction::ScrollAgentPanel(1),
                KeyCode::PageDown => return KeyAction::ScrollAgentPanel(-1),
                // Mac keyboards have no PageUp/PageDown keys: Fn+↑/↓ send
                // them, and Shift+↑/↓ pages here as the portable equivalent.
                // A terminal that speaks the kitty keyboard protocol reports
                // Command+↑/↓ as crossterm `SUPER`; it pages the same way.
                // Nothing is enabled globally for this (no keyboard-
                // enhancement push): the key only arrives when the terminal
                // itself sends it, and under Console focus it is never
                // claimed — the existing alternatives stay.
                KeyCode::Up | KeyCode::Down
                    if k.modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::SUPER) =>
                {
                    return KeyAction::ScrollAgentPanel(if k.code == KeyCode::Up { 1 } else { -1 });
                }
                KeyCode::Home => return KeyAction::ScrollAgentPanelTop,
                KeyCode::End => return KeyAction::ScrollAgentPanelBottom,
                KeyCode::Tab if k.modifiers.is_empty() => return KeyAction::SwitchAgentPanelTab,
                // ← / → step through the resident tab bar (previous /
                // next page). Empty modifiers only: Shift already means
                // "page" for ↑/↓, so Shift+←/→ is left alone.
                KeyCode::Left if k.modifiers.is_empty() => return KeyAction::CyclePanelTab(-1),
                KeyCode::Right if k.modifiers.is_empty() => return KeyAction::CyclePanelTab(1),
                KeyCode::Char('[') if plain => return KeyAction::CycleAgentPanel(-1),
                KeyCode::Char(']') if plain => return KeyAction::CycleAgentPanel(1),
                // `d`: show / hide the drill-down detail — the Timeline
                // tab's spans (todo-0.19.1 #2), the Model Requests tab's
                // selected row. Under Console focus `d` is typed.
                KeyCode::Char('d') if plain => return KeyAction::ToggleAgentPanelDetail,
                // `n` / `p`: the Model Requests tab's newer / older
                // request selection (the row `d` expands). Claimed only
                // on that tab; under Console focus they are typed.
                KeyCode::Char('n') | KeyCode::Char('p')
                    if plain
                        && app.agent_panel.as_ref().is_some_and(|p| {
                            p.view.tab() == crate::mode::agent_panel::Tab::ModelCalls
                        }) =>
                {
                    return KeyAction::SelectAgentPanelRequest(if k.code == KeyCode::Char('n') {
                        1
                    } else {
                        -1
                    });
                }
                // ↑ / ↓ scroll the content one row at a time (Shift+↑/↓
                // pages, above). The input box is not receiving keys.
                KeyCode::Up if plain => return KeyAction::ScrollAgentPanelLines(1),
                KeyCode::Down if plain => return KeyAction::ScrollAgentPanelLines(-1),
                // The input box is not receiving keys: nothing a text field
                // would do (history, cursor, submit, delete) happens here.
                KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Enter
                | KeyCode::Backspace
                | KeyCode::Delete
                    if plain =>
                {
                    return KeyAction::Nothing;
                }
                // Printable keys never land in the input box; say how to
                // get there instead (name taken from the live binding).
                KeyCode::Char(_) if plain => {
                    let note = format!("{} returns to the console to type", focus_key_label(app));
                    set_panel_note(app, note, std::time::Duration::from_secs(2));
                    return KeyAction::Nothing;
                }
                _ => {}
            }
        }
    }
    // ── Fork picker (opens summary modal on Chosen) ─────────────────
    if app.fork_picker.is_some() {
        let m = app.fork_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(payload) => {
                app.fork_picker = None;
                let (path, idx) = payload;
                return KeyAction::ForkChosen(path, idx);
            }
            MenuAction::Cancel => {
                app.fork_picker = None;
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }

    // ── Expanded agents strip + idle: Esc collapses instead of its
    // usual double-tap/cancel behavior (05-03-PLAN.md interfaces: must
    // consume the key so it never also arms the double-Esc timer).
    if app.agents_strip_expanded
        && app.bindings.matches(crate::keys::ActionId::ToolCancel, k)
        && app.turn_started_at.is_none()
        && app.tool_started_at.is_none()
    {
        return KeyAction::CollapseAgentsStrip;
    }

    // Esc interrupts a streaming turn, or withdraws a pending prompt.
    // During the pending window, let any editor overlay own Esc first.
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.status == Status::Streaming
        && !(app.pending_chat.is_some() && (app.model_picker.is_some() || app.palette.is_some()))
    {
        return KeyAction::CancelTurn;
    }

    // ── Esc while an automatic turn retry is waiting cancels it; the
    // error already shown stays as the turn's outcome.
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.turn_retry.is_some()
        && app.status != Status::Streaming
    {
        cancel_turn_retry(app);
        return KeyAction::Nothing;
    }

    // ── Esc on an empty, idle prompt stops a running /loop (Claude
    // Code's gesture). Consumed, so it does not also arm the fork
    // picker's double-tap.
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.loop_state.is_some()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        return KeyAction::Loop(crate::loops::LoopCmd::Stop);
    }

    // ── Esc on an empty, idle prompt aborts a `/goal` alignment
    // interview: nothing was started, so there is nothing to undo but
    // the questions. (The overlay's own Esc does the same while a
    // question is open.)
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.goal_prep.is_some()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        return KeyAction::CancelGoalPrep;
    }

    // ── Esc double-tap → open fork picker ───────────────────────────
    // Only when the editor is empty, no menu open, not streaming, and
    // the previous Esc was < 500ms ago. First-Esc-on-empty just records
    // the time (no visible effect). Matches PI's `lastEscapeTime`
    // check (see interactive-mode.ts:2644).
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        let now = std::time::Instant::now();
        let is_double = app
            .last_esc_at
            .map(|prev| now.duration_since(prev) < std::time::Duration::from_millis(500))
            .unwrap_or(false);
        if is_double {
            app.last_esc_at = None;
            return KeyAction::OpenForkPicker;
        }
        app.last_esc_at = Some(now);
        return KeyAction::Nothing;
    }

    // ── Shift+Tab cycles thinking level (PI's app.thinking.cycle). ──
    // Fires regardless of streaming state — advancing the setting is
    // safe mid-turn (next turn picks it up), and PI allows the same.
    if app
        .bindings
        .matches(crate::keys::ActionId::ThinkingCycle, k)
    {
        return KeyAction::CycleThinking;
    }
    // ── Model picker (highest priority when open) ───────────────────
    if app.model_picker.is_some() {
        let m = app.model_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(model_id) => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::SwapModel(model_id);
            }
            // Typed an id the catalogue doesn't have — take it at face
            // value. The catalogue always trails new model releases, and
            // being unable to name a model your key can serve is the
            // exact problem this picker had.
            MenuAction::ChosenRaw(typed) => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::SwapModel(ModelChoice::Raw(typed));
            }
            MenuAction::Cancel => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) => return KeyAction::Nothing,
        }
    }
    // ── Palette owns navigation keys when open. ─────────────────────
    if app.palette.is_some() {
        // While a recalled history entry is shown, Up/Down keep walking
        // history. A recalled `/command` opens the palette, which used to
        // take Up/Down from then on, so history stopped at that entry.
        let browsing_history =
            app.input.history_position().is_some() && matches!(k.code, KeyCode::Up | KeyCode::Down);
        let claims_nav = !browsing_history
            && (matches!(
                k.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Esc | KeyCode::Tab
            ) || (k.code == KeyCode::Enter && !k.modifiers.contains(KeyModifiers::SHIFT)));
        if claims_nav {
            let m = app.palette.as_mut().unwrap();
            match m.handle_key(k) {
                MenuAction::Chosen(cmd) => {
                    // Enter submits the text as typed; only Tab fills a
                    // suggestion. `/profile use ` therefore opens the
                    // picker, rather than switching to the first profile.
                    // Split off any inline argument the user typed
                    // after the command, e.g. "/name my-experiment".
                    // dispatch_slash gets to see it so commands like
                    // /name can act immediately without a capture
                    // step (PI parity, see interactive-mode.ts:5701).
                    let full = app.input.as_string();
                    let arg = slash_line(&full)
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim().to_string())
                        .unwrap_or_default();
                    // A goal may span lines; every one of them is the
                    // condition, not just the first.
                    let arg = match (&cmd, full.trim_start().strip_prefix("/goal")) {
                        // Reject rather than silently truncating a pasted migration path.
                        (SlashCmd::Base, _) if full.trim().contains('\n') => "\n".into(),
                        (SlashCmd::Goal, Some(rest)) if full.contains('\n') => {
                            rest.trim().to_string()
                        }
                        _ => arg,
                    };
                    app.palette = None;
                    app.palette_arg_prefix = None;
                    app.input.push_history(&full);
                    app.input.clear();
                    let steer = matches!(cmd, SlashCmd::Skill(_))
                        && app.status == Status::Streaming
                        && !app.chat_withdrawn;
                    return match dispatch_slash(cmd, arg) {
                        KeyAction::StartTurn(text) if steer => KeyAction::SteerTurn(text),
                        other => other,
                    };
                }
                MenuAction::Filled(label) => {
                    // Replace only the incomplete token. A trailing space
                    // lets the next argument's candidates appear immediately.
                    let prefix = app.palette_arg_prefix.as_deref().unwrap_or("");
                    let completed = format!("{prefix}{label} ");
                    app.input.clear();
                    app.input.insert_str(&completed);
                    sync_palette(app);
                    return KeyAction::Nothing;
                }
                MenuAction::Cancel => {
                    app.palette = None;
                    app.input.clear();
                    return KeyAction::Nothing;
                }
                // The palette's filter is driven externally by
                // sync_palette, so it is never a free-text menu and
                // ChosenRaw never fires.
                MenuAction::Nothing | MenuAction::ChosenRaw(_) => {
                    // Enter on a filter that matches nothing means the
                    // user is writing prose, not invoking a command —
                    // "/etc/nginx/nginx.conf is misconfigured" is a
                    // question, not a typo. Send it, matching PI, where
                    // an unmatched `/word` falls through to the LLM as
                    // an ordinary message and there is no
                    // "unknown command" error anywhere
                    // (`agent-session.ts:1122-1129` runs the extension
                    // lookup, then lets unhandled text continue).
                    //
                    // Before slash_line() trimmed for the palette, a
                    // leading space was the only way to send such a
                    // line; that accident is gone, so this is the
                    // replacement — and it also frees the user from
                    // being stuck on "(no matches)" with text they
                    // cannot submit.
                    if k.code == KeyCode::Enter
                        && app.palette.as_ref().is_some_and(|m| m.is_empty())
                    {
                        let text = app.input.as_string();
                        let account_args = app
                            .palette_arg_prefix
                            .take()
                            .filter(|prefix| prefix.starts_with("/account "))
                            .and_then(|_| slash_line(&text).split_once(char::is_whitespace))
                            .map(|(_, rest)| rest.trim().to_owned());
                        app.palette = None;
                        stage_pending_shown(app);
                        app.input.clear();
                        // No completion match doesn't make `/account` prose.
                        return match account_args {
                            Some(arg) => {
                                app.input.push_history(&text);
                                dispatch_slash(SlashCmd::Account, arg)
                            }
                            None => submit_from_editor(app, text),
                        };
                    }
                    return KeyAction::Nothing;
                }
            }
        }
    }

    // ── Ctrl+Q (rebindable): force-insert the oldest Queued prompt.
    // todo-0.19.1 §5. Offered ONLY while a cancellable model request
    // is streaming and something waits in the Queued area — the two
    // halves of "queued state, request cancellable" (an already
    // cancelled or withdrawing turn has nothing left to merge into).
    // Anywhere else the chord is consumed and does nothing at all:
    // no error, no request, not even a stray character in the editor.
    if app
        .bindings
        .matches(crate::keys::ActionId::ForceInsertQueued, k)
    {
        if app.status == Status::Streaming
            && !app.steer_ledger.is_empty()
            && !app.turn_was_cancelled
            && !app.chat_withdrawn
        {
            return KeyAction::ForceInsertQueued;
        }
        return KeyAction::Nothing;
    }

    // Recover an unsent prompt without replacing the current editor text.
    if k.code == KeyCode::Char('r')
        && k.modifiers == KeyModifiers::ALT
        && !app.recovered_chats.is_empty()
        && app.capture == CaptureMode::None
    {
        if app.input.is_empty() {
            if let Some(draft) = app.recovered_chats.pop_back() {
                app.input.restore_draft(&draft);
                sync_palette(app);
            }
        }
        return KeyAction::Nothing;
    }

    // Discard the newest unsent prompt. The twin of Alt+R above, but it
    // claims the chord only when it can act: empty editor, no capture
    // mode, something saved. Anywhere else the key is not intercepted
    // and falls through to the editor's own handling.
    if k.code == KeyCode::Char('d')
        && k.modifiers == KeyModifiers::ALT
        && !app.recovered_chats.is_empty()
        && app.capture == CaptureMode::None
        && app.input.is_empty()
    {
        app.recovered_chats.pop_back();
        app.status_note = Some("discarded unsent prompt".into());
        return KeyAction::Nothing;
    }

    // ── ↑ on the first editor line takes back waiting steers. ────────
    // The messages the user typed while the turn was running that the
    // model has not taken yet (the dock's `Queued` area), oldest first,
    // placed in front of whatever is in the editor. Taking them out of
    // the ledger is the retrieval half of the exclusivity contract:
    // the running turn's take at a model-call boundary now gets `None`
    // for these ids, so a message is either back here or in the model,
    // never both, and it reaches scrollback at most once (when a turn
    // eventually takes it).
    //
    // Only a plain ↑ on the first line: elsewhere in the buffer Up
    // still moves between lines, Shift+Up keeps its own bindings, and
    // with nothing waiting the key falls through to the normal
    // history walk untouched. Modals and capture modes never reach
    // this — they return earlier.
    if k.code == KeyCode::Up
        && k.modifiers.is_empty()
        && app.capture == CaptureMode::None
        && app.input.cursor().0 == 0
        && !app.steer_ledger.is_empty()
    {
        let taken = app.steer_ledger.take_all();
        if !taken.is_empty() {
            app.input.prepend_text(&taken.join("\n"));
            sync_palette(app);
            return KeyAction::Nothing;
        }
    }

    // ── Otherwise route through the text buffer. ────────────────────
    // Enter clears the buffer (chip table included) before the submit
    // is handled: stage the shown form while it still exists.
    if k.code == KeyCode::Enter && !k.modifiers.contains(KeyModifiers::SHIFT) {
        stage_pending_shown(app);
    }
    app.last_edit_key_at = Some(std::time::Instant::now());
    let action = app.input.handle_key_without_submit_history(k);
    let out = match action {
        TbAction::Nothing => KeyAction::Nothing,
        TbAction::SlashChanged(_) => KeyAction::Nothing, // sync below opens palette
        TbAction::Cancel => {
            if app.palette.is_some() {
                app.palette = None;
                app.input.clear();
                KeyAction::Nothing
            } else if app.status == Status::Streaming {
                KeyAction::CancelTurn
            } else {
                KeyAction::RequestQuit
            }
        }
        TbAction::Exit => KeyAction::RequestQuit,
        TbAction::Submit(text) => {
            let mode = std::mem::replace(&mut app.capture, CaptureMode::None);
            match mode {
                CaptureMode::CustomSummary => {
                    app.input.push_history(&text);
                    let t = text.trim().to_string();
                    if t.is_empty() {
                        KeyAction::SummaryChosen(SummaryChoice::DefaultSummary)
                    } else {
                        KeyAction::RunCustomSummary(t)
                    }
                }
                CaptureMode::None => submit_from_editor(app, text),
            }
        }
    };
    sync_palette(app);
    out
}

#[cfg(test)]
mod command_paging_tests {
    use super::*;
    use crate::mode::agent_panel::Focus;
    use crate::mode::tui::tests::{mkapp, seed_input};

    /// todo-0.19.1 #2: a terminal that speaks the kitty keyboard protocol
    /// reports Command+↑/↓ as crossterm `SUPER`. Under Panel focus it pages
    /// the agent panel exactly like Shift+↑/↓; under Console focus nothing
    /// is claimed (the input keeps its keys); plain ↑/↓ still scroll one
    /// row under Panel focus.
    #[test]
    fn super_arrows_page_the_panel_and_console_focus_is_never_hijacked() {
        let sup = |code| KeyEvent::new(code, KeyModifiers::SUPER);
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = mkapp();
        app.agent_panel_id = Some("a1".into());
        app.agent_focus = Focus::Panel;
        assert!(matches!(
            interpret_key(&mut app, sup(KeyCode::Up)),
            KeyAction::ScrollAgentPanel(1)
        ));
        assert!(matches!(
            interpret_key(&mut app, sup(KeyCode::Down)),
            KeyAction::ScrollAgentPanel(-1)
        ));
        // The portable alternative keeps working.
        assert!(matches!(
            interpret_key(&mut app, shift(KeyCode::Up)),
            KeyAction::ScrollAgentPanel(1)
        ));
        // Plain arrows scroll one row at a time, not page.
        assert!(matches!(
            interpret_key(&mut app, plain(KeyCode::Up)),
            KeyAction::ScrollAgentPanelLines(1)
        ));

        // Console focus: the keys belong to the input again.
        app.agent_focus = Focus::Console;
        for k in [
            sup(KeyCode::Up),
            sup(KeyCode::Down),
            shift(KeyCode::Up),
            shift(KeyCode::Down),
        ] {
            let got = interpret_key(&mut app, k);
            assert!(
                !matches!(got, KeyAction::ScrollAgentPanel(_)),
                "Console focus must not scroll the panel on {k:?}: {got:?}"
            );
        }
    }

    /// todo-0.19.1 #2: `d` toggles the Timeline detail only while the
    /// panel has the keyboard; under Console focus it is typed as usual.
    #[test]
    fn d_toggles_panel_detail_only_under_panel_focus() {
        let d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
        let mut app = mkapp();
        app.agent_panel_id = Some("a1".into());
        app.agent_focus = Focus::Panel;
        assert!(matches!(
            interpret_key(&mut app, d),
            KeyAction::ToggleAgentPanelDetail
        ));
        assert_eq!(app.input.as_string(), "");

        app.agent_focus = Focus::Console;
        let got = interpret_key(&mut app, d);
        assert!(
            !matches!(got, KeyAction::ToggleAgentPanelDetail),
            "Console focus keeps `d`: {got:?}"
        );
        assert_eq!(app.input.as_string(), "d");
    }

    /// Alt+D discards the newest unsent prompt when the editor is empty;
    /// with text in the editor the key is not intercepted at all and
    /// falls through to the buffer (nothing is dropped).
    #[test]
    fn alt_d_discards_the_newest_unsent_prompt_only_from_an_empty_editor() {
        let alt_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);

        // Empty editor: newest (back of the deque) is dropped first.
        let mut app = mkapp();
        app.recovered_chats.push_back("older".into());
        app.recovered_chats.push_back("newest".into());
        assert!(matches!(interpret_key(&mut app, alt_d), KeyAction::Nothing));
        assert_eq!(app.recovered_chats.len(), 1);
        assert_eq!(
            app.recovered_chats.back().map(String::as_str),
            Some("older")
        );
        assert_eq!(app.input.as_string(), "");
        interpret_key(&mut app, alt_d);
        assert!(app.recovered_chats.is_empty());
        // All dropped: the hint has nothing to show and the key is inert.
        assert!(matches!(interpret_key(&mut app, alt_d), KeyAction::Nothing));

        // Nothing saved: not intercepted — the editor keeps handling it.
        let mut app = mkapp();
        let _ = interpret_key(&mut app, alt_d);
        assert_eq!(
            app.input.as_string(),
            "d",
            "Alt+D with nothing saved is typed as usual"
        );

        // Non-empty editor: not intercepted either, and nothing dropped.
        let mut app = mkapp();
        app.recovered_chats.push_back("keep me".into());
        seed_input(&mut app, "mid-sentence");
        let _ = interpret_key(&mut app, alt_d);
        assert_eq!(app.recovered_chats.len(), 1);
        assert_eq!(app.input.as_string(), "mid-sentenced");
    }

    /// Alt+R keeps working next to Alt+D: restore takes the newest draft
    /// out of the stack into the editor.
    #[test]
    fn alt_r_still_restores_after_alt_d_was_added() {
        let alt_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
        let mut app = mkapp();
        app.recovered_chats.push_back("first".into());
        app.recovered_chats.push_back("second".into());
        assert!(matches!(interpret_key(&mut app, alt_r), KeyAction::Nothing));
        assert_eq!(app.input.as_string(), "second");
        assert_eq!(app.recovered_chats.len(), 1);
    }
}
