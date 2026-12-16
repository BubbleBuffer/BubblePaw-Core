use crate::test_support::{FakeTool, ScriptProvider, answer, call, calls_reply, simple_harness};
use crate::*;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

/// Reopening a data directory whose store handle is still alive returns that
/// same live store, shutdown flag included. A finished run's task can outlive
/// `wait_for_idle` by a moment, so the first phase gets its own runtime:
/// dropping it ends every task, and with them every store handle, before the
/// reopen.
#[test]
fn pending_tool_shutdown_marks_unknown_and_followup_survives_reopen() -> Result<()> {
    struct PendingTool(Arc<Notify>);
    #[async_trait]
    impl Tool for PendingTool {
        fn definition(&self) -> ToolDefinition {
            FakeTool::new("native", false).definition()
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let first = tokio::runtime::Runtime::new()?;
    let session_id = first.block_on(async {
        let store = Store::open(&path)?;
        let s3 = store.create_session("tool stop")?;
        let pe = Arc::new(Notify::new());
        let mut t3 = ToolRegistry::new();
        t3.register(Arc::new(PendingTool(pe.clone())))?;
        let agent3 = simple_harness(
            store.clone(),
            ScriptProvider::new(vec![calls_reply(vec![call("p", "native", json!({}))])]),
            t3,
        );
        agent3.start(&s3.id, "begin", RunOptions::default())?;
        pe.notified().await;
        agent3.followup(&s3.id, "later")?;
        agent3.shutdown(Duration::from_secs(1)).await?;
        assert_eq!(agent3.wait_for_idle(&s3.id).await?.status, "cancelled");
        assert!(
            store.messages(&s3.id)?[2]
                .text()
                .contains("outcome unknown")
        );
        Ok::<_, anyhow::Error>(s3.id)
    })?;
    drop(first);
    tokio::runtime::Runtime::new()?.block_on(async {
        let reopened = Store::open(&path)?;
        let prov = ScriptProvider::new(vec![answer("resumed")]);
        let res = simple_harness(reopened, prov.clone(), ToolRegistry::new())
            .resume(&session_id, RunOptions::default())
            .await?;
        assert_eq!(res.status, "completed");
        let reqs = prov.requests();
        assert_eq!(reqs[0].messages[3].text(), "later");
        assert!(reqs[0].messages[4].text().contains("tools_reloaded"));
        Ok(())
    })
}
