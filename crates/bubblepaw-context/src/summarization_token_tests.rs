use super::*;
use bubblepaw_ai::adapter::{ChatCompletionsProvider, MessagesProvider, ScriptedProvider};

#[test]
fn chat_estimate_counts_replayed_reasoning_but_not_archives_or_excluded_state() -> Result<()> {
    use bubblepaw_core::ReasoningReplay;
    let make = |policy| -> Result<SummarizingContext> {
        let provider = ChatCompletionsProvider::without_key("http://127.0.0.1:1")?
            .with_reasoning_replay(std::collections::BTreeMap::from([("test".into(), policy)]))?;
        SummarizingContext::new(
            Store::in_memory()?,
            Arc::new(provider),
            SummaryConfig::default(),
            None,
        )
    };
    let all = make(ReasoningReplay::All)?;
    let none = make(ReasoningReplay::None)?;
    let mut message = SummarizingContext::synthetic("session", Role::Assistant, "done".into());
    message.provider_state = Some(json!({"adapter":"chat-completions",
        "message_fields":{"reasoning_content":" thought".repeat(100_000)}}));
    let mut request = ModelRequest {
        model: "test".into(),
        messages: vec![message],
        ..Default::default()
    };
    assert!(all.estimated_tokens(&request) > 84_000);
    assert!(none.estimated_tokens(&request) < 100);
    let expected = all.estimated_tokens(&request);
    let source = all.source_message_tokens(&request.messages[0]);
    assert!(source > 84_000);
    request.messages[0].provider_state.as_mut().unwrap()["opaque_stream_fragments"] =
        json!(["archive".repeat(400_000)]);
    assert_eq!(all.estimated_tokens(&request), expected);
    assert_eq!(all.source_message_tokens(&request.messages[0]), source);
    request.messages[0].provider_state = Some(bubblepaw_core::with_provider_state_origin(
        json!({"adapter":"chat-completions","message_fields":{"reasoning_content":" thought".repeat(100_000)}}),
        "chat-completions",
        Some("other-model"),
        "native",
    )?);
    assert!(all.estimated_tokens(&request) < 100);
    Ok(())
}

#[test]
fn source_cadence_counts_readable_reasoning_from_every_continuation_round() {
    let context = estimator();
    let mut message = SummarizingContext::synthetic("session", Role::Assistant, "done".into());
    let baseline = context.source_message_tokens(&message);
    message.provider_state = Some(json!({"adapter":"chat-completions","rounds":[
        {"message_fields":{"reasoning_content":" thought".repeat(16_000)}},
        {"message_fields":{"reasoning":" thought".repeat(16_000),"reasoning_details":[{"type":"reasoning.text","text":" thought".repeat(1_000)},{"type":"reasoning.encrypted","data":"opaque".repeat(100_000)}]}}
    ]}));
    assert_eq!(context.source_message_tokens(&message), baseline + 33_000);
}

#[test]
fn messages_cold_estimate_and_source_cadence_include_readable_thinking_only() -> Result<()> {
    let context = SummarizingContext::new(
        Store::in_memory()?,
        Arc::new(MessagesProvider::api_key(
            "synthetic",
            "http://127.0.0.1:1",
        )?),
        SummaryConfig::default(),
        None,
    )?;
    let mut assistant = SummarizingContext::synthetic("session", Role::Assistant, "done".into());
    let canonical = context.message_tokens(&assistant);
    assistant.provider_state = Some(json!({"adapter":"anthropic-messages", "content":[
        {"type":"thinking", "thinking":" thought".repeat(32_000), "signature":"opaque".repeat(100_000)},
        {"type":"redacted_thinking", "data":"opaque".repeat(100_000)},
        {"type":"thinking", "thinking":" thought".repeat(1_000), "unsigned_cut":true},
        {"type":"text", "text":"done"}
    ]}));
    let mut request = ModelRequest {
        model: "test".into(),
        messages: vec![
            SummarizingContext::synthetic("session", Role::User, "task".into()),
            assistant.clone(),
            SummarizingContext::synthetic("session", Role::User, "next".into()),
        ],
        ..Default::default()
    };
    let original = serde_json::to_value(&request)?;
    let (estimated, rendered) = context.estimated_input(&request);
    assert!(rendered);
    assert!((32_000..33_000).contains(&estimated));
    assert_eq!(
        context.source_message_tokens(&assistant),
        canonical + 33_000
    );
    assert_eq!(serde_json::to_value(&request)?, original);
    request.messages[1].provider_state = Some(bubblepaw_core::with_provider_state_origin(
        assistant.provider_state.unwrap(),
        "anthropic-messages",
        Some("other-model"),
        "native",
    )?);
    assert!(context.estimated_tokens(&request) < 100);
    Ok(())
}

#[test]
fn messages_opaque_output_calibration_retains_residual_without_double_counting_readable_thinking()
-> Result<()> {
    for (readable, output) in [(0, 8_000), (16_000, 24_000)] {
        let store = Store::in_memory()?;
        let session = store.create_session("opaque output calibration")?.id;
        let context = SummarizingContext::new(
            store,
            Arc::new(MessagesProvider::api_key(
                "synthetic",
                "http://127.0.0.1:1",
            )?),
            SummaryConfig::default(),
            None,
        )?;
        let mut request = ModelRequest {
            model: "test".into(),
            messages: vec![SummarizingContext::synthetic(
                &session,
                Role::User,
                "task".into(),
            )],
            ..Default::default()
        };
        context.register_request(&session, &request, None, &[])?;
        let response = ModelResponse {
            text: "done".into(),
            provider_state: Some(json!({"adapter":"anthropic-messages", "content":[
                {"type":"thinking", "thinking":" thought".repeat(readable), "signature":"opaque-signature"},
                {"type":"redacted_thinking", "data":"opaque-redaction"},
                {"type":"text", "text":"done"}
            ]})),
            usage: Some(bubblepaw_core::Usage {
                input_tokens: 100,
                output_tokens: output,
                ..Default::default()
            }),
            ..Default::default()
        };
        context.observe_response(&session, &response);
        request.messages.push(Message {
            provider_state: response.provider_state,
            ..SummarizingContext::synthetic(&session, Role::Assistant, response.text)
        });
        request.messages.push(SummarizingContext::synthetic(
            &session,
            Role::User,
            "next".into(),
        ));
        let local = context.estimated_tokens(&request);
        assert!(local < readable + 200);
        let calibrated = context.register_request(&session, &request, None, &[])?;
        assert!(
            calibrated >= output as usize,
            "opaque residual was lost: {calibrated}"
        );
        assert!(
            calibrated < output as usize + 300,
            "readable output was counted twice: {calibrated}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn physical_input_anchor_does_not_count_new_native_reasoning_twice() -> Result<()> {
    use bubblepaw_core::{LastRequestUsage, ReasoningReplay};
    let store = Store::in_memory()?;
    let session = store.create_session("calibration")?.id;
    store.append_batch(&[SummarizingContext::synthetic(
        &session,
        Role::User,
        "task".into(),
    )])?;
    let provider =
        ChatCompletionsProvider::without_key("http://127.0.0.1:1")?.with_reasoning_replay(
            std::collections::BTreeMap::from([("test".into(), ReasoningReplay::All)]),
        )?;
    let provider = Arc::new(provider);
    let context = SummarizingContext::new(
        store.clone(),
        provider.clone(),
        SummaryConfig {
            threshold_cap: 1_500,
            lcm: LcmConfig {
                output_reserve_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )?;
    let request = |messages| ModelRequest {
        model: "test".into(),
        messages,
        tools: vec![bubblepaw_core::ToolDefinition {
            name: "read".into(),
            description: "read".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }],
        ..Default::default()
    };
    prepare_main(
        &context,
        provider.clone(),
        &session,
        request(store.messages(&session)?),
    )
    .await?;
    let state = json!({"adapter":"chat-completions","message_fields":{"reasoning_content":" thought".repeat(1_000)}});
    context.observe_response(
        &session,
        &ModelResponse {
            text: "done".into(),
            provider_state: Some(state.clone()),
            last_request_usage: Some(LastRequestUsage {
                input_tokens: Some(100),
                output_tokens: Some(1_001),
            }),
            ..Default::default()
        },
    );
    store.append_batch(&[Message {
        provider_state: Some(state),
        ..SummarizingContext::synthetic(&session, Role::Assistant, "done".into())
    }])?;
    let (_, prepared) = prepare_main(
        &context,
        provider.clone(),
        &session,
        request(store.messages(&session)?),
    )
    .await?;
    assert!(context.estimated_tokens(&prepared.request) > 1_000);
    assert!(
        prepared.notice.is_none(),
        "the reasoning is already present in the new rendered input"
    );
    assert!(store.context_view(&session)?.is_none());
    context.observe_response(
        &session,
        &ModelResponse {
            usage: Some(bubblepaw_core::Usage {
                input_tokens: 1_000,
                output_tokens: 1_001,
                ..Default::default()
            }),
            last_request_usage: Some(LastRequestUsage {
                input_tokens: Some(600),
                output_tokens: Some(501),
            }),
            ..Default::default()
        },
    );
    assert!(
        context
            .meters
            .lock()
            .unwrap()
            .get(&session)
            .unwrap()
            .anchor
            .is_none(),
        "final continuation input cannot calibrate the original request shape"
    );
    Ok(())
}

#[test]
fn child_serving_threshold_and_output_reserve_are_independent_configuration() -> Result<()> {
    let store = Store::in_memory()?;
    let root = store.create_session("root")?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let mut config = SummaryConfig {
        context_window: Some(180_000),
        ..Default::default()
    };
    config.lcm.output_reserve_tokens = 20_000;
    let context = SummarizingContext::new(
        store,
        Arc::new(ScriptedProvider::new("unused")),
        config,
        None,
    )?;
    assert_eq!(context.config_for(&root.id, "fake").threshold(), 160_000);
    assert_eq!(context.config_for(&child.id, "fake").threshold(), 80_000);
    Ok(())
}

#[test]
fn explicit_output_allowance_reserves_once_against_root_and_child_physical_caps() -> Result<()> {
    let store = Store::in_memory()?;
    let root = store.create_session("root")?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let context = SummarizingContext::new(
        store,
        Arc::new(ScriptedProvider::new("unused")),
        SummaryConfig {
            context_window: Some(200_000),
            ..Default::default()
        },
        None,
    )?;
    let mut request = ModelRequest::default();
    assert_eq!(
        context.config_for_request(&root.id, &request).threshold(),
        184_000
    );
    assert_eq!(
        context.config_for_request(&child.id, &request).threshold(),
        84_000
    );
    request.max_output_tokens = Some(16_000);
    assert_eq!(
        context.config_for_request(&child.id, &request).threshold(),
        84_000
    );
    request.max_output_tokens = Some(32_000);
    assert_eq!(
        context.config_for_request(&root.id, &request).threshold(),
        168_000
    );
    assert_eq!(
        context.config_for_request(&child.id, &request).threshold(),
        68_000
    );
    Ok(())
}

fn estimator() -> SummarizingContext {
    SummarizingContext::new(
        Store::in_memory().unwrap(),
        Arc::new(ScriptedProvider::new("unused")),
        SummaryConfig::default(),
        None,
    )
    .unwrap()
}
