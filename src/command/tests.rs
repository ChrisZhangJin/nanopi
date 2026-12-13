use super::*;

/// Enough of a handler to build a `PluginCommand` without any wasm.
/// That these tests run in the DEFAULT build is itself the point:
/// it proves the vocabulary carries no feature-gated types.
struct FakeHandler(CommandAction);

impl CommandHandler for FakeHandler {
    fn run(&self, _name: &str, _args: &str) -> Result<CommandAction, String> {
        Ok(self.0.clone())
    }
}

fn cmd(plugin: &str, name: &str) -> PluginCommand {
    PluginCommand {
        spec: CommandSpec {
            name: name.into(),
            description: format!("{name} from {plugin}"),
        },
        plugin_name: Arc::from(plugin),
        handler: Arc::new(FakeHandler(CommandAction::Print("ok".into()))),
    }
}

fn names(r: &CommandLoadResult) -> Vec<&str> {
    r.commands.iter().map(|c| c.spec.name.as_str()).collect()
}

#[test]
fn a_unique_name_registers() {
    let r = resolve_commands(vec![cmd("a", "todo"), cmd("b", "deploy")]);
    assert_eq!(names(&r), vec!["todo", "deploy"]);
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
}

/// The rule that differs from PI: two claimants means NEITHER wins.
/// Picking one would make `/todo` run whichever plugin happened to
/// load first, which is not something a user can reason about.
#[test]
fn two_plugins_claiming_one_name_both_lose() {
    let r = resolve_commands(vec![
        cmd("alpha", "todo"),
        cmd("beta", "todo"),
        cmd("alpha", "other"),
    ]);
    assert_eq!(
        names(&r),
        vec!["other"],
        "the colliding name must vanish, the sibling must survive"
    );
    assert_eq!(
        r.diagnostics.len(),
        1,
        "one diagnostic, not one per claimant"
    );
    let d = &r.diagnostics[0];
    assert_eq!(d.level, DiagnosticLevel::Collision);
    assert!(
        d.message.contains("alpha") && d.message.contains("beta"),
        "{}",
        d.message
    );
    assert_eq!(d.plugins, vec!["alpha".to_string(), "beta".to_string()]);
}

#[test]
fn three_way_collision_reports_once_and_names_all() {
    let r = resolve_commands(vec![cmd("a", "x"), cmd("b", "x"), cmd("c", "x")]);
    assert!(names(&r).is_empty());
    assert_eq!(r.diagnostics.len(), 1);
    for p in ["a", "b", "c"] {
        assert!(
            r.diagnostics[0].message.contains(p),
            "{}",
            r.diagnostics[0].message
        );
    }
}

/// A plugin must not be able to shadow `/compact` — that is how a
/// plugin would quietly take over an existing workflow.
#[test]
fn a_builtin_name_is_refused() {
    let r = resolve_commands(vec![cmd("a", "compact"), cmd("a", "mine")]);
    assert_eq!(names(&r), vec!["mine"], "siblings are unaffected");
    assert_eq!(r.diagnostics.len(), 1);
    assert_eq!(r.diagnostics[0].level, DiagnosticLevel::Collision);
    assert!(r.diagnostics[0].message.contains("built-in"));
}

#[test]
fn every_reserved_name_is_actually_reserved() {
    for n in RESERVED_COMMAND_NAMES {
        let r = resolve_commands(vec![cmd("a", n)]);
        assert!(names(&r).is_empty(), "{n} should have been refused");
    }
}

#[test]
fn unusable_names_are_refused_with_a_reason() {
    let long = "x".repeat(65);
    for bad in ["", "my cmd", "my\tcmd", "skill:foo", "a/b", long.as_str()] {
        let r = resolve_commands(vec![cmd("a", bad)]);
        assert!(names(&r).is_empty(), "{bad:?} should have been refused");
        assert_eq!(r.diagnostics.len(), 1, "{bad:?}");
        assert_eq!(r.diagnostics[0].level, DiagnosticLevel::Warning);
    }
    // …and a name at the limit is fine.
    let ok = "x".repeat(64);
    assert_eq!(resolve_commands(vec![cmd("a", &ok)]).commands.len(), 1);
}

/// An invalid name must not be able to knock out a valid one it
/// happens to match — validation has to run before the tally.
#[test]
fn an_invalid_duplicate_does_not_take_down_a_valid_name() {
    let r = resolve_commands(vec![cmd("a", "todo"), cmd("b", "todo x")]);
    assert_eq!(
        names(&r),
        vec!["todo"],
        "\"todo x\" is unusable, so \"todo\" is not actually contested"
    );
}

#[test]
fn handlers_survive_resolution() {
    let mut c = cmd("a", "todo");
    c.handler = Arc::new(FakeHandler(CommandAction::SendUserMessage("hi".into())));
    let r = resolve_commands(vec![c]);
    assert_eq!(
        r.commands[0].handler.run("todo", "").unwrap(),
        CommandAction::SendUserMessage("hi".into())
    );
}
