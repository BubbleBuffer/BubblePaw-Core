//! A request that fails or is cancelled after text streamed keeps that text as an incomplete reply.
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContentBlock, Harness, HarnessConfig, IncompleteReason, Message,
    ModelRequest, ModelResponse, Provider, Role, RunOptions, Store, StreamCallback, StreamEvent,
    ToolRegistry,
};
use std::{collections::VecDeque, sync::Arc, sync::Mutex, time::Duration};
use tokio::sync::Notify;

#[derive(Clone)]
enum Ev {
    Text(String),
    Think(&'static str),
    Discard,
}
#[derive(Clone, Copy)]
enum End {
    Fail,
    Hang,
    Reply(&'static str),
}
type Step = (Vec<Ev>, End);

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<ModelRequest>>,
    entered: Arc<Notify>,
}
impl Scripted {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            requests: Mutex::default(),
            entered: Arc::new(Notify::new()),
        })
    }
}
#[async_trait]
impl Provider for Scripted {
    async fn generate(
        &self,
        request: ModelRequest,
        on_event: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        let (events, end) = self.steps.lock().unwrap().pop_front().expect("script");
        for event in events {
            match event {
                Ev::Text(ref text) => on_event(StreamEvent::TextDelta(text)),
                Ev::Think(text) => on_event(StreamEvent::ThinkingDelta(text)),
                Ev::Discard => on_event(StreamEvent::ThinkingDiscarded),
            }
        }
        match end {
            End::Fail => Err(anyhow!("boom")),
            End::Hang => {
                self.entered.notify_one();
                std::future::pending().await
            }
            End::Reply(text) => Ok(ModelResponse {
                text: text.into(),
                ..Default::default()
            }),
        }
    }
}

async fn run(step: Step) -> Result<(String, Option<String>, Vec<Message>)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("chat.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("partial")?;
    let hangs = matches!(step.1, End::Hang);
    let provider = Scripted::new(vec![step]);
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let run = if hangs {
        harness.start(&session.id, "hello", RunOptions::default())?;
        provider.entered.notified().await;
        assert!(harness.cancel(&session.id));
        tokio::time::timeout(Duration::from_secs(5), harness.wait_for_idle(&session.id)).await??
    } else {
        harness
            .prompt(&session.id, "hello", RunOptions::default())
            .await?
    };
    drop(harness);
    drop(store);
    let replies = Store::open(&path)?
        .messages(&session.id)?
        .into_iter()
        .filter(|message| message.role == Role::Assistant)
        .collect();
    Ok((run.status, run.error, replies))
}

#[tokio::test]
async fn text_streamed_before_a_failure_or_cancel_is_kept_as_an_incomplete_reply() -> Result<()> {
    use Ev::{Discard, Text, Think};
    use IncompleteReason::{Cancelled, Error};
    let text = |s: &str| Text(s.into());
    #[rustfmt::skip]
    let cases = vec![
        ("fails after text", vec![text("Hel"), text("lo")], End::Fail, "failed", Some(Error), "Hello", ""),
        ("fails after thinking and text", vec![Think("why "), Think("so"), text("Hi")], End::Fail, "failed", Some(Error), "Hi", "why so"),
        ("abandoned attempt drops thinking", vec![Think("old"), Discard, text("Hi")], End::Fail, "failed", Some(Error), "Hi", ""),
        ("cancelled after text", vec![text("part")], End::Hang, "cancelled", Some(Cancelled), "part", ""),
        ("fails after thinking only", vec![Think("hm")], End::Fail, "failed", None, "", ""),
        ("fails after blank text", vec![text(" \n")], End::Fail, "failed", None, "", ""),
        ("retried then answered", vec![Think("hm"), Discard, text("Done")], End::Reply("Done"), "completed", None, "Done", ""),
    ];
    for (name, events, end, status, reason, expected_text, thinking) in cases {
        let (run_status, error, replies) = run((events, end)).await?;
        assert_eq!(run_status, status, "{name}");
        let expected_error = match status {
            "failed" => Some("boom"),
            "cancelled" => Some("Cancelled during provider request"),
            _ => None,
        };
        assert_eq!(error.as_deref(), expected_error, "{name}");
        match replies.as_slice() {
            [] => assert!(expected_text.is_empty(), "{name}"),
            [reply] => {
                assert_eq!(reply.incomplete, reason, "{name}");
                assert_eq!(reply.text(), expected_text, "{name}");
                assert_eq!(reply.thinking(), thinking, "{name}");
                assert!(reply.tool_calls.is_empty() && reply.provider_state.is_none());
                assert_eq!(
                    matches!(reply.content.first(), Some(ContentBlock::Thinking { .. })),
                    !thinking.is_empty(),
                    "{name}"
                );
            }
            _ => panic!("{name}: {replies:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn incomplete_reply_resume_vs_next_turn_and_oversized_drop() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("resume")?;
    let provider = Scripted::new(vec![
        (vec![Ev::Text("Hello".into())], End::Fail),
        (vec![], End::Reply("again")),
        (vec![], End::Reply("fine")),
    ]);
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    harness
        .prompt(&session.id, "one", RunOptions::default())
        .await?;
    harness.start_resume(&session.id, RunOptions::default())?;
    harness.wait_for_idle(&session.id).await?;
    harness
        .prompt(&session.id, "two", RunOptions::default())
        .await?;
    {
        let requests = provider.requests.lock().unwrap();
        let shape = |r: &ModelRequest| -> Vec<_> {
            r.messages
                .iter()
                .map(|m| (m.role.clone(), m.text().into_owned(), m.incomplete))
                .collect()
        };
        assert_eq!(shape(&requests[1]), shape(&requests[0]));
        assert_eq!(
            shape(&requests[2]),
            vec![
                (Role::User, "one".into(), None),
                (
                    Role::Assistant,
                    "Hello".into(),
                    Some(IncompleteReason::Error)
                ),
                (Role::Assistant, "again".into(), None),
                (Role::User, "two".into(), None),
            ]
        );
    }

    // Oversized partial reply exceeding max_request_bytes is dropped whole.
    let small = Store::in_memory()?;
    let s2 = small.create_session("big")?;
    let p2 = Scripted::new(vec![(vec![Ev::Text("x".repeat(2000))], End::Fail)]);
    let h2 = Harness::new(
        small.clone(),
        p2,
        ToolRegistry::new(),
        HarnessConfig {
            max_request_bytes: 1000,
            ..Default::default()
        },
    );
    h2.prompt(&s2.id, "one", RunOptions::default()).await?;
    assert_eq!(small.messages(&s2.id)?.len(), 1);
    Ok(())
}
