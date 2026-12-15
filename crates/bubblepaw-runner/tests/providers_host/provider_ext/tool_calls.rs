use super::*;
use bubblepaw_core::EventKind;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountedEcho(Arc<AtomicUsize>);
#[async_trait]
impl Tool for CountedEcho {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: "echo".into(),
            description: "counted".into(),
            input_schema: json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false}),
            read_only: false,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("should never execute"))
    }
}

#[tokio::test]
async fn extension_invalid_tool_arguments_are_metered_and_durably_rejected_without_effects()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("rejected.db"))?;
    let sid = store.create_session("rejected")?.id;
    let inv = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountedEcho(inv.clone())))?;
    let cfg = HarnessConfig {
        model: "direct-model".into(),
        ..Default::default()
    };
    let h = Harness::new(store.clone(), Arc::new(fake()), tools, cfg);
    let run = h
        .prompt(&sid, "bad-call schema", RunOptions::default())
        .await?;
    assert_eq!(
        (run.status.as_str(), inv.load(Ordering::SeqCst)),
        ("completed", 0)
    );
    assert!(store.pending_effects(&sid)?.is_empty());
    let db = rusqlite::Connection::open(store.chat_path(&sid)?.unwrap())?;
    let effects: i64 = db.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?;
    assert_eq!(effects, 0);
    let usage = run.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (10, 4));
    let rows = store.request_usage()?;
    let mut billed = bubblepaw_core::Usage::default();
    for row in &rows {
        billed.add(&row.usage);
    }
    assert_eq!((rows.len(), billed), (2, usage));
    let msgs = store.messages(&sid)?;
    let tc = &msgs
        .iter()
        .find(|m| !m.tool_calls.is_empty())
        .unwrap()
        .tool_calls[0];
    let rej = msgs.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(
        tc.id == "bad-extension-call"
            && rej.tool_call_id.as_deref() == Some("bad-extension-call")
            && rej.is_error
    );
    let evs = h.events_after(0, Some(&sid), 100)?;
    assert_eq!(evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolStarted { call } if call.id == "bad-extension-call")).count(), 1);
    assert_eq!(evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolFinished { call_id, result, .. } if call_id == "bad-extension-call" && result.is_error)).count(), 1);
    Ok(())
}
