#[path = "decision_providers/native_decisions.rs"]
mod native_decisions;
#[path = "decision_providers/support.rs"]
mod support;

use anyhow::Result;
use bubblepaw_core::{
    AnswerKind, CancellationToken, DecisionProvider, DecisionRequest, ModelRequest, Provider,
    ReasoningEffort,
};
use bubblepaw_runner::{
    model_roles::ModelRole,
    provider::{
        ChatCompletionsProvider, LlmDecisions, OpenRouterDecisions, ProviderEndpoints,
        ProviderKeys, ProviderRegistry, ResponsesProvider, ScriptedProvider, ScriptedStep,
    },
};
use serde_json::json;
use std::sync::Arc;
use support::{SPLIT_QUESTION, choice_q, fake_seq, pred_q, req, score_q};

#[tokio::test]
async fn openrouter_three_samples_preserve_full_split_golden_and_average_usage() -> Result<()> {
    let payloads = [0.1, 0.3, 0.2]
        .iter()
        .map(|p| {
            json!({
                "model": "typesafe/jev-1.13",
                "answers": {"choice": {"type": "choice", "choice": "2", "probabilities": {"1": p, "2": 0.8 - p, "none": 0.2}}},
                "usage": {"input_tokens": 11, "output_tokens": 2, "cost": 0.001}
            })
            .to_string()
        })
        .collect();
    let (base, seen) = fake_seq(payloads).await;
    let mut registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    registry.insert_decision(
        "openrouter",
        Arc::new(OpenRouterDecisions::new(
            "fixture-key",
            format!("{base}/decisions"),
        )?),
    )?;
    let state = format!(
        "LAST CHAPTER:\n# prior\nsummary\n\nNEXT USER MESSAGES:\n1. (agent before: {}tail) first request\n2. (agent before: answer) next task",
        "x".repeat(396)
    );
    let role = ModelRole {
        models: vec!["openrouter/typesafe/jev-1.13".into()],
        reasoning_effort: Default::default(),
        repeats: Some(3),
        threshold: Some(0.8),
        max_output_tokens: None,
    };
    let result = role
        .decide(
            &registry,
            DecisionRequest {
                model: String::new(),
                input: state.clone(),
                questions: vec![choice_q(true)],
                session_id: Some("session".into()),
                reasoning_effort: Default::default(),
            },
            CancellationToken::new(),
        )
        .await?;
    assert!(
        matches!(&result.answers[0].kind, AnswerKind::Choice { choice, probabilities }
            if choice == "2" && (probabilities[0].1 - 0.2).abs() < 1e-12 && (probabilities[1].1 - 0.6).abs() < 1e-12)
    );
    assert_eq!(
        (result.usage.input_tokens, result.usage.output_tokens),
        (33, 6)
    );
    assert!((result.usage.cost_usd.unwrap() - 0.003).abs() < 1e-12);
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let golden = json!({
        "model": "typesafe/jev-1.13",
        "state": state,
        "questions": {"choice": {"type": "choice", "instructions": SPLIT_QUESTION, "criteria": {"1": "Select option 1 from the state.", "2": "Select option 2 from the state.", "none": "No listed option applies."}}},
        "session_id": "session"
    });
    for (path, body) in requests.iter() {
        assert_eq!(path, "POST /decisions HTTP/1.1");
        assert_eq!(serde_json::to_vec(body)?, serde_json::to_vec(&golden)?);
    }
    Ok(())
}

#[test]
fn provider_registration_and_validation() -> Result<()> {
    let endpoints = ProviderEndpoints::default();
    let mut registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    endpoints.register_with_keys(&mut registry, ProviderKeys::default())?;
    assert_eq!(registry.ids(), vec!["main"]);
    assert!(
        registry.get_decision("openai").is_none() && registry.get_decision("openrouter").is_none()
    );
    endpoints.register_with_keys(
        &mut registry,
        ProviderKeys {
            opencode: Some("".into()),
            openai: Some("fixture".into()),
            openrouter: Some("fixture".into()),
        },
    )?;
    assert!(registry.get("opencode").is_none() && registry.get("opencode-messages").is_none());
    let openai = registry.get_decision("openai").unwrap();
    let openrouter = registry.get_decision("openrouter").unwrap();
    endpoints.register_with_keys(
        &mut registry,
        ProviderKeys {
            opencode: Some("fixture".into()),
            openai: Some("replacement".into()),
            openrouter: Some("replacement".into()),
        },
    )?;
    assert!(registry.get("opencode").is_some() && registry.get("opencode-messages").is_some());
    assert!(Arc::ptr_eq(
        &openai,
        &registry.get_decision("openai").unwrap()
    ));
    assert!(Arc::ptr_eq(
        &openrouter,
        &registry.get_decision("openrouter").unwrap()
    ));

    let absent = format!("BUBBLEPAW_ABSENT_{}", uuid::Uuid::new_v4().simple());
    let mut env_reg = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    ProviderEndpoints {
        opencode_key_env: absent.clone(),
        opencode_messages_key_env: absent.clone(),
        openrouter_key_env: absent.clone(),
        openai_key_env: absent,
        ..Default::default()
    }
    .register(&mut env_reg)?;
    assert_eq!(env_reg.ids(), vec!["main"]);
    assert!(
        env_reg.get_decision("openai").is_none() && env_reg.get_decision("openrouter").is_none()
    );

    for bad in [
        ProviderEndpoints {
            opencode_base_url: Some("http://user:secret@localhost".into()),
            ..Default::default()
        },
        ProviderEndpoints {
            openai_base_url: "https://localhost/?secret=hidden".into(),
            ..Default::default()
        },
        ProviderEndpoints {
            openrouter_decisions_url: "ftp://localhost".into(),
            ..Default::default()
        },
        ProviderEndpoints {
            opencode_reasoning_fields: json!({"tools": []}),
            ..Default::default()
        },
        ProviderEndpoints {
            opencode_reasoning_fields: json!(null),
            ..Default::default()
        },
        ProviderEndpoints {
            opencode_key_env: "invalid=secret".into(),
            ..Default::default()
        },
    ] {
        assert!(!bad.validate().unwrap_err().to_string().contains("secret"));
    }
    Ok(())
}

#[tokio::test]
async fn responses_llm_decision_and_normal_requests_default_to_low_reasoning() -> Result<()> {
    let event = json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"{\"safe\":true}"}]}],"usage":{"input_tokens":7,"output_tokens":1}}});
    let sse = format!("data: {event}\n\n");
    let (base, seen) = fake_seq(vec![sse.clone(), sse.clone(), sse]).await;
    let provider = ResponsesProvider::api_key("fixture-key", base.clone())?;
    let response = LlmDecisions::new(Arc::new(provider))
        .decide(req(vec![pred_q("safe", "Safe?")]), CancellationToken::new())
        .await?;
    assert_eq!(response.usage.input_tokens, 7);
    ResponsesProvider::api_key("fixture-key", base.clone())?
        .generate(
            ModelRequest {
                model: "fixture".into(),
                ..Default::default()
            },
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await?;
    let mut medium_req = req(vec![pred_q("safe", "Safe?")]);
    medium_req.reasoning_effort = ReasoningEffort::Medium;
    let provider = ResponsesProvider::api_key("fixture-key", base)?.with_reasoning_effort("high");
    LlmDecisions::new(Arc::new(provider))
        .decide(medium_req, CancellationToken::new())
        .await?;
    let requests = seen.lock().unwrap();
    assert_eq!(requests[0].1["reasoning"]["effort"], "low");
    assert_eq!(requests[1].1["reasoning"]["effort"], "low");
    assert_eq!(requests[2].1["reasoning"]["effort"], "medium");
    Ok(())
}

#[tokio::test]
async fn chat_effort_override_preserves_configured_thinking_and_parses_cache_usage() -> Result<()> {
    let reply = json!({"choices":[{"message":{"content":"{\"safe\":true}"}}],"usage":{"prompt_tokens":100,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":65,"cache_creation_tokens":8}}}).to_string();
    let (base, seen) = fake_seq(vec![reply.clone(), reply.clone(), reply.clone(), reply]).await;
    let provider = ChatCompletionsProvider::api_key("fixture-key", base.clone())?
        .with_reasoning_fields(
            json!({"reasoning_effort": "max", "thinking": {"type": "enabled"}}),
        )?;
    for effort in [None, Some(ReasoningEffort::High)] {
        let u = provider
            .generate(
                ModelRequest {
                    model: "fixture".into(),
                    reasoning_effort: effort,
                    ..Default::default()
                },
                Arc::new(|_| {}),
                CancellationToken::new(),
            )
            .await?
            .usage
            .unwrap();
        assert_eq!(
            (u.input_tokens, u.cache_read_tokens, u.cache_creation_tokens),
            (100, 65, 8)
        );
    }
    let mut medium_req = req(vec![pred_q("safe", "Safe?")]);
    medium_req.reasoning_effort = ReasoningEffort::Medium;
    LlmDecisions::new(Arc::new(provider))
        .decide(medium_req, CancellationToken::new())
        .await?;
    ChatCompletionsProvider::api_key("fixture-key", base)?
        .with_reasoning_fields(json!({}))?
        .generate(
            ModelRequest {
                model: "fixture".into(),
                ..Default::default()
            },
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await?;
    for ((path, body), (effort, has_thinking)) in seen.lock().unwrap().iter().zip([
        ("max", true),
        ("high", true),
        ("medium", true),
        ("low", false),
    ]) {
        assert_eq!(path, "POST /chat/completions HTTP/1.1");
        assert_eq!(body["reasoning_effort"], effort);
        assert_eq!(
            body.get("thinking"),
            has_thinking.then_some(&json!({"type": "enabled"}))
        );
        for name in ["temperature", "top_p", "top_k"] {
            assert!(body.get(name).is_none());
        }
    }
    Ok(())
}

#[test]
fn chat_reasoning_configuration_rejects_disabled_values_and_accepts_enabled_forms() -> Result<()> {
    for fields in [
        json!({"reasoning_effort": "none"}),
        json!({"reasoning_effort": "disabled"}),
        json!({"reasoning_effort": 4}),
        json!({"thinking": "disabled"}),
        json!({"thinking": {"type": "disabled"}}),
        json!({"thinking": false}),
    ] {
        assert!(
            ChatCompletionsProvider::api_key("fixture-key", "http://127.0.0.1:9")?
                .with_reasoning_fields(fields)
                .is_err()
        );
    }
    for fields in [
        json!({}),
        json!({"thinking": "enabled"}),
        json!({"thinking": {"type": "enabled"}}),
        json!({"thinking": {"type": "adaptive"}, "reasoning_effort": "xhigh"}),
    ] {
        ChatCompletionsProvider::api_key("fixture-key", "http://127.0.0.1:9")?
            .with_reasoning_fields(fields)?;
    }
    Ok(())
}

#[tokio::test]
async fn llm_sampling_refusal_and_role_fallback() -> Result<()> {
    let r = req(vec![pred_q("safe", "Safe?"), choice_q(false), score_q()]);
    let ok = LlmDecisions::new(Arc::new(ScriptedProvider::new(
        r#"{"safe":true,"choice":"1","severity":"high"}"#,
    )))
    .decide(r.clone(), CancellationToken::new())
    .await?;
    assert!(matches!(
        ok.answers[0].kind,
        AnswerKind::Predicate { probability: 1.0 }
    ));
    assert!(
        matches!(&ok.answers[1].kind, AnswerKind::Choice { choice, probabilities }
        if choice == "1" && probabilities == &vec![("1".into(), 1.0), ("none".into(), 0.0)])
    );
    assert!(matches!(&ok.answers[2].kind, AnswerKind::Score { score, .. } if *score == 1.0));
    for bad in [
        "not JSON",
        r#"{"safe":true,"choice":"bad","severity":"bad"}"#,
    ] {
        let res = LlmDecisions::new(Arc::new(ScriptedProvider::new(bad)))
            .decide(r.clone(), CancellationToken::new())
            .await?;
        assert!(
            matches!(res.answers[1].kind, AnswerKind::Refusal)
                && matches!(res.answers[2].kind, AnswerKind::Refusal)
        );
    }

    let reg = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new(r#"{"safe":true}"#)));
    let fallback = ModelRole {
        models: vec![
            "openrouter/typesafe/jev-1.13".into(),
            "openai/gpt-6-luna".into(),
            "llm/missing/model".into(),
            "llm/main/fixture".into(),
        ],
        reasoning_effort: Default::default(),
        repeats: Some(3),
        threshold: Some(0.9),
        max_output_tokens: None,
    }
    .decide(
        &reg,
        req(vec![pred_q("safe", "Safe?")]),
        CancellationToken::new(),
    )
    .await?;
    assert_eq!(fallback.model, "fixture");
    assert!(matches!(
        fallback.answers[0].kind,
        AnswerKind::Predicate { probability: 1.0 }
    ));

    let scripted = ScriptedProvider::with_steps(
        vec![
            ScriptedStep::Text {
                text: r#"{"safe":true,"severity":"high"}"#.into(),
            },
            ScriptedStep::Text {
                text: r#"{"safe":false,"severity":"low"}"#.into(),
            },
            ScriptedStep::Text {
                text: r#"{"safe":false,"severity":"low"}"#.into(),
            },
        ],
        "unused",
    );
    let rep_reg = ProviderRegistry::new("main", Arc::new(scripted));
    let avg = ModelRole {
        models: vec!["llm/main/fixture".into()],
        reasoning_effort: Default::default(),
        repeats: Some(3),
        threshold: Some(0.9),
        max_output_tokens: None,
    }
    .decide(
        &rep_reg,
        req(vec![pred_q("safe", "Safe?"), score_q()]),
        CancellationToken::new(),
    )
    .await?;
    assert!(
        matches!(avg.answers[0].kind, AnswerKind::Predicate { probability } if (probability - 1.0 / 3.0).abs() < 1e-12)
    );
    assert!(
        matches!(&avg.answers[1].kind, AnswerKind::Score { score, probabilities }
        if (*score - 1.0 / 3.0).abs() < 1e-12 && probabilities == &vec![("low".into(), 2.0 / 3.0), ("high".into(), 1.0 / 3.0)])
    );
    Ok(())
}

#[tokio::test]
async fn decision_cancelled_before_selection_does_not_fall_through_even_if_unavailable() {
    let registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    let role = ModelRole {
        models: vec!["absent/free".into(), "absent/paid".into()],
        reasoning_effort: Default::default(),
        repeats: Some(1),
        threshold: None,
        max_output_tokens: None,
    };
    let token = CancellationToken::new();
    token.cancel();
    let err = role
        .decide(&registry, req(vec![choice_q(false)]), token)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "cancelled");
}
