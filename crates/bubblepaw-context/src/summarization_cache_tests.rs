use super::*;
use bubblepaw_ai::adapter::ScriptedProvider;
use bubblepaw_core::ToolCall;

fn estimator() -> SummarizingContext {
    SummarizingContext::new(
        Store::in_memory().unwrap(),
        Arc::new(ScriptedProvider::new("unused")),
        SummaryConfig::default(),
        None,
    )
    .unwrap()
}

fn assistant() -> Message {
    Message {
        tool_calls: vec![ToolCall {
            id: "call".into(),
            name: "read".into(),
            arguments: json!({"path":"a"}),
        }],
        ..SummarizingContext::synthetic("session", Role::Assistant, "Message α".into())
    }
}

#[test]
fn cold_candidates_and_classical_user_selection_match_original_bytes() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("cold candidate equivalence")?;
    let context = SummarizingContext::new(
        store.clone(),
        Arc::new(ScriptedProvider::new("unused")),
        SummaryConfig::default(),
        None,
    )?;
    let mut history = Vec::new();
    for index in 0..6 {
        let mut message = SummarizingContext::synthetic(
            &session.id,
            if index <= 2 {
                Role::User
            } else if index == 4 {
                Role::Tool
            } else {
                Role::Assistant
            },
            format!("Exact source {index}: 猫\n{}", " payload".repeat(400)),
        );
        message.id = format!("source-{index}");
        message.created_at = format!("2026-10-12T00:00:0{index}Z");
        if index == 3 {
            message.tool_calls.push(ToolCall {
                id: "call-3".into(),
                name: "read".into(),
                arguments: json!({"path":"a","text":"argument".repeat(500)}),
            });
            message.provider_state = Some(
                json!({"opaque":"signed+/==","items":[{"type":"function_call","call_id":"call-3","arguments":message.tool_calls[0].arguments.to_string()}]}),
            );
        }
        if index == 4 {
            message.tool_call_id = Some("call-3".into());
        }
        history.push(message);
    }
    store.append_batch(&history)?;
    let mut snapshot = HistorySnapshot::index(&store, &session.id)?;
    snapshot.scan(0, &context)?;
    assert!(snapshot.metadata.iter().all(|message| {
        message.content.capacity() == 0
            && message.provider_state.is_none()
            && message
                .tool_calls
                .iter()
                .all(|call| call.arguments.is_null())
    }));
    assert_eq!(
        snapshot.tail_start(context.config.lcm.raw_tail_tokens),
        context.tail_start(&history)
    );
    for cutoff in [None, Some(1), Some(3), Some(5)] {
        let original =
            context.candidate_view(&session.id, &history, &[], &[], &[], cutoff, 100_000, 5)?;
        let cold = context.cold_candidate_view(
            &session.id,
            &snapshot,
            &[],
            &[],
            &[],
            cutoff,
            100_000,
            5,
        )?;
        assert_eq!(
            serde_json::to_vec(&context.render_saved(&session.id, &history, &original)?)?,
            serde_json::to_vec(&context.render_cold_saved(&session.id, &snapshot, &cold)?)?
        );
        assert_eq!(original.masked_tool_output_ids, cold.masked_tool_output_ids);
        assert_eq!(original.clipped_tool_call_ids, cold.clipped_tool_call_ids);
    }
    Ok(())
}

#[test]
fn repeated_rounds_and_rendered_messages_reuse_counts_without_serialization() {
    let context = estimator();
    let mut message = assistant();
    let expected = context.uncached_message_tokens(&message);
    assert_eq!(context.message_tokens(&message), expected);
    message.id = "another-rendered-id".into();
    message.session_id = "another-session".into();
    message.created_at = "later".into();
    let request = ModelRequest {
        messages: vec![message.clone()],
        system_prompt: "instructions".into(),
        ..Default::default()
    };
    for _ in 0..3 {
        assert_eq!(context.message_tokens(&message), expected);
        assert_eq!(
            context.estimated_tokens(&request),
            context.tokens(&request.system_prompt)
                + context.tokens(&json!(request.tools).to_string())
                + 8
                + expected
        );
    }
    assert_eq!(context.token_cache.lock().unwrap().computations, 1);
}

#[test]
fn mutations_of_content_calls_roles_and_provider_state_invalidate_cache() {
    let context = estimator();
    let mut message = assistant();
    context.message_tokens(&message);
    message.set_text(message.text().into_owned() + " changed");
    assert_eq!(
        context.message_tokens(&message),
        context.uncached_message_tokens(&message)
    );
    message.tool_calls[0].arguments = json!({"path":"a much longer path"});
    assert_eq!(
        context.message_tokens(&message),
        context.uncached_message_tokens(&message)
    );
    message.role = Role::Tool;
    message.tool_call_id = Some("call".into());
    assert_eq!(
        context.message_tokens(&message),
        context.uncached_message_tokens(&message)
    );
    message.provider_state = Some(
        json!({"adapter":"responses","items":[{"type":"reasoning","summary":[{"text":"new provider state"}],"encrypted_content":"opaque"}]}),
    );
    assert_eq!(
        context.message_tokens(&message),
        context.uncached_message_tokens(&message)
    );
    message.provider_state.as_mut().unwrap()["items"][0]["summary"][0]["text"] =
        json!("different reasoning summary");
    assert_eq!(
        context.message_tokens(&message),
        context.uncached_message_tokens(&message)
    );
    assert_eq!(context.token_cache.lock().unwrap().computations, 6);
}

#[test]
fn slim_responses_estimate_matches_original_full_state_including_mixed_order() {
    let context = estimator();
    let mut message = assistant();
    let full = json!({"adapter":"responses","items":[
        {"type":"reasoning","encrypted_content":"opaque","summary":[{"type":"summary_text","text":"thinking"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":message.text()}]},
        {"type":"function_call","call_id":"call","name":"read","arguments":"{ \"path\" : \"a\" }"}
    ]});
    message.provider_state = Some(full.clone());
    let expected = context.message_tokens(&message);
    message.provider_state = Some(
        bubblepaw_ai::adapter::replay_state::slim(full, &message.text(), &message.tool_calls)
            .unwrap(),
    );
    assert_eq!(context.message_tokens(&message), expected);
}
