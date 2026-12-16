use super::runtime_context::ParsedHistory;
use super::*;
use crate::{Role, StreamCallback};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn parsed_history_request_bytes_tracks_mutations_and_signed_zero() -> Result<()> {
    let mut cache = ParsedHistory::default();
    let mut first = Store::message("s", Role::User, "quotes: \" \\ \n snowman: ☃".into());
    let mut second = Store::message("s", Role::Assistant, "reply".into());
    second.tool_calls = vec![crate::ToolCall {
        id: "c".into(),
        name: "echo".into(),
        arguments: serde_json::json!({"nested":[{"value":0.0}]}),
    }];
    second.provider_state = Some(serde_json::json!({"nested":[{"value":0.0}]}));
    let mut req = ModelRequest {
        model: "test".into(),
        system_prompt: "quoted \" shell".into(),
        messages: vec![first.clone(), second.clone()],
        ..Default::default()
    };
    let check = |cache: &mut ParsedHistory, r: &mut ModelRequest| -> Result<()> {
        assert_eq!(
            cache.request_bytes(r)?,
            crate::plain_content(|| serde_json::to_vec(r))?.len()
        );
        Ok(())
    };
    check(&mut cache, &mut req)?;
    for v in [-0.0, 0.0] {
        req.messages[1].tool_calls[0].arguments["nested"][0]["value"] = serde_json::json!(v);
        check(&mut cache, &mut req)?;
        req.messages[1].provider_state.as_mut().unwrap()["nested"][0]["value"] =
            serde_json::json!(v);
        check(&mut cache, &mut req)?;
    }
    req.max_output_tokens = Some(100);
    first.content = crate::text_blocks("longer content".repeat(100));
    req.messages[0] = first.clone();
    check(&mut cache, &mut req)?;
    req.messages.clear();
    check(&mut cache, &mut req)?;
    req.messages.push(first);
    check(&mut cache, &mut req)?;
    Ok(())
}

#[tokio::test]
async fn prepared_guard_preserves_large_chat_journal_and_rejects_active_payload() -> Result<()> {
    struct Recording(AtomicUsize);
    #[async_trait::async_trait]
    impl Provider for Recording {
        async fn generate(
            &self,
            req: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<crate::ModelResponse> {
            self.0.fetch_add(1, Ordering::SeqCst);
            assert!(crate::plain_content(|| serde_json::to_vec(&req))?.len() > 2 * 1024 * 1024);
            assert!(crate::prepared_request_bytes(&req)? < 2 * 1024 * 1024);
            Ok(crate::ModelResponse {
                text: "done".into(),
                ..Default::default()
            })
        }
    }
    let store = Store::in_memory()?;
    let session = store.create_session("journal")?.id;
    let mut archived = Store::message(&session, Role::Assistant, "saved".into());
    archived.provider_state = Some(serde_json::json!({
        "adapter":"chat-completions", "message_fields":{"reasoning_content":"native"},
        "opaque_stream_fragments":[{"event":"x".repeat(3 * 1024 * 1024)}]
    }));
    store.append(&archived)?;
    let provider = Arc::new(Recording(AtomicUsize::new(0)));
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        crate::ToolRegistry::new(),
        HarnessConfig::default(),
    );
    assert_eq!(
        harness
            .prompt(&session, "small", crate::RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(store.messages(&session)?[0], archived);
    let oversized = store.create_session("oversized")?.id;
    let failed = harness
        .prompt(
            &oversized,
            "small",
            crate::RunOptions {
                system_prompt: Some("active".repeat(512 * 1024)),
                ..Default::default()
            },
        )
        .await?;
    assert!(
        failed.status == "failed"
            && failed
                .error
                .unwrap()
                .contains("Prepared request exceeds configured 2097152 byte limit")
    );
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    Ok(())
}
