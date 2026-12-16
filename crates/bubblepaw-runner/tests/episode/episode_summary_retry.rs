//! Synthetic providers exercise the production side-call and shared fork paths.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, ModelResponse, Provider,
    ProviderError, ReasoningEffort, Role, StreamCallback, ToolCall, ToolDefinition, Usage,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::ProviderRegistry,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

#[path = "episode_summary_retry/fixture.rs"]
mod fixture;
use fixture::*;

#[tokio::test]
async fn fresh_summary_recovers_reasoning_only_once() -> Result<()> {
    for succeeds in [true, false] {
        let (provider, models) = fixture(vec![
            response(" \n\t "),
            response(if succeeds { SUMMARY } else { "" }),
        ])?;
        let result = models
            .summarize(summary())
            .await
            .map(|r| (r.summary, r.usage));
        if succeeds {
            let (text, usage) = result?;
            assert!(text.contains("The parser fix passed"));
            assert_usage(&usage, 2);
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("empty_output"), "{error:#}");
            assert_usage(
                ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
                2,
            );
        }
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_nudge(&requests[0], &requests[1]);
        assert!(
            requests
                .iter()
                .all(|r| r.tools.is_empty() && r.output_schema.is_none())
        );
        assert!(requests[0].messages[0].text().ends_with(
            "END OF SPAN. Summarize the span above. Do not continue it and do not call tools."
        ));
    }
    Ok(())
}

#[tokio::test]
async fn shared_fork_recovery_preserves_main_prefix_and_bills_both_answers() -> Result<()> {
    for (native, succeeds) in [(true, true), (false, false)] {
        let final_response = if native && succeeds {
            let mut result = response("");
            result.tool_calls.push(ToolCall {
                id: "memory-return".into(),
                name: "call_tool".into(),
                arguments: json!({"name": "submit_summary", "arguments": {"summary": SUMMARY}}),
            });
            result
        } else {
            response(if succeeds { SUMMARY } else { "" })
        };
        let (provider, models) = fixture(vec![response(""), final_response])?;
        let captured = fork(provider.clone(), native);
        let original = captured.request.clone();
        let result = models
            .summarize_fork(summary(), captured)
            .await
            .map(|r| (r.summary, r.usage));
        if succeeds {
            let (text, usage) = result?;
            assert!(text.contains("The parser fix passed"));
            assert_usage(&usage, 2);
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("empty_output"), "{error:#}");
            assert_usage(
                ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
                2,
            );
        }
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_nudge(&requests[0], &requests[1]);
        assert!(
            requests[0].system_prompt == original.system_prompt
                && requests[0].messages[..2] == original.messages
        );
        assert_eq!(
            serde_json::to_value(&requests[0].tools)?,
            serde_json::to_value(&original.tools)?
        );
    }
    Ok(())
}

#[tokio::test]
async fn fork_empty_recovery_obeys_context_and_byte_admission_and_retains_usage() -> Result<()> {
    for byte_limit in [false, true] {
        let (provider, models) = fixture(vec![response("")])?;
        let mut captured = fork(provider.clone(), false);
        if byte_limit {
            let (probe, probe_models) = fixture(vec![response(SUMMARY)])?;
            probe_models
                .summarize_fork(summary(), fork(probe.clone(), false))
                .await?;
            captured.max_request_bytes =
                bubblepaw_core::prepared_request_bytes(&probe.requests.lock().unwrap()[0])?;
        } else {
            captured.context_window = Some(100);
        }
        let error = models
            .summarize_fork(summary(), captured)
            .await
            .unwrap_err();
        let tag = if byte_limit {
            "request_byte_limit"
        } else {
            "context_window_limit"
        };
        assert!(error.to_string().contains(tag), "{error:#}");
        assert_usage(
            ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
            1,
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn fork_tool_refusal_and_empty_recovery_have_separate_single_retry_bounds() -> Result<()> {
    let mut tool = response("");
    tool.tool_calls.push(ToolCall {
        id: "attempted-tool".into(),
        name: "js".into(),
        arguments: json!({"code":"throw 1"}),
    });
    for (empty_first, succeeds) in [(true, true), (false, false)] {
        let replies = if empty_first {
            vec![response(""), tool.clone(), response(SUMMARY)]
        } else {
            vec![tool.clone(), response(""), response("")]
        };
        let (provider, models) = fixture(replies)?;
        let result = models
            .summarize_fork(summary(), fork(provider.clone(), false))
            .await;
        if succeeds {
            assert_usage(&result?.usage, 3);
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("empty_output"), "{error:#}");
            assert_usage(
                ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
                3,
            );
        }
        let requests = provider.requests.lock().unwrap();
        let final_req = requests.last().unwrap();
        let refusals: Vec<_> = final_req
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .collect();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            final_req
                .messages
                .iter()
                .filter(|m| m.text().starts_with(RETRY))
                .count(),
            1
        );
        assert!(
            refusals.len() == 1
                && refusals[0].is_error
                && refusals[0].tool_call_id.as_deref() == Some("attempted-tool")
        );
    }
    Ok(())
}

#[tokio::test]
async fn empty_output_includes_bounded_visible_reasoning_from_native_states() -> Result<()> {
    let reasoning = format!("{}DO_NOT_INCLUDE_TAIL", "猫".repeat(500));
    let states = [
        (
            json!({"adapter":"chat-completions", "rounds":[{"message_fields":{"reasoning_content": reasoning}}]}),
            false,
        ),
        (
            json!({"items":[{"type":"reasoning", "summary":[{"text":reasoning}]}]}),
            true,
        ),
        (
            json!({"content":[{"type":"thinking", "thinking":reasoning, "signature":"OPAQUE_SIGNATURE"}]}),
            false,
        ),
    ];
    for (state, as_fork) in states {
        let mut reply = response("");
        reply.provider_state = Some(state);
        let (provider, models) = fixture(vec![reply.clone(), reply])?;
        let error = if as_fork {
            models
                .summarize_fork(summary(), fork(provider.clone(), false))
                .await
                .unwrap_err()
        } else {
            models.summarize(summary()).await.unwrap_err()
        };
        let detail = error.to_string();
        assert!(detail.contains("empty_output"), "{detail}");
        let preview = detail.split_once("reasoning preview: ").unwrap().1;
        assert!(preview.chars().count() == 500 && preview == "猫".repeat(500));
        assert!(!detail.contains("DO_NOT_INCLUDE_TAIL") && !detail.contains("OPAQUE_SIGNATURE"));
        assert_eq!(provider.requests.lock().unwrap().len(), 2);
        assert_usage(
            ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
            2,
        );
    }
    let mut reply = response("");
    reply.provider_state =
        Some(json!({"content":[{"type":"redacted_thinking", "data":"OPAQUE_DATA"}]}));
    let (_, models) = fixture(vec![reply.clone(), reply])?;
    let detail = models.summarize(summary()).await.unwrap_err().to_string();
    assert!(
        detail.contains("empty_output")
            && !detail.contains("reasoning preview")
            && !detail.contains("OPAQUE_DATA")
    );
    Ok(())
}
