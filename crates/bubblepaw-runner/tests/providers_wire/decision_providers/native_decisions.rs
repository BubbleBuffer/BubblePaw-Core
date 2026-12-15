use super::support::{Seen, choice_q, fake_json, fake_seq, pred_q, req, score_q};
use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bubblepaw_core::{
    AnswerKind, CancellationToken, DecisionChoice, DecisionProvider, DecisionRequest,
    DecisionUsage, ProviderError, ProviderErrorKind, Question, QuestionKind, RequestKind,
    capture_request_usage,
};
use bubblepaw_runner::{
    model_roles::ModelRole,
    provider::{
        ChatCompletionsProvider, LlmDecisions, OpenAiDecisions, OpenCodeDecisions,
        OpenRouterDecisions, ProviderRegistry, ScriptedProvider, decision_error_usage,
    },
};
use serde_json::{Value, json};
use std::sync::Arc;

#[tokio::test]
async fn openai_fake_server_parses_predicate_choice_score_refusal_and_full_usage() -> Result<()> {
    let payload = json!({
        "model": "gpt-6-luna",
        "usage": {"input_tokens": 42, "output_tokens": 9, "cost_usd": 0.001, "input_tokens_details": {"cached_tokens": 20}},
        "answers": [
            {"name": "safe", "type": "predicate", "probability": 0.95},
            {"name": "choice", "type": "choice", "choice": "1", "probabilities": [{"value": "1", "probability": 0.8}, {"value": "none", "probability": 0.2}]},
            {"name": "severity", "type": "score", "score": 0.75, "probabilities": [{"label": "low", "value": 0, "probability": 0.25}, {"label": "high", "value": 1, "probability": 0.75}]},
            {"name": "refused", "type": "refusal"}
        ]
    });
    let (base, seen) = fake_json(payload).await;
    let mut r = req(vec![
        pred_q("safe", "Safe?"),
        choice_q(false),
        score_q(),
        pred_q("refused", "Refuse?"),
    ]);
    r.model = "gpt-6-luna".into();
    let res = OpenAiDecisions::new("fixture-key", base)?
        .decide(r, CancellationToken::new())
        .await?;
    let requests = seen.lock().unwrap();
    assert_eq!(requests[0].0, "POST /v1/decisions HTTP/1.1");
    assert_eq!(requests[0].1["questions"].as_array().unwrap().len(), 4);
    assert!(matches!(
        res.answers[0].kind,
        AnswerKind::Predicate { probability: 0.95 }
    ));
    assert!(matches!(&res.answers[1].kind, AnswerKind::Choice { choice, .. } if choice == "1"));
    assert!(matches!(&res.answers[2].kind, AnswerKind::Score { score, .. } if *score == 0.75));
    assert!(matches!(res.answers[3].kind, AnswerKind::Refusal));
    assert_eq!(
        (
            res.usage.input_tokens,
            res.usage.output_tokens,
            res.usage.cache_read_tokens,
            res.usage.cost_usd
        ),
        (42, 9, 20, Some(0.001))
    );
    Ok(())
}

#[tokio::test]
async fn deepseek_usage_reaches_decision_consumers() -> Result<()> {
    fn assert_ds(usage: &DecisionUsage) {
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens
            ),
            (100, 5, 70, 0)
        );
    }
    let ds_usage = json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 70, "prompt_cache_miss_tokens": 30, "cost": 0.002});
    let map_reply = json!({"model": "fixture", "answers": {"choice": {"type": "choice", "choice": "none", "probabilities": {"1": 0.1, "none": 0.9}}}, "usage": ds_usage});
    let arr_reply = json!({"model": "fixture", "answers": [{"name": "choice", "type": "choice", "choice": "none", "probabilities": [{"value": "1", "probability": 0.1}, {"value": "none", "probability": 0.9}]}], "usage": ds_usage});
    let chat_reply = json!({"choices": [{"message": {"content": "{\"choice\":\"none\"}"}}], "usage": {"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 70, "prompt_cache_miss_tokens": 30}});

    let (base, _) = fake_json(map_reply.clone()).await;
    let mut registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    registry.insert_decision(
        "openrouter",
        Arc::new(OpenRouterDecisions::new(
            "fixture-key",
            format!("{base}/decisions"),
        )?),
    )?;
    let role = ModelRole {
        models: vec!["openrouter/fixture".into()],
        reasoning_effort: Default::default(),
        repeats: Some(1),
        threshold: None,
        max_output_tokens: None,
    };
    let (res, rows) = capture_request_usage(
        "fixture-session",
        None,
        RequestKind::Decider,
        role.decide(
            &registry,
            req(vec![choice_q(false)]),
            CancellationToken::new(),
        ),
    )
    .await;
    let res = res?;
    assert_ds(&res.usage);
    assert!((res.usage.cost_usd.unwrap() - 0.002).abs() < 1e-12);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].failed
            && rows[0].usage.input_tokens == 100
            && rows[0].usage.output_tokens == 5
            && rows[0].usage.cache_read_tokens == 70
    );

    let (base, _) = fake_json(map_reply).await;
    let oc = OpenCodeDecisions::new("fixture-key", format!("{base}/decisions"))?
        .decide(req(vec![choice_q(false)]), CancellationToken::new())
        .await?;
    assert_ds(&oc.usage);
    assert_eq!(oc.usage.cost_usd, Some(0.002));

    let (base, _) = fake_json(arr_reply).await;
    let oa = OpenAiDecisions::new("fixture-key", base)?
        .decide(req(vec![choice_q(false)]), CancellationToken::new())
        .await?;
    assert_ds(&oa.usage);
    assert_eq!(oa.usage.cost_usd, Some(0.002));

    let (base, _) = fake_json(chat_reply).await;
    let (llm, _) = LlmDecisions::new(Arc::new(ChatCompletionsProvider::api_key(
        "fixture-key",
        base,
    )?))
    .decide_with_reasoning(req(vec![choice_q(false)]), CancellationToken::new())
    .await?;
    assert_ds(&llm.usage);
    Ok(())
}

#[tokio::test]
async fn malformed_native_answers_keep_fatal_kind_and_metered_usage() -> Result<()> {
    let (base, _) = fake_json(json!({"model": "fixture", "usage": {"input_tokens": 17}, "answers": [{"name": "safe", "type": "predicate", "probability": 3.0}]})).await;
    let err = OpenAiDecisions::new("fixture-key", base)?
        .decide(req(vec![pred_q("safe", "Safe?")]), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 17);

    let usage = json!({"input_tokens": 50, "output_tokens": 8, "cost": 0.004, "input_tokens_details": {"cached_tokens": 20, "cache_creation_tokens": 5}});
    let bad_prob = json!([{"name": "choice", "type": "choice", "choice": "none", "probabilities": [{"value": "1", "probability": 3.0}, {"value": "none", "probability": 0.0}]}]);
    let bad_choice = json!({"model": "fixture", "answers": {"choice": {"type": "choice", "choice": "bogus", "probabilities": {"1": 0.1, "none": 0.9}}}, "usage": usage});
    let (b1, _) = fake_json(json!({"model": "fixture", "usage": usage, "answers": bad_prob})).await;
    let (b2, _) = fake_json(bad_choice.clone()).await;
    let (b3, _) = fake_json(bad_choice).await;
    let providers: Vec<Arc<dyn DecisionProvider>> = vec![
        Arc::new(OpenAiDecisions::new("fixture-key", b1)?),
        Arc::new(OpenRouterDecisions::new(
            "fixture-key",
            format!("{b2}/decisions"),
        )?),
        Arc::new(OpenCodeDecisions::new(
            "fixture-key",
            format!("{b3}/decisions"),
        )?),
    ];
    for provider in providers {
        let error = provider
            .decide(req(vec![choice_q(false)]), CancellationToken::new())
            .await
            .unwrap_err();
        let d = decision_error_usage(&error).unwrap();
        assert_eq!(
            (
                d.input_tokens,
                d.output_tokens,
                d.cache_read_tokens,
                d.cache_creation_tokens,
                d.cost_usd
            ),
            (50, 8, 20, 5, Some(0.004))
        );
        let pe = ProviderError::of(&error).unwrap();
        assert_eq!(pe.kind, ProviderErrorKind::Fatal);
        let u = pe.usage.as_ref().unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens
            ),
            (50, 8, 20, 5)
        );
    }
    Ok(())
}

#[tokio::test]
async fn explicit_nested_zero_cache_is_not_replaced_by_top_level_alias() -> Result<()> {
    let (base, _) = fake_json(json!({
        "model": "fixture",
        "answers": {"choice": {"type": "choice", "choice": "none", "probabilities": {"1": 0.1, "none": 0.9}}},
        "usage": {"input_tokens": 50, "output_tokens": 8, "cache_read_tokens": 9, "cache_creation_tokens": 4, "input_tokens_details": {"cached_tokens": 0, "cache_creation_tokens": 0}}
    }))
    .await;
    let res = OpenRouterDecisions::new("fixture-key", format!("{base}/decisions"))?
        .decide(req(vec![choice_q(false)]), CancellationToken::new())
        .await?;
    assert_eq!(
        (res.usage.cache_read_tokens, res.usage.cache_creation_tokens),
        (0, 0)
    );
    Ok(())
}

#[tokio::test]
async fn opencode_native_jev_fixture_routes_session_header_and_falls_back_with_usage() -> Result<()>
{
    async fn upstream(
        State((seen, free_status)): State<(Seen, StatusCode)>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        seen.lock().unwrap().push((
            headers["x-opencode-session"].to_str().unwrap().into(),
            body.clone(),
        ));
        assert!(
            body.get("session_id").is_none(),
            "OpenCode rejects this body field"
        );
        if body["model"] == "jev-1.13-free" && free_status != StatusCode::OK {
            return (
                free_status,
                Json(
                    json!({"error": {"type": "FreeTierError"}, "usage": {"input_tokens": 7, "output_tokens": 1}}),
                ),
            );
        }
        let mut fixture: Value = serde_json::from_str(include_str!(
            "../../fixtures/opencode-jev-20261018-working.json"
        ))
        .unwrap();
        fixture["response"]["model"] = body["model"].clone();
        (StatusCode::OK, Json(fixture["response"].take()))
    }
    for (free_status, failed_attempts, expected) in [
        (StatusCode::FORBIDDEN, 1, "jev-1.13"),
        (StatusCode::SERVICE_UNAVAILABLE, 4, "jev-1.13"),
        (StatusCode::OK, 0, "jev-1.13-free"),
    ] {
        let seen: Seen = Default::default();
        let app = Router::new()
            .route("/systemone", post(upstream))
            .with_state((seen.clone(), free_status));
        let (base, task) = super::super::http_server::serve(app).await;
        let mut registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
        registry.insert_decision(
            "opencode-decisions",
            Arc::new(OpenCodeDecisions::new(
                "synthetic",
                format!("{base}/systemone"),
            )?),
        )?;
        let role = ModelRole {
            models: vec![
                "unavailable/jev".into(),
                "opencode-decisions/jev-1.13-free".into(),
                "opencode-decisions/jev-1.13".into(),
            ],
            reasoning_effort: Default::default(),
            repeats: Some(1),
            threshold: Some(0.0),
            max_output_tokens: None,
        };
        let mut r = req(vec![Question {
            name: "choice".into(),
            instructions: "Select the stated word.".into(),
            kind: QuestionKind::Choice {
                choices: vec![
                    DecisionChoice {
                        value: "apple".into(),
                        description: "The stated word is apple.".into(),
                    },
                    DecisionChoice {
                        value: "pear".into(),
                        description: "The stated word is pear.".into(),
                    },
                ],
            },
        }]);
        r.input = "Synthetic check: the word is apple.".into();
        let (res, _, selected) = role
            .decide_with_retry_selected(
                &registry,
                r.clone(),
                CancellationToken::new(),
                std::time::Duration::ZERO,
                Arc::new(|_, _, _| {}),
            )
            .await?;
        assert_eq!(selected, format!("opencode-decisions/{expected}"));
        assert_eq!(
            (
                res.model.as_str(),
                res.usage.input_tokens,
                res.usage.output_tokens
            ),
            (expected, 325 + failed_attempts * 7, 31 + failed_attempts)
        );
        assert!(
            matches!(&res.answers[0].kind, AnswerKind::Choice { choice, probabilities }
            if choice == "apple" && probabilities == &vec![("apple".into(), 1.0), ("pear".into(), 0.0)])
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len() as u64, 1 + failed_attempts);
        assert!(requests.iter().all(|(session, _)| session == "s"));
        assert_eq!(
            requests[0].1,
            OpenCodeDecisions::body(&DecisionRequest {
                model: "jev-1.13-free".into(),
                ..r
            })
        );
        task.abort();
    }
    Ok(())
}

#[tokio::test]
async fn physical_native_decision_usage_keeps_reported_cache_and_reasoning() -> Result<()> {
    let reported = json!({"input_tokens": 50, "output_tokens": 8, "input_tokens_details": {"cached_tokens": 20, "cache_creation_tokens": 5}, "output_tokens_details": {"reasoning_tokens": 3}});
    let (base, _) = fake_seq(vec![
        json!({"model": "fixture", "answers": {"choice": {"type": "choice", "choice": "none", "probabilities": {"1": 0.1, "none": 0.9}}}, "usage": reported}).to_string(),
        json!({"model": "fixture", "answers": {}, "usage": reported}).to_string(),
    ]).await;
    let provider = OpenRouterDecisions::new("fixture-key", format!("{base}/decisions"))?;
    let (result, rows) =
        capture_request_usage("fixture-session", None, RequestKind::Decider, async {
            provider
                .decide(req(vec![choice_q(false)]), CancellationToken::new())
                .await?;
            assert!(
                provider
                    .decide(req(vec![choice_q(false)]), CancellationToken::new())
                    .await
                    .is_err()
            );
            Ok::<_, anyhow::Error>(())
        })
        .await;
    result?;
    assert_eq!(rows.len(), 2);
    assert!(!rows[0].failed && rows[1].failed);
    for row in rows {
        assert_eq!(
            (row.session_id.as_str(), row.kind),
            ("fixture-session", RequestKind::Decider)
        );
        assert_eq!(
            (
                row.usage.input_tokens,
                row.usage.cache_read_tokens,
                row.usage.cache_creation_tokens,
                row.usage.output_tokens,
                row.usage.reasoning_tokens
            ),
            (50, 20, 5, 8, Some(3))
        );
    }
    Ok(())
}
