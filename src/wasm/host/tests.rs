use super::*;
use crate::command::{CommandAction, CommandHandler, CommandSpec};

/// A bridge that answers commands but has no wasm behind it —
/// the cheapest seam for exercising the command path.
struct CommandBridge(Result<CommandAction, String>);

impl WasmExecuteBridge for CommandBridge {
    fn execute_tool(&self, _name: &str, _args_json: &str) -> Result<ToolOutput, String> {
        Err("not a tool bridge".into())
    }
    fn command_specs(&self) -> Vec<CommandSpec> {
        vec![CommandSpec {
            name: "todo".into(),
            description: "the list".into(),
        }]
    }
    fn execute_command(&self, _name: &str, _args: &str) -> Result<CommandAction, String> {
        self.0.clone()
    }
}

/// Pins the trait's default bodies. A future implementor that
/// forgets the command half must degrade to "no commands", not to
/// a panic or a phantom command.
#[test]
fn the_bridge_defaults_mean_no_commands() {
    assert!(NoopBridge.command_specs().is_empty());
    let err = NoopBridge.execute_command("todo", "").unwrap_err();
    assert!(
        err.contains("todo"),
        "the name belongs in the message: {err}"
    );
}

#[test]
fn the_handler_passes_every_action_through_unchanged() {
    for action in [
        CommandAction::Print("printed".into()),
        CommandAction::SendUserMessage("asked".into()),
        CommandAction::Error("refused".into()),
    ] {
        let h = WasmCommandHandler::new(Arc::new(CommandBridge(Ok(action.clone()))));
        assert_eq!(h.run("todo", "args").unwrap(), action);
    }
}

/// A plugin-side failure stays an `Err`. It must NOT be silently
/// turned into `CommandAction::Error`, because the two mean
/// different things: one is the plugin reporting a user-level
/// problem, the other is the plugin itself misbehaving.
#[test]
fn a_bridge_failure_surfaces_as_err() {
    let h = WasmCommandHandler::new(Arc::new(CommandBridge(Err("trapped".into()))));
    assert_eq!(h.run("todo", "").unwrap_err(), "trapped");
}

/// Smoke: a WasmTool with NoopBridge returns is_error=true
/// instead of panicking when invoked.
#[tokio::test]
async fn noop_bridge_returns_error_result() {
    let tool = WasmTool::new(
        ToolSpec {
            name: "db".into(),
            description: "query".into(),
            parameters: serde_json::json!({"type": "object"}),
        },
        Arc::from("test_plugin"),
        Arc::from("/tmp/test_plugin.wasm"),
        Arc::new(NoopBridge),
    );
    let ctx = ToolContext {
        cwd: std::path::PathBuf::from("/tmp"),
    };
    let out = tool
        .execute(serde_json::json!({"sql": "SELECT 1"}), &ctx)
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("plugin error"));
}

/// `/tools` has to be able to say "this one came from a plugin".
/// The `Tool::source` default is `Builtin`, so forgetting the
/// override here would make every plugin tool claim to ship with
/// nanopi — which is precisely the confusion `/tools` exists to
/// remove.
#[test]
fn a_plugin_tool_reports_its_origin() {
    let tool = WasmTool::new(
        ToolSpec {
            name: "greet".into(),
            description: "say hi".into(),
            parameters: serde_json::json!({"type": "object"}),
        },
        Arc::from("my-plugin"),
        Arc::from("/tmp/my-plugin/my-plugin.component.wasm"),
        Arc::new(NoopBridge),
    );
    assert_eq!(
        tool.source(),
        crate::tool::ToolSource::Plugin {
            name: "my-plugin".into(),
            path: "/tmp/my-plugin/my-plugin.component.wasm".into(),
        }
    );
}

/// A plugin call must not occupy a tokio worker while it runs.
///
/// Pinned to a single-worker runtime on purpose: that is the shape
/// of the hardware nanopi targets, and it is the configuration
/// where calling wasmtime's blocking API inline starves everything
/// else — the TUI ticker, the SSE stream, key handling.
///
/// The call has to go through `tokio::spawn` to reproduce it. A
/// `#[tokio::test]` body runs on the calling thread via `block_on`,
/// not on a worker, so blocking inline there starves nothing and
/// the test would pass either way. The real caller is the spawned
/// turn task, which does sit on a worker.
///
/// The timer task is the detector: queued behind the tool task on
/// the one worker, it can only fire if the tool task yields.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn blocking_plugin_call_does_not_starve_the_runtime() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SleepyBridge;
    impl WasmExecuteBridge for SleepyBridge {
        fn execute_tool(&self, _name: &str, _args: &str) -> Result<ToolOutput, String> {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Ok(ToolOutput {
                content: "done".into(),
                is_error: false,
                metadata: None,
                images: Vec::new(),
            })
        }
    }

    let tool = WasmTool::new(
        ToolSpec {
            name: "slow".into(),
            description: "blocks for a while".into(),
            parameters: serde_json::json!({"type": "object"}),
        },
        Arc::from("sleepy_plugin"),
        Arc::from("/tmp/sleepy_plugin.wasm"),
        Arc::new(SleepyBridge),
    );

    // Occupies the single worker for the duration of the call.
    let call = tokio::spawn(async move {
        let ctx = ToolContext {
            cwd: std::path::PathBuf::from("/tmp"),
        };
        tool.execute(serde_json::json!({}), &ctx).await
    });

    let ticked = Arc::new(AtomicBool::new(false));
    let flag = ticked.clone();
    let ticker = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        flag.store(true, Ordering::SeqCst);
    });

    let out = call.await.unwrap().unwrap();

    // Checked before awaiting the ticker: the question is whether it
    // got to run *while* the plugin was working, not whether it runs
    // eventually.
    assert!(
        ticked.load(Ordering::SeqCst),
        "the timer never fired during the 400ms plugin call — it held the only worker"
    );
    assert!(!out.is_error, "bridge returned Ok, got {:?}", out.content);
    ticker.await.unwrap();
}
