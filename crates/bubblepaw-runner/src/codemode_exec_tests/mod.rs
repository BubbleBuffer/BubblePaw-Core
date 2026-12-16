use super::{CodeMode, View, view::WaitKind};
use crate::{
    artifacts::ArtifactStore,
    config::ExecConfig,
    provider::{ScriptedProvider, ScriptedStep},
    tools::{ProcessTools, WorkspaceTools},
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    EventKind, Harness, HarnessConfig, Role, RunOptions, Store, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

mod support;
use support::{Fixture, IDLE, controlled_poll_command, sleep_command, timed_command};

#[test]
fn wait_kind_and_steer_backgrounding_rules() {
    for input in [
        json!({"command":"x"}),
        json!({"command":"x","yieldMs":25}),
        json!({"command":"x","background":false}),
    ] {
        assert_eq!(WaitKind::for_call("exec", &input), WaitKind::SyncExec);
    }
    for input in [
        json!({"command":"x","background":true}),
        json!({"command":"x","yieldMs":0}),
    ] {
        assert_eq!(WaitKind::for_call("exec", &input), WaitKind::None);
    }
    assert_eq!(
        WaitKind::for_call("wait", &json!({"ms":100})),
        WaitKind::Time
    );
    assert_eq!(
        WaitKind::for_call("wait", &json!({"handle":"agent:x"})),
        WaitKind::Operation
    );
    assert_eq!(
        WaitKind::for_call("poll", &json!({"handle":"process:x"})),
        WaitKind::None
    );
    for yield_ms in [json!(0), json!(-1), json!("100"), Value::Null] {
        assert_eq!(
            WaitKind::for_call("poll", &json!({"handle":"process:x", "yieldMs":yield_ms})),
            WaitKind::None
        );
    }
    for yield_ms in [1, 200, 30_000, 1_200_000] {
        assert_eq!(
            WaitKind::for_call("poll", &json!({"handle":"process:x", "yieldMs":yield_ms})),
            WaitKind::Operation
        );
    }

    let view = || View {
        execution_id: Some("cell".into()),
        waiting: 1,
        sync_exec_waiting: 1,
        ..Default::default()
    };
    let mut exec_only = view();
    assert!(!exec_only.background_on_steer() && !exec_only.background);
    // A host-completed ordinary operation remains pending until its JS callback
    // resolves its promise, preserving the existing wait contract.
    let mut callback_pending = View {
        waiting: 2,
        ..view()
    };
    assert!(callback_pending.background_on_steer());
    callback_pending.waiting -= 1;
    assert!(callback_pending.background);
    assert!(!callback_pending.background_on_steer());
    let mut callback_consumed = view();
    assert!(!callback_consumed.background_on_steer());
    let mut queued_mixed = view();
    WaitKind::Time.enqueue(&mut queued_mixed);
    assert!(queued_mixed.background_on_steer());
    let mut queued_nonexec = View {
        execution_id: Some("cell".into()),
        ..Default::default()
    };
    WaitKind::Time.enqueue(&mut queued_nonexec);
    assert!(
        !queued_nonexec.background_on_steer(),
        "pure non-exec enrollment timing stays unchanged"
    );
    queued_nonexec.waiting = 1;
    assert!(queued_nonexec.background_on_steer());
}

struct StalledHost;
#[async_trait]
impl Tool for StalledHost {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "stall".into(),
            description: "Test ordinary host call.".into(),
            input_schema: json!({"type":"object","additionalProperties":false}),
            read_only: true,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        tokio::time::sleep(support::IDLE * 8).await;
        Ok(ToolResult::text("{}"))
    }
}

#[tokio::test]
async fn sync_exec_and_yielding_poll_outlast_idle_deadline_and_respect_cancel() {
    let f_sync = Fixture::new(format!(
        concat!(
            "const a=await tools.exec({}); ",
            "const p=await tools.exec({}); ",
            "const b=await wait({{handle:p.handle}}); ",
            "return {{a,b}};",
        ),
        json!({"command": timed_command(IDLE * 7, "", "long-exec")}),
        json!({"command": sleep_command(7), "yieldMs": 1}),
    ));
    let sync_res = f_sync.result().await;
    assert!(!sync_res.is_error, "{}", sync_res.text());
    let sync_val: Value =
        serde_json::from_str(sync_res.text().split("\n[---]\n").next().unwrap()).unwrap();
    assert!(
        sync_val["a"]["status"] == "exited"
            && sync_val["a"]["exitCode"] == 0
            && sync_val["a"]["stdout"] == "long-exec"
            && sync_val["b"]["status"] == "exited"
            && sync_val["b"]["exitCode"] == 0
    );
    f_sync.shutdown().await;

    let fixture = Fixture::new(format!(
        "state.marker='preserved'; const p=await tools.exec({start}); \
         const before=Date.now(); const first=await tools.poll({{handle:p.handle,yieldMs:{yield_ms}}}); \
         const elapsed=Date.now()-before; await wait({{handle:p.handle,timeoutMs:60000}}); \
         const final=await tools.poll({{handle:p.handle,cursor:{{stdout:0,stderr:0}}}}); \
         return {{marker:state.marker,firstStatus:first.status,elapsed,final}};",
        start = json!({"command":controlled_poll_command(),"yieldMs":1}),
        yield_ms = (IDLE * 7).as_millis()
    ));
    let mut events = fixture.harness.subscribe();
    let release = async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let EventKind::ToolStarted { call } = events.recv().await.unwrap().kind
                    && call.name == "wait"
                {
                    std::fs::write(fixture._root.path().join("release.txt"), "release").unwrap();
                    break;
                }
            }
        })
        .await
        .expect("yielding poll failed before reaching the completion wait");
    };
    let (result, ()) = tokio::join!(fixture.result(), release);
    assert!(!result.is_error, "{}", result.text());
    let result: Value =
        serde_json::from_str(result.text().split("\n[---]\n").next().unwrap()).unwrap();
    let elapsed = u128::from(result["elapsed"].as_u64().unwrap());
    assert!(
        result["marker"] == "preserved"
            && result["firstStatus"] == "running"
            && elapsed >= (IDLE * 3).as_millis()
            && result["final"]["status"] == "exited"
            && result["final"]["exitCode"] == 0
            && result["final"]["stdout"] == "readypoll-finished"
    );
    let environment = &fixture.mode.status(&fixture.session)["environments"][0];
    assert!(
        environment["generation"] == 1
            && fixture.processes.jobs(&fixture.session).unwrap()["jobs"]
                .as_array()
                .unwrap()
                .len()
                == 1
    );
    fixture.shutdown().await;

    for background in [false, true] {
        let fixture = Fixture::new(format!(
            "state.marker='waiting'; const p=await tools.exec({start}); \
             return await tools.poll({{handle:p.handle,yieldMs:1200000}});",
            start = json!({"command":controlled_poll_command(),"yieldMs":1})
        ));
        let mut events = fixture.harness.subscribe();
        fixture
            .harness
            .start(&fixture.session, "execute", RunOptions::default())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let EventKind::ToolStarted { call } = events.recv().await.unwrap().kind
                    && call.name == "poll"
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.mode.status(&fixture.session)["environments"][0]["status"] != "waiting" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the cell never reached waiting");
        assert_eq!(
            fixture.mode.status(&fixture.session)["environments"][0]["generation"],
            1
        );
        if background {
            assert_eq!(fixture.mode.background_waits(&fixture.session), 1);
            let run = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.harness.wait_for_idle(&fixture.session),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                run.status == "completed"
                    && fixture.mode.status(&fixture.session)["environments"][0]["status"]
                        == "background"
                    && fixture.processes.jobs(&fixture.session).unwrap()["jobs"][0]["status"]
                        == "running"
            );
        }
        assert!(fixture.harness.cancel(&fixture.session));
        if !background {
            let run = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.harness.wait_for_idle(&fixture.session),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(run.status, "cancelled");
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = fixture.mode.status(&fixture.session);
                let jobs = fixture.processes.jobs(&fixture.session).unwrap();
                if snapshot["environments"][0]["status"] == "idle"
                    && jobs["jobs"][0]["status"] == "cancelled"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("waiting cell/process did not cancel");
        fixture.shutdown().await;
    }

    let command = timed_command(Duration::from_secs(30), "ready", "");
    let bg = Fixture::with_config(
        format!("await tools.exec({})", json!({"command":command})),
        ExecConfig {
            sync_timeout_secs: 1,
            ..Default::default()
        },
    );
    let result = bg.result().await;
    assert!(!result.is_error, "{}", result.text());
    let result: Value =
        serde_json::from_str(result.text().split("\n[---]\n").next().unwrap()).unwrap();
    assert!(
        result["status"] == "backgrounded"
            && result["reason"] == "sync_timeout"
            && "ready".starts_with(result["stdout"].as_str().unwrap())
            && result["handle"].as_str().unwrap().starts_with("process:")
    );
    let jobs = bg.processes.jobs(&bg.session).unwrap();
    assert!(
        jobs["jobs"][0]["handle"] == result["handle"]
            && jobs["jobs"][0]["status"] == "running"
            && jobs["jobs"][0]["backgrounded"] == true
    );
    let mut registry = ToolRegistry::new();
    bg.processes
        .register(&mut registry, bg.harness.store())
        .unwrap();
    let poll = registry.get("poll").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let polled = poll
                .invoke(
                    ToolContext {
                        session_id: bg.session.clone(),
                        run_id: "readiness".into(),
                        invocation_id: "readiness-poll".into(),
                        cancellation: bubblepaw_core::CancellationToken::new(),
                        extensions: Default::default(),
                    },
                    json!({"handle":result["handle"],"cursor":{"stdout":0,"stderr":0}}),
                )
                .await
                .unwrap();
            assert!(!polled.is_error, "{}", polled.body());
            let polled: Value = serde_json::from_str(&polled.body()).unwrap();
            assert_eq!(polled["status"], "running");
            let stdout = polled["stdout"].as_str().unwrap();
            assert!("ready".starts_with(stdout), "{polled}");
            if stdout == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("backgrounded exec did not publish readiness output");
    bg.shutdown().await;
}

#[tokio::test]
async fn ordinary_host_call_hits_shortened_idle_deadline() {
    let fixture = Fixture::new("await tools.stall({})".into());
    let result = fixture.result().await;
    assert!(result.is_error, "{}", result.text());
    assert!(
        result.text().contains("Non-wait") && result.text().contains("deadline exceeded"),
        "{}",
        result.text()
    );
    fixture.shutdown().await;
}
