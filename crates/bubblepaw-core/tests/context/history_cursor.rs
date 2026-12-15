//! The harness computes the history cursor centrally, after context preparation.
use crate::support::{CounterTool, call, calls_reply, reply};
use anyhow::Result;
use bubblepaw_core::{
    ContextPreparation, Harness, HarnessConfig, HistoryCursor, Message, ModelRequest, Role,
    RunOptions, Store, ToolRegistry,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Full,
    SummarizeTail,
    ReplaceFirst,
}
struct Strategy(Mutex<Mode>, Mutex<Option<Message>>);
impl ContextPreparation for Strategy {
    fn project_history(&self, history: &[Message]) -> Result<Vec<Message>> {
        let mode = *self.0.lock().unwrap();
        let summary = || {
            self.1
                .lock()
                .unwrap()
                .get_or_insert_with(|| Message {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id: history[0].session_id.clone(),
                    role: Role::User,
                    origin: None,
                    content: bubblepaw_core::text_blocks("summary"),
                    tool_calls: vec![],
                    tool_call_id: None,
                    provider_state: None,
                    is_error: false,
                    created_at: "2026-10-08T00:00:00Z".into(),
                    ..Default::default()
                })
                .clone()
        };
        Ok(match mode {
            Mode::Full => history.to_vec(),
            Mode::SummarizeTail => vec![
                history[0].clone(),
                summary(),
                history.last().unwrap().clone(),
            ],
            Mode::ReplaceFirst => {
                let mut messages = history.to_vec();
                messages[0] = summary();
                messages
            }
        })
    }
}

#[tokio::test]
async fn cursor_tracks_appends_and_rewrites_after_preparation() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("cursor")?.id;
    let provider = crate::support::ScriptProvider::new([
        calls_reply(vec![call("c1", "noop", json!({}))]),
        reply("answer"),
        reply("answer"),
        reply("answer"),
        reply("answer"),
        reply("answer"),
    ]);
    let strategy = Arc::new(Strategy(Mutex::new(Mode::Full), Mutex::new(None)));
    let mut tools = ToolRegistry::new();
    tools.register(CounterTool::new("noop", true))?;
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        tools,
        HarnessConfig {
            context: strategy.clone(),
            ..HarnessConfig::default()
        },
    );
    let cursors = |provider: &crate::support::ScriptProvider| -> Vec<(String, HistoryCursor)> {
        provider
            .requests()
            .into_iter()
            .map(|r| (r.session_id, r.history))
            .collect()
    };

    harness
        .prompt(&session, "use a tool", RunOptions::default())
        .await?;
    let steps = cursors(&provider);
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].0, session);
    assert!(!steps[0].1.epoch.is_empty() && steps[0].1.rewritten_from.is_none());
    assert_eq!(steps[1].1, steps[0].1);
    let epoch = steps[0].1.epoch.clone();

    harness
        .prompt(&session, "plain", RunOptions::default())
        .await?;
    assert_eq!(cursors(&provider)[2].1.epoch, epoch);

    *strategy.0.lock().unwrap() = Mode::SummarizeTail;
    harness
        .prompt(&session, "after summary", RunOptions::default())
        .await?;
    let rewritten = cursors(&provider)[3].1.clone();
    let summary_id = strategy.1.lock().unwrap().as_ref().unwrap().id.clone();
    assert_ne!(rewritten.epoch, epoch);
    assert_eq!(
        rewritten.rewritten_from.as_deref(),
        Some(summary_id.as_str())
    );

    *strategy.0.lock().unwrap() = Mode::ReplaceFirst;
    harness
        .prompt(&session, "first replaced", RunOptions::default())
        .await?;
    let front = cursors(&provider)[4].1.clone();
    assert_ne!(front.epoch, rewritten.epoch);
    assert_eq!(front.rewritten_from, None);

    let other = Harness::new(
        store,
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    other
        .prompt(&session, "restart", RunOptions::default())
        .await?;
    let restarted = cursors(&provider)[5].1.clone();
    assert_ne!(restarted.epoch, front.epoch);
    assert_eq!(restarted.rewritten_from, None);
    Ok(())
}
