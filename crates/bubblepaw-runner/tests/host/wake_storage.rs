#![cfg(unix)]
//! Bound canonical writes while an exec spool and a wake response stream grow.
use crate::common::{test_ctx, wait_until};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, Store,
    StreamCallback, StreamEvent, ToolRegistry,
};
use bubblepaw_runner::{
    config::ExecConfig,
    tools::{ProcessTools, WorkspaceTools},
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

struct Fragments;
#[async_trait]
impl Provider for Fragments {
    async fn generate(
        &self,
        _: ModelRequest,
        on_text: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        for _ in 0..1000 {
            on_text(StreamEvent::TextDelta("stream "));
        }
        Ok(ModelResponse {
            text: "stream ".repeat(1000),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn completion_wake_keeps_exec_output_and_stream_fragments_out_of_sqlite() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path().join("data"))?;
    let parent = store.create_session("storage fixture")?;
    let processes = Arc::new(ProcessTools::with_config(
        WorkspaceTools::new(dir.path())?,
        ExecConfig::default(),
        dir.path().join("data"),
    )?);
    processes.set_store(store.clone());
    let mut tools = ToolRegistry::new();
    processes.register(&mut tools, &store)?;
    let exec = tools.get("exec").unwrap();
    let harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(Fragments),
        tools,
        HarnessConfig::default(),
    ));
    let wake = processes.wake_coordinator();
    wake.configure(true, Duration::from_millis(20));
    let (_reg, _drv) = (wake.register_harness(harness.clone()), wake.start_driver());

    let before = store.storage_stats()?;
    exec.invoke(
        test_ctx(&parent.id),
        json!({"command":"head -c 2097152 /dev/zero", "background":true}),
    )
    .await?;
    wait_until(Duration::from_secs(5), || {
        store
            .runs(&parent.id)
            .unwrap()
            .last()
            .is_some_and(|r| r.status == "completed")
    })
    .await;

    let after = store.storage_stats()?;
    assert!(
        after.message_count - before.message_count == 2
            && after.transaction_count - before.transaction_count <= 8
            && after.wal_bytes.saturating_sub(before.wal_bytes) < 512 * 1024
            && after.database_bytes < 512 * 1024
    );
    let msgs = store.messages(&parent.id)?;
    assert!(
        msgs[0].text().contains("stdout 2097152 bytes") && msgs[1].text() == "stream ".repeat(1000)
    );
    processes.shutdown().await;
    harness.shutdown(Duration::from_secs(2)).await?;
    Ok(())
}
