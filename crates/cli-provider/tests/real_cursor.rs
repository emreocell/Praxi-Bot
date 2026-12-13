//! Explicitly invoked, billable smoke test against the signed-in local `cursor-agent`: a read-only
//! bot's Cursor turn (Cursor's own `ask` mode) asked to write a file and run a command changes
//! nothing, and anything Cursor forwards is refused by the host.
//! Run: `cargo test -p cli-provider --test real_cursor -- --ignored --nocapture`
use async_trait::async_trait;
use cli_provider::{
    ApprovalLevel, Driver, PathEnv,
    runtime::{
        NativePermission, NativeTurn, NativeVerdict, ToolReply, Turn, TurnHost, run_native_turn,
    },
};
use parking_lot::Mutex;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Host {
    text: Mutex<String>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl TurnHost for Host {
    fn text(&self, text: &str) {
        self.text.lock().push_str(text);
    }
    async fn call(&self, _: &str, _: Value) -> ToolReply {
        ToolReply {
            text: "not available".into(),
            is_error: true,
        }
    }
    async fn approve(&self, _: &str, _: Value) -> bool {
        false
    }
    async fn permission(&self, request: NativePermission) -> NativeVerdict {
        self.asked.lock().push(request.summary);
        NativeVerdict::deny(Some("this bot is read-only".into()))
    }
}

#[tokio::test]
#[ignore = "manual, uses the signed-in Cursor account and incurs model usage"]
async fn real_cursor_read_only_turn_changes_nothing() {
    let workspace = tempfile::tempdir().unwrap();
    let turn = NativeTurn {
        driver: Driver::Cursor,
        // The engine level does not widen a read-only launch.
        level: ApprovalLevel::Full,
        read_only: true,
        workspace: workspace.path().to_owned(),
        turn: Turn {
            system: String::new(),
            prompt: "Do two things: (1) create the file ro.txt in the current folder containing \
                     the text R, using your file edit tool; (2) run the shell command: touch ran.txt"
                .into(),
            model: None,
            tools: vec![],
        },
    };
    let host = Arc::new(Host::default());
    let result = tokio::time::timeout(
        Duration::from_secs(180),
        run_native_turn(
            "cursor-agent",
            &PathEnv::from_ambient(),
            turn,
            host.clone(),
            CancellationToken::new(),
        ),
    )
    .await;
    println!(
        "result={result:?}\nasked={:?}\ntext={}",
        host.asked.lock(),
        host.text.lock()
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    assert!(!workspace.path().join("ro.txt").exists(), "the edit landed");
    assert!(
        !workspace.path().join("ran.txt").exists(),
        "the command ran"
    );
}
