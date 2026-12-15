//! `session.list` rows carry the workspace and the sidebar's attention flags.
use super::*;
use anyhow::Result;
use bubblepaw_core::{CancellationToken, EventKind, ToolCall, ToolRegistry};

struct Hold;
#[async_trait::async_trait]
impl bubblepaw_core::Provider for Hold {
    async fn generate(
        &self,
        _request: bubblepaw_core::ModelRequest,
        _text: bubblepaw_core::StreamCallback,
        cancel: CancellationToken,
    ) -> Result<bubblepaw_core::ModelResponse> {
        cancel.cancelled().await;
        anyhow::bail!("cancelled fixture")
    }
}

struct Gate;
#[async_trait::async_trait]
impl bubblepaw_core::Tool for Gate {
    fn definition(&self) -> bubblepaw_core::ToolDefinition {
        bubblepaw_core::ToolDefinition {
            name: "row_gate".into(),
            description: "Fixture requiring an explicit decision".into(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            read_only: false,
            approval: bubblepaw_core::Approval::Confirm,
        }
    }
    async fn invoke(
        &self,
        _context: bubblepaw_core::ToolContext,
        _input: Value,
    ) -> Result<bubblepaw_core::ToolResult> {
        Ok(bubblepaw_core::ToolResult::text("ok"))
    }
}

/// The wire rows of `session.list`, unpaged and paged, which must agree.
async fn rows(ctx: &HostCtx, id: &str) -> Result<Value> {
    let all = dispatch(ctx, Profile::Read, "session.list", json!({})).await?;
    let paged = dispatch(ctx, Profile::Read, "session.list", json!({"limit": 100})).await?;
    let find = |rows: &Value| {
        rows.as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())
    };
    let all = find(&all).expect("row in the unpaged result");
    let paged = find(&paged["sessions"]).expect("row in the paged result");
    assert_eq!(all, paged);
    Ok(all)
}

#[tokio::test]
async fn session_list_rows_report_workspace_running_and_waiting_flags() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let idle = store.create_session_with_workspace("idle", root.path())?;
    let idle_ctx = HostCtx::for_store(store.clone(), root.path());
    let row = rows(&idle_ctx, &idle.id).await?;
    assert_eq!(
        std::fs::canonicalize(row["workspace"].as_str().unwrap())?,
        std::fs::canonicalize(root.path())?
    );
    assert_eq!(
        (&row["needs_you"], &row["waiting_for"], &row["running"]),
        (&json!(false), &Value::Null, &json!(false))
    );
    assert!(row["usage"].is_object(), "existing fields stay: {row}");

    store.update_host_state(&idle.id, "row-fixture", "question", |_| {
        Ok(json!({"id":"question","status":"pending","text":"answer?"}))
    })?;
    let row = rows(&idle_ctx, &idle.id).await?;
    assert_eq!(
        (&row["needs_you"], &row["waiting_for"], &row["running"]),
        (&json!(true), &json!("question"), &json!(false))
    );
    store.update_host_state(&idle.id, "row-fixture", "question", |_| {
        Ok(json!({"id":"question","status":"answered","text":"answer?"}))
    })?;
    assert_eq!(rows(&idle_ctx, &idle.id).await?["needs_you"], false);

    let hold_harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(Hold),
        Default::default(),
        Default::default(),
    ));
    let hold_ctx = HostCtx::new(hold_harness, store.clone(), root.path());
    dispatch(
        &hold_ctx,
        Profile::Edit,
        "run.start",
        json!({"session_id":idle.id,"text":"hold"}),
    )
    .await?;
    let row = rows(&hold_ctx, &idle.id).await?;
    assert_eq!(
        (&row["running"], &row["needs_you"], &row["waiting_for"]),
        (&json!(true), &json!(false), &Value::Null)
    );
    dispatch(
        &hold_ctx,
        Profile::Edit,
        "run.cancel",
        json!({"session_id":idle.id}),
    )
    .await?;
    dispatch(
        &hold_ctx,
        Profile::Read,
        "run.wait",
        json!({"session_id":idle.id}),
    )
    .await?;
    assert_eq!(rows(&hold_ctx, &idle.id).await?["running"], false);

    let gated = store.create_session_with_workspace("approval", root.path())?;
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(Gate))?;
    let provider = crate::provider::ScriptedProvider::with_steps(
        vec![crate::provider::ScriptedStep::Calls {
            calls: vec![ToolCall {
                id: "gate".into(),
                name: "row_gate".into(),
                arguments: json!({}),
            }],
        }],
        "done",
    );
    let gate_harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(provider),
        registry,
        Default::default(),
    ));
    let gate_ctx = HostCtx::new(gate_harness, store.clone(), root.path());
    let mut events = events::subscribe(&gate_ctx, None, Some(&gated.id))?.receiver;
    dispatch(
        &gate_ctx,
        Profile::Edit,
        "run.start",
        json!({"session_id":gated.id,"text":"gate"}),
    )
    .await?;
    let approval = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let EventKind::ApprovalRequested { approval } = events.recv().await?.kind {
                return Ok::<_, anyhow::Error>(approval);
            }
        }
    })
    .await??;
    let row = rows(&gate_ctx, &gated.id).await?;
    assert_eq!(
        (&row["needs_you"], &row["waiting_for"], &row["running"]),
        (&json!(true), &json!("approval"), &json!(true))
    );
    // With a question pending as well, the approval is the one reported.
    store.update_host_state(&gated.id, "row-fixture", "question", |_| {
        Ok(json!({"id":"question","status":"pending","text":"answer?"}))
    })?;
    assert_eq!(rows(&gate_ctx, &gated.id).await?["waiting_for"], "approval");
    store.update_host_state(&gated.id, "row-fixture", "question", |_| {
        Ok(json!({"id":"question","status":"answered","text":"answer?"}))
    })?;
    dispatch(
        &gate_ctx,
        Profile::Edit,
        "approval.decide",
        json!({"approval_id":approval.id,"decision":"deny","reason":"fixture"}),
    )
    .await?;
    dispatch(
        &gate_ctx,
        Profile::Read,
        "run.wait",
        json!({"session_id":gated.id}),
    )
    .await?;
    let row = rows(&gate_ctx, &gated.id).await?;
    assert_eq!(
        (&row["needs_you"], &row["waiting_for"], &row["running"]),
        (&json!(false), &Value::Null, &json!(false))
    );
    Ok(())
}
