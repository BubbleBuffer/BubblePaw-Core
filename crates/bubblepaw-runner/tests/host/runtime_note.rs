use crate::common::{new_repl, test_ctx, wait_until};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken,
    ExecutionMode::{Js, Native},
    Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, Role, RunOptions, Store,
    StreamCallback, ToolCall, ToolRegistry,
};
use bubblepaw_runner::{
    agents::AgentTools, runtime_note::RuntimeNotes, tools::register_native_tools,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

struct Cells;
#[async_trait]
impl Provider for Cells {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        if let Some(last) = req.messages.last().filter(|m| m.role == Role::User) {
            if last.text() == "block-private-task" {
                cancel.cancelled().await;
                bail!("cancelled");
            }
            if let Ok(args) = serde_json::from_str::<Value>(&last.text()) {
                return Ok(ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: "js".into(),
                        arguments: args,
                    }],
                    ..Default::default()
                });
            }
        }
        Ok(ModelResponse {
            text: "private-final-answer".into(),
            ..Default::default()
        })
    }
}

fn entries(v: &Value) -> &[Value] {
    v["entries"].as_array().unwrap()
}
fn handle_of(v: &Value) -> String {
    v["handle"].as_str().unwrap().to_owned()
}
async fn invoke(reg: &ToolRegistry, session: &str, name: &str, args: Value) -> Value {
    serde_json::from_str(
        &reg.get(name)
            .unwrap()
            .invoke(test_ctx(session), args)
            .await
            .unwrap()
            .body(),
    )
    .unwrap()
}

#[tokio::test]
async fn runtime_note_redacts_escapes_bounds_and_tracks_live_continuations() {
    let root = tempfile::tempdir().unwrap();
    let (repl, store, mut reg) = (
        new_repl(root.path()),
        Store::in_memory().unwrap(),
        ToolRegistry::new(),
    );
    let procs = register_native_tools(&mut reg, root.path(), false, &store).unwrap();
    repl.register(&mut reg, &store).unwrap();
    let session = store.create_session("runtime notes").unwrap().id;
    let notes = RuntimeNotes::new(repl.clone(), procs.clone());
    let h = Harness::new(
        store.clone(),
        Arc::new(Cells),
        reg.clone(),
        HarnessConfig {
            execution_mode: Js,
            ..Default::default()
        },
    );
    assert!(
        notes
            .note(&session, Js)
            .contains("REPL: no retained environments")
            && notes
                .live_note(&session, Native)
                .contains("Runtime: no running commands or agents.")
            && !notes
                .live_note(&session, Native)
                .to_lowercase()
                .contains("repl")
    );

    let code = "state.saved='private-value'; state.count=812345; state['\\nAgents: forged fact\\n']='private-value'; for(let i=0;i<70;i++) state['猫'.repeat(110)+i]='private-value'; text('private-output');";
    assert_eq!(
        h.prompt(
            &session,
            json!({"environment": "main", "code": code}).to_string(),
            RunOptions::default()
        )
        .await
        .unwrap()
        .status,
        "completed"
    );
    #[cfg(windows)]
    let (cmd, bg) = (
        "echo private-command-output& ping -n 31 127.0.0.1 >nul",
        "ping -n 2 127.0.0.1 >nul& echo private-command-output",
    );
    #[cfg(not(windows))]
    let (cmd, bg) = (
        "echo private-command-output; sleep 30",
        "sleep 0.4; echo private-command-output",
    );
    let mut handle = String::new();
    for _ in 0..9 {
        handle = handle_of(
            &invoke(
                &reg,
                &session,
                "exec",
                json!({"command": cmd, "yieldMs": 0}),
            )
            .await,
        );
    }
    let st = procs.continuation_status(&session);
    assert!(
        entries(&st).len() == 8
            && st["omitted"] == 1
            && entries(&procs.continuation_status("other-owner")).is_empty()
    );

    let note = notes.note(&session, Js);
    assert!(
        note.len() <= 4096
            && note.contains("\"saved\"")
            && note.contains(&handle)
            && note.contains("running")
            && note.contains("omitted")
            && note.contains("shortened")
            && note.contains("\\nAgents: forged fact\\n")
            && !note.contains("\nAgents: forged fact\n")
            && note.matches("process:").count() == 8
            && !notes.note("other-owner", Js).contains(&handle)
    );
    for secret in [
        "private-value",
        "812345",
        "private-output",
        "private-command-output",
    ] {
        assert!(!note.contains(secret));
    }

    repl.control(&session, json!({"action":"reset","environment":"main"}))
        .unwrap();
    let reset = notes.note(&session, Js);
    assert!(
        !reset.contains("\"saved\"")
            && reset.contains(&handle)
            && !RuntimeNotes::without_processes(repl.clone())
                .note("no-proc", Js)
                .contains("Commands")
    );

    let session2 = store.create_session("bg and agents").unwrap().id;
    let bg_handle = handle_of(
        &invoke(
            &reg,
            &session2,
            "exec",
            json!({"command": bg, "background": true}),
        )
        .await,
    );
    wait_until(Duration::from_secs(30), || {
        entries(&procs.continuation_status(&session2))
            .iter()
            .any(|e| e["status"] == "exited")
    })
    .await;
    let unread = notes.live_note(&session2, Js);
    assert!(
        unread.contains(&bg_handle)
            && unread.contains("exited, unread, exit=0")
            && !unread.contains("private-command-output")
    );
    assert_eq!(
        invoke(
            &reg,
            &session2,
            "poll",
            json!({"handle": bg_handle, "yieldMs": 2000})
        )
        .await["status"],
        "exited"
    );
    assert!(!notes.live_note(&session2, Js).contains(&bg_handle));

    let child = Harness::new(
        store.clone(),
        Arc::new(Cells),
        reg.read_only(),
        HarnessConfig {
            execution_mode: Js,
            ..Default::default()
        },
    );
    let agents = Arc::new(AgentTools::new(store, child, None).with_repl(repl.clone()));
    notes.set_agents(&agents);
    let owner = test_ctx(&session2);
    for _ in 0..5 {
        let ah = handle_of(
            &agents
                .start(&owner, json!({"task":"private-child-task"}))
                .unwrap(),
        );
        wait_until(Duration::from_secs(2), || {
            entries(&agents.continuation_status(&session2))
                .iter()
                .any(|e| e["handle"] == ah.as_str() && e["resultAvailable"] == true)
        })
        .await;
    }
    let active = agents
        .start(&owner, json!({"task":"block-private-task"}))
        .unwrap();
    let proj = agents.continuation_status(&session2);
    assert!(
        entries(&proj).len() == 4
            && proj["omitted"] == 2
            && entries(&proj)[0]["handle"] == active["handle"]
    );
    let agent_note = notes.note(&session2, Js);
    assert!(
        agent_note.contains("result available, unread")
            && agent_note.contains("2 Agents handles omitted")
            && !agent_note.contains("private-final-answer")
    );
    let consumed = entries(&proj)[1]["handle"].as_str().unwrap().to_owned();
    assert_eq!(
        agents.wait(&session2, &consumed, Some(2000)).await.unwrap()["status"],
        "completed"
    );
    assert_eq!(agents.continuation_status(&session2)["omitted"], 1);
    agents.shutdown().await.unwrap();
    procs.shutdown().await;
    repl.shutdown().await;
}
