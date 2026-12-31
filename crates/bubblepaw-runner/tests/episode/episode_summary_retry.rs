//! Synthetic providers exercise the production side-call and shared fork paths.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, ModelResponse, Provider,
    ProviderError, ReasoningEffort, Role, StreamCallback, ToolDefinition, Usage,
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
        // A fork is one request; the fresh request nudges an empty reply once.
        let calls = if as_fork { 1 } else { 2 };
        assert_eq!(provider.requests.lock().unwrap().len(), calls);
        assert_usage(
            ProviderError::of(&error).unwrap().usage.as_ref().unwrap(),
            calls as u64,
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
