//! `details` (for interfaces, never sent to a model) and `terminate` (ends the run) on tool results.
use crate::support::{ScriptProvider, calls_reply, reply};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Harness, HarnessConfig, Role, RunOptions, Store, Tool, ToolCall, ToolContext, ToolDefinition,
    ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::sync::Arc;

struct Probe(&'static str);
#[async_trait]
impl Tool for Probe {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.0.into(),
            description: "probe".into(),
            input_schema: json!({"type":"object"}),
            read_only: false,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        let result = ToolResult::text("shown to the model");
        Ok(match self.0 {
            "report" => result.with_details(json!({"rows":3})),
            "finish" => result.with_details(json!({"done":true})).with_terminate(),
            _ => result,
        })
    }
}

fn tool_call(name: &str) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.into(),
        arguments: json!({}),
    }
}

#[tokio::test]
async fn details_stay_off_model_and_terminate_stops_after_batch() -> Result<()> {
    let provider = ScriptProvider::new([
        calls_reply(vec![tool_call("report")]),
        calls_reply(vec![tool_call("finish"), tool_call("ping")]),
        reply("unreachable"),
    ]);
    let mut registry = ToolRegistry::new();
    for name in ["report", "finish", "ping"] {
        registry.register(Arc::new(Probe(name)))?;
    }
    let store = Store::in_memory()?;
    let session = store.create_session("details")?.id;
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        registry,
        HarnessConfig::default(),
    );
    let run = harness
        .prompt(&session, "work", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .all(|m| m.details.is_none() && m.text() == "shown to the model")
    );
    let results: Vec<_> = store
        .messages(&session)?
        .into_iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(
        serde_json::to_value(&results[0])?["details"],
        json!({"rows":3})
    );
    Ok(())
}
