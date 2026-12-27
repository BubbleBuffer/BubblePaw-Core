use crate::support::{ScriptProvider, reply};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Harness, HarnessConfig, Message, MessageOrigin, ModelResponse, Role, RunOptions, Store, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn calls(name: &str, count: usize) -> ModelResponse {
    ModelResponse {
        tool_calls: (0..count)
            .map(|i| ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.into(),
                arguments: json!({"index": i}),
            })
            .collect(),
        ..Default::default()
    }
}

fn budget_notices(messages: &[Message]) -> Vec<&Message> {
    messages
        .iter()
        .filter(|message| {
            message.role == Role::User
                && message.origin == Some(MessageOrigin::Generated)
                && message.text().contains("<harness kind=\"tool_budget:")
        })
        .collect()
}

#[derive(Default)]
struct Counter(AtomicUsize);
#[async_trait]
impl Tool for Counter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "count".into(),
            description: "count invocations".into(),
            input_schema: json!({"type":"object"}),
            read_only: false,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::text(json!({"ok": true}).to_string()))
    }
}

fn harness(provider: Arc<ScriptProvider>, tools: ToolRegistry) -> Result<(Harness, Store, String)> {
    let store = Store::in_memory()?;
    let session = store.create_session("run controls")?.id;
    Ok((
        Harness::new(store.clone(), provider, tools, HarnessConfig::default()),
        store,
        session,
    ))
}

#[tokio::test]
async fn three_consecutive_malformed_tool_replies_fail_the_run() -> Result<()> {
    let counter = Arc::new(Counter::default());
    let mut tools = ToolRegistry::new();
    tools.register(counter.clone())?;
    let mut mixed = calls("count", 1);
    mixed.tool_calls.extend(calls("cont", 1).tool_calls);
    let mut non_object = calls("count", 1);
    non_object.tool_calls[0].arguments = json!([]);
    let mut invalid_json = calls("count", 2);
    let long = "é".repeat(5000);
    invalid_json.tool_calls[0].arguments =
        json!(format!("{{\n\"old\":\"{long}let s = \"hi\";{long}\"}}"));
    invalid_json.tool_calls[1].arguments = json!(format!("{{\"old\":\"{long}let s"));
    let provider = ScriptProvider::new([
        calls("cont", 1),
        calls("cont", 1),
        mixed,
        non_object,
        invalid_json,
        calls("cont", 1),
        reply("should not be requested"),
    ]);
    let (harness, store, session) = harness(provider.clone(), tools)?;
    let run = harness
        .prompt(&session, "work", RunOptions::default())
        .await?;
    assert_eq!(run.status, "failed", "{:?}", run.error);
    assert!(run.error.as_deref().unwrap().contains("Three consecutive"));
    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    assert_eq!(provider.requests().len(), 6);
    let errors: Vec<_> = store
        .messages(&session)?
        .into_iter()
        .filter(|m| m.is_error)
        .collect();
    assert_eq!(errors.len(), 7);
    assert!(errors[3].text().contains("expected a JSON object"));
    let invalid = errors[4].text();
    assert!(
        invalid.contains("not valid JSON (expected `,` or `}` at line 2")
            && invalid.contains("éélet s = \"<HERE>hi\";éé")
            && invalid.contains("10024 characters")
            && invalid.chars().count() < 500,
        "{invalid}"
    );
    let cut = errors[5].text();
    assert!(
        cut.contains("cut off")
            && cut.contains("5013 characters")
            && cut.contains("éélet s`")
            && !cut.contains("not valid JSON")
            && cut.chars().count() < 500,
        "{cut}"
    );
    assert!(errors[6].text().contains("Closest available tools: count"));
    Ok(())
}

#[tokio::test]
async fn batch_excess_is_denied_and_exhaustion_gets_final_request_at_round_limit() -> Result<()> {
    let counter = Arc::new(Counter::default());
    let mut tools = ToolRegistry::new();
    tools.register(counter.clone())?;
    let provider = ScriptProvider::new([calls("count", 4), reply("finished")]);
    let (harness, store, session) = harness(provider.clone(), tools)?;
    let run = harness
        .prompt(
            &session,
            "work",
            RunOptions {
                max_tool_calls: Some(2),
                max_rounds: Some(1),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(counter.0.load(Ordering::Relaxed), 2);
    let requests = provider.requests();
    assert_eq!(requests[0].system_prompt, requests[1].system_prompt);
    assert!(
        budget_notices(&requests[0].messages)[0]
            .text()
            .contains("You have 2 tool calls")
    );
    assert!(requests[1].disabled_tools.is_empty());
    let results: Vec<_> = store
        .messages(&session)?
        .into_iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(results.len(), 4);
    assert!(results[0].text().ends_with("1 tool calls left"));
    assert!(results[1].text().ends_with("0 tool calls left"));
    assert!(
        results[2..]
            .iter()
            .all(|m| m.is_error && m.text().contains("not executed"))
    );
    Ok(())
}

#[tokio::test]
async fn zero_budget_and_per_run_budgets_preserve_prefix() -> Result<()> {
    let counter = Arc::new(Counter::default());
    let mut tools = ToolRegistry::new();
    tools.register(counter.clone())?;
    let provider = ScriptProvider::new([
        calls("count", 1),
        reply("finished"),
        calls("count", 1),
        reply("first"),
        calls("count", 3),
        reply("third"),
    ]);
    let (harness, store, session) = harness(provider.clone(), tools)?;
    assert_eq!(
        harness
            .prompt(
                &session,
                "zero",
                RunOptions {
                    max_tool_calls: Some(0),
                    ..Default::default()
                }
            )
            .await?
            .status,
        "completed"
    );
    assert_eq!(
        harness
            .prompt(
                &session,
                "one",
                RunOptions {
                    max_tool_calls: Some(1),
                    ..Default::default()
                }
            )
            .await?
            .status,
        "completed"
    );
    assert_eq!(
        harness
            .prompt(&session, "unbounded", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(counter.0.load(Ordering::Relaxed), 4);
    let requests = provider.requests();
    assert!(!requests[0].tools.is_empty() && requests[1].tools.is_empty());
    assert!(requests[1].disabled_tools.iter().any(|t| t.name == "count"));
    assert!(
        requests[2..]
            .iter()
            .all(|r| r.system_prompt == requests[0].system_prompt)
    );
    // zero budget: the start notice; budget 1: start and exhaustion notices; unlimited: none.
    assert_eq!(budget_notices(&store.messages(&session)?).len(), 3);
    Ok(())
}
