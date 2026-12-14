//! Shared session control: one slash command, one behaviour, on stdio and web.
use anyhow::Result;
use bubblepaw_runner::session_control::SlashCommand;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The real `bubblepaw stdio` binary, driven over JSON-RPC lines.
struct StdioHost {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: BufReader<tokio::process::ChildStdout>,
    next: u64,
}

impl StdioHost {
    fn start(workspace: &Path, data: &Path) -> Self {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
            .args(["--provider", "demo", "--no-auto-summarize", "--workspace"])
            .arg(workspace)
            .args([
                "--set",
                &format!("storage.data_dir={}", data.display()),
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 1,
        }
    }

    /// The whole response, with either `result` or `error`.
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        );
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.input.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let mut line = String::new();
                assert!(
                    self.output.read_line(&mut line).await.unwrap() > 0,
                    "host closed stdout"
                );
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["id"] == id {
                    return value;
                }
            }
        })
        .await
        .unwrap()
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    async fn stop(mut self) {
        self.ok("shutdown", json!({})).await;
        drop(self.input);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[test]
fn slash_commands_parse_only_whole_commands() {
    assert_eq!(
        SlashCommand::parse("/rename Ship it"),
        Some(SlashCommand::Rename("Ship it"))
    );
    assert_eq!(
        SlashCommand::parse("/rewind msg-7"),
        Some(SlashCommand::Rewind("msg-7"))
    );
    assert_eq!(
        SlashCommand::parse("/compact"),
        Some(SlashCommand::Compact(None))
    );
    assert_eq!(
        SlashCommand::parse("/compact keep the plan"),
        Some(SlashCommand::Compact(Some("keep the plan")))
    );
    assert_eq!(
        SlashCommand::parse("/reload"),
        Some(SlashCommand::Reload(None))
    );
    assert_eq!(
        SlashCommand::parse("/reload work"),
        Some(SlashCommand::Reload(Some("work")))
    );
    assert_eq!(SlashCommand::parse("/renamed title"), None);
    assert_eq!(SlashCommand::parse("/reload a b"), None);
    assert_eq!(SlashCommand::parse("please /compact"), None);
    assert!(!SlashCommand::Reload(None).needs_session());
    assert!(SlashCommand::Compact(None).needs_session());
}

#[tokio::test]
async fn session_bound_to_another_workspace_is_refused_over_stdio() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (served, bound) = (root.path().join("served"), root.path().join("bound"));
    let data = root.path().join("data");
    std::fs::create_dir(&served)?;
    std::fs::create_dir(&bound)?;

    // Bind the session to `bound` through the shared data dir, then serve `served`.
    let mut owner = StdioHost::start(&bound, &data);
    let session = owner.ok("session.open", json!({"title":"bound"})).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    owner.stop().await;

    let mut host = StdioHost::start(&served, &data);
    for (method, params) in [
        (
            "run.start",
            json!({"session_id":session,"text":"/rename Stolen"}),
        ),
        ("run.cancel", json!({"session_id":session})),
    ] {
        let response = host.call(method, params).await;
        assert!(response.get("error").is_some(), "{method}: {response}");
        assert!(
            response.to_string().contains("another workspace"),
            "{method}: {response}"
        );
    }
    host.stop().await;
    Ok(())
}
