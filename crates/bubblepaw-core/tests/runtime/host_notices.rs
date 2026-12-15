use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextPreparation, Harness, HarnessConfig, Message, MessageOrigin,
    ModelRequest, ModelResponse, Provider, Reminder, Role, RunOptions, Store, StreamCallback, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolRegistry, ToolResult, is_typed_user,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

struct Notices {
    name: &'static str,
    pending: Mutex<HashMap<String, Vec<String>>>,
}
impl Notices {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            pending: Mutex::new(HashMap::new()),
        }
    }
    fn queue(&self, session: &str, text: &str) {
        self.pending
            .lock()
            .unwrap()
            .entry(session.into())
            .or_default()
            .push(text.into());
    }
}
#[async_trait]
impl Tool for Notices {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: "scripted notice source".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }
    }
    fn take_reminders(&self, session: &str) -> Vec<Reminder> {
        let texts = self
            .pending
            .lock()
            .unwrap()
            .remove(session)
            .unwrap_or_default();
        if texts.is_empty() {
            Vec::new()
        } else {
            vec![Reminder::new(
                format!("host_tool:{}", self.name),
                texts.join("\n"),
            )]
        }
    }
    async fn invoke(&self, context: ToolContext, _: Value) -> Result<ToolResult> {
        self.queue(
            &context.session_id,
            "process:active exited exitCode=0 stdout=8 stderr=0",
        );
        Ok(ToolResult::text("tool finished"))
    }
}

struct Recording {
    store: Store,
    call_on_prompt: &'static str,
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for Recording {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let saved = self.store.messages(&request.session_id)?;
        for notice in request
            .messages
            .iter()
            .filter(|m| m.text().starts_with("<harness kind=\""))
        {
            assert_eq!(saved.iter().filter(|m| m.id == notice.id).count(), 1);
            assert_eq!(notice.role, Role::User);
            assert_eq!(notice.origin, Some(MessageOrigin::Generated));
            assert!(!is_typed_user(notice));
        }
        let call_tool = !self.call_on_prompt.is_empty()
            && request
                .messages
                .iter()
                .rev()
                .any(|m| m.role == Role::User && m.text() == self.call_on_prompt)
            && request
                .messages
                .last()
                .is_some_and(|m| m.role == Role::User);
        self.requests.lock().unwrap().push(request);
        Ok(ModelResponse {
            text: "done".into(),
            tool_calls: if call_tool {
                vec![ToolCall {
                    id: "notice-call".into(),
                    name: "model_notice".into(),
                    arguments: json!({}),
                }]
            } else {
                vec![]
            },
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn notices_batch_dedup_and_preserve_tool_call_result_adjacency() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("notices")?.id;
    let model = Arc::new(Notices::new("model_notice"));
    let host = Arc::new(Notices::new("host_notice"));
    model.queue(&session, "process:first exited");
    host.queue(&session, "process:second exited");
    host.queue("other-session", "must stay in its own session");
    let mut registry = ToolRegistry::new();
    registry.register(model.clone())?;
    registry.register_host(host.clone())?;
    let provider = Arc::new(Recording {
        store: store.clone(),
        call_on_prompt: "use tool",
        requests: Mutex::new(vec![]),
    });
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        registry,
        HarnessConfig::default(),
    );

    let before = store.storage_stats()?.chat_transaction_count;
    assert_eq!(
        harness
            .prompt(&session, "first", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(store.storage_stats()?.chat_transaction_count - before, 3);
    assert_eq!(
        store.messages(&session)?[1].text(),
        "<harness kind=\"host_tool:model_notice\">process:first exited</harness>\n<harness kind=\"host_tool:host_notice\">process:second exited</harness>"
    );
    assert_eq!(host.take_reminders("other-session").len(), 1);

    // Idle queues do not wake the model or redeliver old notices.
    host.queue(&session, "process:idle exited");
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    harness
        .prompt(&session, "use tool", RunOptions::default())
        .await?;
    let requests = provider.requests.lock().unwrap();
    let tail = &requests[2].messages;
    assert_eq!(tail[tail.len() - 3].tool_calls[0].id, "notice-call");
    assert_eq!(tail[tail.len() - 2].role, Role::Tool);
    assert_eq!(
        tail[tail.len() - 1].text(),
        "<harness kind=\"host_tool:model_notice\">process:active exited exitCode=0 stdout=8 stderr=0</harness>"
    );
    Ok(())
}

struct StripHistory;
impl ContextPreparation for StripHistory {
    fn project_history(&self, _: &[Message]) -> Result<Vec<Message>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn generated_input_and_notices_survive_context_strip_and_respect_size_guard() -> Result<()> {
    let max_request_bytes = 4096;
    let store = Store::in_memory()?;
    let session = store.create_session("context")?.id;
    let tool = Arc::new(Notices::new("host_notice"));
    let mut registry = ToolRegistry::new();
    registry.register_host(tool.clone())?;
    let provider = Arc::new(Recording {
        store: store.clone(),
        call_on_prompt: "",
        requests: Mutex::new(vec![]),
    });
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        registry,
        HarnessConfig {
            context: Arc::new(StripHistory),
            max_request_bytes,
            ..Default::default()
        },
    );
    let generated = "[host notice]\nChild fixture completed.";
    let run = harness
        .prompt(
            &session,
            generated,
            RunOptions {
                origin: MessageOrigin::Generated,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(run.status, "completed");
    assert_eq!(provider.requests.lock().unwrap()[0].messages.len(), 1);
    assert_eq!(
        provider.requests.lock().unwrap()[0].messages[0].origin,
        Some(MessageOrigin::Generated)
    );

    // Typed lookalike still stripped; host reminder still delivered if within budget.
    tool.queue(&session, "process:kept exited");
    harness
        .prompt(&session, generated, RunOptions::default())
        .await?;
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests[1].messages.len(), 1);
        assert_eq!(
            requests[1].messages[0].text(),
            "<harness kind=\"host_tool:host_notice\">process:kept exited</harness>"
        );
    }

    tool.queue(&session, &"oversized".repeat(1024));
    let failed = harness
        .prompt(&session, "second", RunOptions::default())
        .await?;
    assert_eq!(failed.status, "failed");
    assert!(failed.error.unwrap().contains(&format!(
        "Prepared request exceeds configured {max_request_bytes} byte limit"
    )));
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    Ok(())
}
