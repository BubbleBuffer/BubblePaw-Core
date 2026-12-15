//! Shared policy and effect boundaries across native composition routes.
use crate::test_support::{
    FakeTool, RecordedObservations, ScriptProvider, answer, call, calls_reply, simple_harness,
};
use crate::*;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct HostBridge;
#[async_trait]
impl Tool for HostBridge {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Approval::None,
            name: "compose".into(),
            description: "bridge".into(),
            input_schema: json!({"type":"object","properties":{"target":{"type":"string"},"input":{"type":"object"}},"required":["target","input"]}),
            read_only: true,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        unreachable!()
    }
    async fn invoke_with_dispatcher(
        &self,
        ctx: ToolContext,
        input: Value,
        d: ToolDispatcher,
    ) -> Result<ToolResult> {
        assert!(d.definitions().iter().all(|t| t.name != "compose"));
        d.invoke(
            ctx,
            input["target"].as_str().unwrap(),
            input["input"].clone(),
        )
        .await
    }
}

#[tokio::test]
async fn host_policy_allowlist_read_only_and_restrictions_block_disallowed_calls() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("archive.sqlite"))?;
    let s1 = store.create_session("allowlist")?;
    let native = FakeTool::new("native", false);
    let guarded = Arc::new(FakeTool {
        name: "guarded".into(),
        description: "guarded".into(),
        read_only: true,
        approval: Approval::None,
        schema: json!({"type":"object","properties":{"count":{"type":"integer","minimum":1}},"required":["count"],"additionalProperties":false}),
        output: "nested read".into(),
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let mut tools = ToolRegistry::new();
    tools.register_host(native.clone())?;
    tools.register_host(guarded.clone())?;
    tools.register(Arc::new(HostBridge))?;

    let records = Arc::new(RecordedObservations::default());
    let provider = ScriptProvider::new(vec![
        calls_reply(vec![call("rejected-native", "native", json!({}))]),
        calls_reply(vec![call(
            "accepted-compose",
            "compose",
            json!({"target":"guarded","input":{"count":1}}),
        )]),
        answer("corrected"),
    ]);
    let agent = Harness::new(
        store.clone(),
        provider.clone(),
        tools.clone(),
        HarnessConfig {
            execution_mode: ExecutionMode::Native,
            observation: Some(Observation {
                sink: records.clone(),
                mode: ObservationMode::Metadata,
                max_payload_bytes: 1024,
            }),
            ..Default::default()
        },
    );
    let run = tokio::time::timeout(
        Duration::from_secs(10),
        agent.prompt(
            &s1.id,
            "start",
            RunOptions {
                tool_names: Some(vec!["compose".into(), "guarded".into()]),
                ..Default::default()
            },
        ),
    )
    .await??;
    assert_eq!(
        (run.status.as_str(), native.count(), guarded.count()),
        ("completed", 0, 1)
    );
    let conn = rusqlite::Connection::open(store.chat_path(&s1.id)?.unwrap())?;
    let rejected_effects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM effects WHERE call_id='rejected-native'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(rejected_effects, 0);
    let total_effects: i64 = conn.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?;
    assert_eq!(total_effects, 1);
    assert!(
        records
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.scope.call_id.as_deref() == Some("rejected-native"))
            .all(|r| r.scope.invocation_id.is_none())
    );

    for read_only in [false, true] {
        let m = Store::in_memory()?;
        let s = m.create_session("restricted")?;
        let nat = FakeTool::new("native", false);
        let grd = Arc::new(FakeTool {
            calls: Arc::new(AtomicUsize::new(0)),
            ..(*guarded).clone_ro()
        });
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(HostBridge))?;
        reg.register_host(nat.clone())?;
        reg.register_host(grd.clone())?;
        let reg = if read_only {
            reg.read_only()
        } else {
            reg.restricted_capabilities(&["guarded".into()])
        };
        let prov = ScriptProvider::new(vec![
            calls_reply(vec![call(
                "dn",
                "compose",
                json!({"target":"native","input":{}}),
            )]),
            calls_reply(vec![call(
                "ar",
                "compose",
                json!({"target":"guarded","input":{"count":1}}),
            )]),
            calls_reply(vec![call("ad", "guarded", json!({"count":1}))]),
            calls_reply(vec![call(
                "aw",
                "call_tool",
                json!({"name":"guarded","arguments":{"count":1}}),
            )]),
            answer("done"),
        ]);
        let h = simple_harness(m.clone(), prov, reg);
        let r = h
            .prompt(
                &s.id,
                "start",
                RunOptions {
                    tool_names: Some(vec!["compose".into(), "guarded".into()]),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            (r.status.as_str(), nat.count(), grd.count()),
            ("completed", 0, 3)
        );
        let msgs = m.messages(&s.id)?;
        let denied = msgs
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("dn"))
            .unwrap();
        assert!(denied.is_error && denied.text() == "Unknown tool: native");
    }
    Ok(())
}

trait CloneRo {
    fn clone_ro(&self) -> FakeTool;
}
impl CloneRo for FakeTool {
    fn clone_ro(&self) -> FakeTool {
        FakeTool {
            name: self.name.clone(),
            description: self.description.clone(),
            read_only: self.read_only,
            approval: self.approval,
            schema: self.schema.clone(),
            output: self.output.clone(),
            calls: Arc::default(),
        }
    }
}
