//! Recovery reader contracts across structured and staged records.
use super::*;
use crate::question::{QuestionAnswer, answer_has_pending_input, answer_is_undelivered};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, InputKind, Message, ModelRequest, ModelResponse,
    Provider, Role, StreamCallback, ToolRegistry,
};
use serde_json::json;

struct Complete;
#[async_trait]
impl Provider for Complete {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}

fn markers() -> Vec<DeliveryMarker> {
    vec![
        DeliveryMarker::new("child_completion", r#"["child-1","run-1"]"#),
        DeliveryMarker::new("process_completion", "process:one"),
        DeliveryMarker::new("question_answer", "question-1"),
    ]
}

fn answer(id: &str) -> QuestionAnswer {
    QuestionAnswer {
        question: json!({"id": id, "text": "Continue?", "answer": "Yes"}),
        live: false,
    }
}

fn stage(store: &Store, session: &str, input: &str) -> Result<()> {
    let conn = rusqlite::Connection::open(store.chat_path(session)?.unwrap())?;
    assert_eq!(
        conn.execute(
            "UPDATE inputs SET state='reminder_pending' WHERE id=?1",
            [input]
        )?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn queued_staged_and_incidental_reminders_recover_exact_identities_once() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("paw.db");
    let store = Store::open(&path)?;
    let session = store.create_session("structured recovery")?.id;
    for marker in markers() {
        let reminder = Reminder::new(
            format!("{}:{}", marker.kind, marker.id),
            "No legacy marker is needed",
        )
        .with_delivery(marker.kind, marker.id);
        let input = store.queue_reminder(&session, InputKind::Steer, reminder)?;
        assert!(undelivered_markers(&store, &session, markers())?.len() < 3);
        stage(&store, &session, &input.id)?;
    }
    assert!(undelivered_markers(&store, &session, markers())?.is_empty());
    assert!(answer_has_pending_input(
        &store,
        &session,
        &answer("question-1")
    )?);
    drop(store);

    let store = Store::open(&path)?;
    assert!(answer_has_pending_input(
        &store,
        &session,
        &answer("question-1")
    )?);
    let harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(Complete),
        ToolRegistry::new(),
        HarnessConfig::default(),
    ));
    crate::question::continue_answer(&harness, &store, &session, &answer("question-1"), None)?;
    harness.wait_for_idle(&session).await?;
    assert!(store.runs(&session)?.len() == 1 && store.runs(&session)?[0].status == "completed");
    let messages = store.messages(&session)?;
    assert!(messages.len() == 2 && messages[0].text().starts_with("<harness kind="));
    assert_eq!(
        store
            .reminder_metadata(&session, &messages[0].id)?
            .unwrap()
            .reminders
            .len(),
        3
    );
    assert!(undelivered_markers(&store, &session, markers())?.is_empty());
    assert!(!answer_has_pending_input(
        &store,
        &session,
        &answer("question-1")
    )?);
    assert!(!answer_is_undelivered(
        &store,
        &session,
        &answer("question-1")
    )?);
    crate::question::continue_answer(&harness, &store, &session, &answer("question-1"), None)?;
    assert_eq!(store.runs(&session)?.len(), 1);
    let before = store.messages(&session)?.len();
    drop((harness, store));

    let store = Store::open(&path)?;
    assert!(undelivered_markers(&store, &session, markers())?.is_empty());
    assert!(!answer_has_pending_input(
        &store,
        &session,
        &answer("question-1")
    )?);
    assert_eq!(store.messages(&session)?.len(), before);

    let incidental = store.create_session("incidental markers")?.id;
    let text = "[host notice]\nrunId run-1) process:one [question answer:question-1]";
    store.queue_reminder(
        &incidental,
        InputKind::Steer,
        Reminder::new("other", text).with_delivery("question_answer", "wrong-question"),
    )?;
    store.queue_with_origin(
        &incidental,
        InputKind::Steer,
        text,
        MessageOrigin::Generated,
    )?;
    store.append_batch(&[Message {
        id: "plain-current".into(),
        session_id: incidental.clone(),
        role: Role::User,
        origin: Some(MessageOrigin::Generated),
        content: bubblepaw_core::text_blocks(text),
        ..Default::default()
    }])?;
    assert_eq!(
        undelivered_markers(&store, &incidental, markers())?.len(),
        3
    );
    assert!(!answer_has_pending_input(
        &store,
        &incidental,
        &answer("question-1")
    )?);
    assert!(answer_is_undelivered(
        &store,
        &incidental,
        &answer("question-1")
    )?);
    Ok(())
}
