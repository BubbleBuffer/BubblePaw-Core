use crate::common::{js_config, owner_ctx, sid, text_resp, wait_child};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, ModelRequest, ModelResponse, Provider, Role, Store, StreamCallback,
    ToolContext, ToolRegistry,
};
use bubblepaw_runner::{agents::AgentTools, config::Agents};
use serde_json::{Value, json};
use std::sync::Arc;

struct Probe;
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let text = req
            .messages
            .iter()
            .find(|m| m.role == Role::User)
            .unwrap()
            .text()
            .into_owned();
        if text.contains("block") {
            cancel.cancelled().await;
            bail!("cancelled synthetic provider");
        }
        if text.contains("failure") {
            bail!("synthetic provider failure");
        }
        if text.contains("large") {
            return Ok(text_resp("\"\\\n\0é".repeat(30_000)));
        }
        Ok(text_resp(text))
    }
}

struct Fixture {
    store: Store,
    manager: Arc<AgentTools>,
    owner: ToolContext,
}
impl Fixture {
    fn new() -> Self {
        let store = Store::in_memory().unwrap();
        let child = Harness::new(
            store.clone(),
            Arc::new(Probe),
            ToolRegistry::new(),
            js_config(),
        );
        let limits = Agents {
            max_active_per_parent: Some(2),
            max_active_total: Some(4),
            max_retained: Some(4),
            ..Default::default()
        };
        let manager = Arc::new(AgentTools::new(store.clone(), child, None).with_limits(limits));
        let session = store.create_session("parent").unwrap();
        Self {
            store,
            manager,
            owner: owner_ctx(&session.id),
        }
    }
    fn spawn(&self, task: &str) -> Value {
        self.manager
            .start(&self.owner, json!({"task": task}))
            .unwrap()
    }
    async fn wait(&self, v: &Value) -> Value {
        wait_child(&self.manager, &self.owner.session_id, sid(v))
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn validation_truncation_and_token_cancel() {
    let f = Fixture::new();
    for bad in [
        json!({"task": ""}),
        json!({"task": "x", "extra": true}),
        json!({"task": "x", "access": "workspace"}),
        json!({"task": "x", "context": "x".repeat(64*1024)}),
        json!({"task": "x", "max_tool_calls": -1}),
        json!({"task": "x", "timeout": -1}),
        json!({"task": "x", "output_schema": {"name": "bad", "schema": {"type": "object"}}}),
    ] {
        assert!(f.manager.start(&f.owner, bad).is_err());
    }
    let failed = f.wait(&f.spawn("failure")).await;
    assert!(
        failed["status"] == "failed"
            && failed["error"]
                .as_str()
                .unwrap()
                .contains("synthetic provider failure")
    );
    let large = f.wait(&f.spawn("large")).await;
    assert!(large["resultTruncated"] == true && large.to_string().len() <= 60 * 1024);
    let actual_bytes = f
        .store
        .messages(sid(&large))
        .unwrap()
        .last()
        .unwrap()
        .text()
        .len() as u64;
    assert_eq!(large["textBytes"].as_u64().unwrap(), actual_bytes);
    let blocked = f.spawn("block tok");
    f.owner.cancellation.cancel();
    assert!(f.wait(&blocked).await["status"] == "cancelled");
    assert!(
        f.manager
            .start(&f.owner, json!({"task": "cancelled"}))
            .is_err()
    );
    f.manager.shutdown().await.unwrap();
}
