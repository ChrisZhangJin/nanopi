use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TurnClass {
    Immediate,
    Deferred,
    NeedsIdle,
    Prompt,
}

pub(super) fn turn_busy(app: &App, turn_task_live: bool) -> bool {
    app.status == Status::Streaming || turn_task_live || compacting(app)
}

pub(super) fn classify(action: &KeyAction) -> TurnClass {
    use KeyAction::*;
    match action {
        StartTurn(_) | NoticeTurn(_) | ChatTurn { .. } | SteerTurn(_) => TurnClass::Prompt,
        SwapModel(_)
        | CycleThinking
        | SetOrchestrator(_)
        | ApplyName(_)
        | Reload
        | Effort(EffortCmd::Set(_))
        | Personality(PersonalityCmd::Set(_)) => TurnClass::Deferred,
        Profile(ProfileCmd::Use(Some(_))) => TurnClass::Deferred,
        NewSession | ResumeSession(_) | ApplyImport(_) | ApplyExport(_) | OpenForkPicker
        | ForkChosen(..) => TurnClass::NeedsIdle,
        Nothing
        | RunPluginCommand { .. }
        | PluginCommandFinished { .. }
        | CancelTurn
        | Exit
        | RequestQuit
        | QuitStop(_)
        | QuitKeep(_)
        | ShowBase
        | RequestBaseMove(_)
        | ConfirmBaseMove(_)
        | CancelBaseMove
        | BaseUsage
        | Compact
        | OpenModelPicker
        | Account(_)
        | Stats(_)
        | Backup(_)
        | BackupImport(_)
        | ProfileEditor(_)
        | AccountPanel(_)
        | RefreshModels(_)
        | ExpandLastTool
        | ToggleAgentsStrip
        | ToggleTracePanel
        | ExpandTraceCall
        | CollapseAgentsStrip
        | OpenResumePicker
        | ShowHotkeys
        | ShowTestImage
        | ShowImage(_)
        | ShowSettings
        | ShowKeybindings
        | ShowSkills
        | ShowTools(_)
        | ShowMcp
        | ShowWorkerUsage
        | ShowCurrentName
        | CleanAgents(_)
        | ListSessions
        | CleanSessions(_)
        | SessionsUsage(_)
        | ListAgents
        | Jobs(_)
        | JobsUsage(_)
        | Watch(_)
        | WatchUsage(_)
        | JobsCancelConfirmed(_)
        | JobsCancelDeclined
        | OpenAgentsPicker
        | ContinueAgent { .. }
        | TransferAgent { .. }
        | MergeAgent(_)
        | ResolveAgent(_)
        | StopAgents(_)
        | AgentsUsage(_)
        | ShowOrchestrator
        | OrchestratorUsage(_)
        | Profile(_)
        | ProfileUsage(_)
        | ProfileWizardInput(_)
        | ProfileWizardCancel
        | Goal(_)
        | Loop(_)
        | GoalLoopUsage(_)
        | Background(_)
        | Effort(EffortCmd::Show)
        | Personality(PersonalityCmd::Show)
        | OpenAgentPanel(_)
        | CloseAgentPanel
        | CancelGoalPrep
        | ScrollAgentPanel(_)
        | ScrollAgentPanelLines(_)
        | ScrollAgentPanelTop
        | ScrollAgentPanelBottom
        | SwitchAgentPanelTab
        | CloseAgentPanelLegacy
        | CycleAgentPanel(_)
        | CyclePanelTab(_)
        | ToggleAgentPanelDetail
        | SelectAgentPanelRequest(_)
        | Memory(_)
        | Dream(_)
        | DreamFinished(_)
        | CompactFinished(_)
        | GoalInline { .. }
        | CopyLastReply
        | SummaryChosen(_)
        | RunCustomSummary(_)
        | SummaryFinished(_)
        | CancelPendingFork
        | UnknownCommand { .. }
        | ForceInsertQueued => TurnClass::Immediate,
    }
}

#[cfg(test)]
mod tests;
