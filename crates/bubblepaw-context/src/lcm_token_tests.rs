use super::*;
use crate::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    lcm::{LcmConfig, SummaryConfig},
    lcm_context::{LcmContext, prepare_main},
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_ai::adapter::{ChatCompletionsProvider, MessagesProvider, ScriptedProvider};
use bubblepaw_core::{
    ContextPreparation, LastRequestUsage, ModelRequest, ModelResponse, ReasoningReplay, Store,
    ToolCall,
};
use std::sync::Arc;

struct UnusedModels;
#[async_trait]
impl EpisodeModels for UnusedModels {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        anyhow::bail!("summary model unused in token tests")
    }
}

fn context_with(
    provider: Arc<dyn bubblepaw_core::Provider>,
    config: SummaryConfig,
) -> Result<LcmContext> {
    LcmContext::new(
        Store::in_memory()?,
        provider,
        Arc::new(UnusedModels),
        config,
        None,
    )
}

fn estimator() -> LcmContext {
    context_with(
        Arc::new(ScriptedProvider::new("unused")),
        SummaryConfig::default(),
    )
    .unwrap()
}

fn synthetic(session: &str, role: Role, content: String) -> Message {
    Message {
        id: crate::lcm::id(),
        session_id: session.into(),
        role,
        content: bubblepaw_core::text_blocks(content),
        created_at: crate::lcm::now(),
        ..Default::default()
    }
}

fn assistant() -> Message {
    Message {
        tool_calls: vec![ToolCall {
            id: "call".into(),
            name: "read".into(),
            arguments: json!({"path":"a"}),
        }],
        ..synthetic("session", Role::Assistant, "Message α".into())
    }
}

#[test]
fn source_cadence_reads_reasoning_from_the_thinking_block_or_the_legacy_state() -> Result<()> {
    let context = context_with(
        Arc::new(ChatCompletionsProvider::without_key("http://127.0.0.1:1")?),
        SummaryConfig::default(),
    )?;
    let thought = " thought".repeat(2_000);
    let blank = synthetic("session", Role::Assistant, "done".into());
    let bare = context.source_message_tokens(&blank);
    let cases = [
        (
            json!({"adapter":"anthropic-messages","content":[{"type":"thinking","thinking":thought,"signature":"s"}]}),
            json!({"adapter":"anthropic-messages","content":[{"type":"redacted_thinking","data":"s"}]}),
        ),
        (
            json!({"adapter":"chat-completions","message_fields":{"reasoning_content":thought}}),
            json!({"adapter":"chat-completions","message_fields":{"opaque":"s"}}),
        ),
    ];
    for (legacy_state, typed_state) in cases {
        let mut legacy = blank.clone();
        legacy.provider_state = Some(legacy_state);
        let mut typed = blank.clone();
        typed.provider_state = Some(typed_state);
        typed.content = bubblepaw_core::reply_blocks(&thought, "done");
        let from_state = context.source_message_tokens(&legacy);
        assert!(from_state > bare + 1_000);
        assert_eq!(context.source_message_tokens(&typed), from_state);
        let mut both = legacy.clone();
        both.content = bubblepaw_core::reply_blocks(" other", "done");
        assert_eq!(context.source_message_tokens(&both), from_state);
    }
    Ok(())
}

#[test]
fn chat_estimate_counts_replayed_reasoning_but_not_archives_or_excluded_state() -> Result<()> {
    let make = |policy| -> Result<LcmContext> {
        let provider = ChatCompletionsProvider::without_key("http://127.0.0.1:1")?
            .with_reasoning_replay(std::collections::BTreeMap::from([("test".into(), policy)]))?;
        context_with(Arc::new(provider), SummaryConfig::default())
    };
    let all = make(ReasoningReplay::All)?;
    let none = make(ReasoningReplay::None)?;
    let mut message = synthetic("session", Role::Assistant, "done".into());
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
    let mut message = synthetic("session", Role::Assistant, "done".into());
    let baseline = context.source_message_tokens(&message);
    message.provider_state = Some(json!({"adapter":"chat-completions","rounds":[
        {"message_fields":{"reasoning_content":" thought".repeat(16_000)}},
        {"message_fields":{"reasoning":" thought".repeat(16_000),"reasoning_details":[{"type":"reasoning.text","text":" thought".repeat(1_000)},{"type":"reasoning.encrypted","data":"opaque".repeat(100_000)}]}}
    ]}));
    assert_eq!(context.source_message_tokens(&message), baseline + 33_000);
}

#[test]
fn messages_cold_estimate_and_source_cadence_include_readable_thinking_only() -> Result<()> {
    let context = context_with(
        Arc::new(MessagesProvider::api_key(
            "synthetic",
            "http://127.0.0.1:1",
        )?),
        SummaryConfig::default(),
    )?;
    let mut assistant = synthetic("session", Role::Assistant, "done".into());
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
            synthetic("session", Role::User, "task".into()),
            assistant.clone(),
            synthetic("session", Role::User, "next".into()),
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
        let context = LcmContext::new(
            store,
            Arc::new(MessagesProvider::api_key(
                "synthetic",
                "http://127.0.0.1:1",
            )?),
            Arc::new(UnusedModels),
            SummaryConfig::default(),
            None,
        )?;
        let mut request = ModelRequest {
            model: "test".into(),
            messages: vec![synthetic(&session, Role::User, "task".into())],
            ..Default::default()
        };
        context.register_request(&session, &request)?;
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
            ..synthetic(&session, Role::Assistant, response.text)
        });
        request
            .messages
            .push(synthetic(&session, Role::User, "next".into()));
        let local = context.estimated_tokens(&request);
        assert!(local < readable + 200);
        let calibrated = context.register_request(&session, &request)?;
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
    let store = Store::in_memory()?;
    let session = store.create_session("calibration")?.id;
    store.append_batch(&[synthetic(&session, Role::User, "task".into())])?;
    let provider = Arc::new(
        ChatCompletionsProvider::without_key("http://127.0.0.1:1")?.with_reasoning_replay(
            std::collections::BTreeMap::from([("test".into(), ReasoningReplay::All)]),
        )?,
    );
    let context = LcmContext::new(
        store.clone(),
        provider.clone(),
        Arc::new(UnusedModels),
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
        ..synthetic(&session, Role::Assistant, "done".into())
    }])?;
    let (_, prepared) = prepare_main(
        &context,
        provider,
        &session,
        request(store.messages(&session)?),
    )
    .await?;
    assert!(context.estimated_tokens(&prepared.request) > 1_000);
    assert!(prepared.notice.is_none());
    assert!(store.context_view(&session)?.is_none());
    // Several requests: the last one's input and output are the measured size.
    let mut several = ModelResponse {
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
    };
    context.observe_response(&session, &several);
    let reply = context.message_tokens(&synthetic(&session, Role::Assistant, String::new()));
    assert_eq!(
        context.meter_anchor(&session),
        Some((context.meter_pending(&session) + reply, 1_101))
    );
    // A Responses model may have left the first request's reasoning out of the last one.
    several.provider_state = Some(json!({"adapter":"responses","items":[]}));
    several.request_usages = vec![
        bubblepaw_core::Usage {
            reasoning_tokens: Some(300),
            ..Default::default()
        },
        Default::default(),
    ];
    context.observe_response(&session, &several);
    assert!(context.meter_anchor(&session).is_none());
    Ok(())
}

#[test]
fn child_threshold_and_explicit_output_reserve_apply_once() -> Result<()> {
    let store = Store::in_memory()?;
    let root = store.create_session("root")?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let context = LcmContext::new(
        store,
        Arc::new(ScriptedProvider::new("unused")),
        Arc::new(UnusedModels),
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

#[test]
fn token_cache_reuses_and_invalidates_on_mutations() {
    let context = estimator();
    let mut message = assistant();
    let expected = canonical_message_tokens(&message);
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
            text_tokens(&request.system_prompt)
                + text_tokens(&json!(request.tools).to_string())
                + 8
                + expected
        );
    }
    assert_eq!(context.token_cache_computations(), 1);
    message.set_text(message.text().into_owned() + " changed");
    assert_eq!(
        context.message_tokens(&message),
        canonical_message_tokens(&message)
    );
    message.tool_calls[0].arguments = json!({"path":"a much longer path"});
    assert_eq!(
        context.message_tokens(&message),
        canonical_message_tokens(&message)
    );
    message.role = Role::Tool;
    message.tool_call_id = Some("call".into());
    assert_eq!(
        context.message_tokens(&message),
        canonical_message_tokens(&message)
    );
    message.provider_state = Some(
        json!({"adapter":"responses","items":[{"type":"reasoning","summary":[{"text":"new"}],"encrypted_content":"opaque"}]}),
    );
    assert_eq!(
        context.message_tokens(&message),
        canonical_message_tokens(&message)
    );
    assert_eq!(context.token_cache_computations(), 5);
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
