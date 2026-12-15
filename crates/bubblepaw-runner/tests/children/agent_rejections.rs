//! SCRIPTED dispatch regressions: rejected spawns must not become unknown effects.
use crate::common::{BridgeTool, call_resp, has_tool_after, last_user, text_resp};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, Role,
    RunOptions, Store, StreamCallback, ToolRegistry,
};
use bubblepaw_runner::{agents::AgentTools, config::Agents};
use serde_json::{Value, json};
use std::sync::Arc;

struct RejectionProvider;
#[async_trait]
impl Provider for RejectionProvider {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let (idx, user) = last_user(&req).unwrap();
        if user == "block" {
            cancel.cancelled().await;
            anyhow::bail!("scripted cancellation");
        }
        if !has_tool_after(&req, idx) {
            return Ok(call_resp(
                "bridge",
                json!({"target":"agent","input":serde_json::from_str::<Value>(&user)?}),
            ));
        }
        Ok(text_resp("done"))
    }
}

#[tokio::test]
async fn rejected_spawns_do_not_leave_unknown_effects() -> Result<()> {
    let cases = [
        (
            json!({"task":"too much", "context":"x".repeat(64 * 1024)}),
            false,
        ),
        (
            json!({"task":"unknown profile", "profile":"missing"}),
            false,
        ),
        (json!({"task":"third child"}), true),
    ];
    for (input, fill_slots) in cases {
        let store = Store::in_memory()?;
        let parent = store.create_session("rejection regression")?;
        let provider = Arc::new(RejectionProvider);
        let child = Harness::new(
            store.clone(),
            provider.clone(),
            ToolRegistry::new(),
            HarnessConfig::default(),
        );
        let lim = Agents {
            max_active_per_parent: Some(2),
            ..Default::default()
        };
        let agents = Arc::new(AgentTools::new(store.clone(), child, None).with_limits(lim));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(BridgeTool))?;
        agents.register(&mut tools)?;
        let harness = Harness::new(store.clone(), provider, tools, HarnessConfig::default());
        if fill_slots {
            for _ in 0..2 {
                harness
                    .prompt(
                        &parent.id,
                        json!({"task":"block"}).to_string(),
                        RunOptions::default(),
                    )
                    .await?;
            }
        }
        let run = harness
            .prompt(&parent.id, input.to_string(), RunOptions::default())
            .await?;
        assert_eq!(run.status, "completed");
        let rejected = store
            .messages(&parent.id)?
            .into_iter()
            .rev()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        assert!(rejected.is_error, "{}", rejected.text());
        agents.shutdown().await?;
        assert!(store.pending_effects(&parent.id)?.is_empty());
    }
    Ok(())
}
