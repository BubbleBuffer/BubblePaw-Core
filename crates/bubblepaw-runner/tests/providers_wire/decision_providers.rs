use crate::http_server;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    routing::post,
};
use bubblepaw_core::{
    AnswerKind, CancellationToken, DecisionChoice, DecisionProvider, DecisionRequest, Question,
    QuestionKind, RequestKind, ScoreLevel, capture_request_usage,
};
use bubblepaw_runner::{
    model_roles::ModelRole,
    provider::{
        ChatCompletionsProvider, LlmDecisions, OpenAiDecisions, OpenCodeDecisions,
        OpenRouterDecisions, ProviderRegistry, ScriptedProvider,
    },
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

fn pred_q(name: &str) -> Question {
    Question {
        name: name.into(),
        instructions: format!("{name}?"),
        kind: QuestionKind::Predicate,
    }
}

fn choice_q() -> Question {
    Question {
        name: "choice".into(),
        instructions: "Pick.".into(),
        kind: QuestionKind::Choice {
            choices: vec![
                DecisionChoice {
                    value: "1".into(),
                    description: "One".into(),
                },
                DecisionChoice {
                    value: "none".into(),
                    description: "None".into(),
                },
            ],
        },
    }
}

fn score_q() -> Question {
    Question {
        name: "severity".into(),
        instructions: "Severity?".into(),
        kind: QuestionKind::Score {
            levels: vec![
                ScoreLevel {
                    label: "low".into(),
                    description: "Minor".into(),
                },
                ScoreLevel {
                    label: "high".into(),
                    description: "Major".into(),
                },
            ],
        },
    }
}

fn req(questions: Vec<Question>) -> DecisionRequest {
    DecisionRequest {
        model: "fixture".into(),
        input: "read the file".into(),
        questions,
        session_id: Some("s".into()),
        reasoning_effort: Default::default(),
    }
}

async fn fake_seq(replies: Vec<Value>) -> (String, Seen, tokio::task::JoinHandle<()>) {
    let queue = Arc::new(Mutex::new(
        replies
            .into_iter()
            .map(|v| v.to_string())
            .collect::<VecDeque<_>>(),
    ));
    let seen: Seen = Default::default();
    let app = Router::new().fallback({
        let (q, s) = (queue.clone(), seen.clone());
        move |method: Method, uri: Uri, Json(body): Json<Value>| {
            let (q, s) = (q.clone(), s.clone());
            async move {
                s.lock()
                    .unwrap()
                    .push((format!("{method} {} HTTP/1.1", uri.path()), body));
                let body = q.lock().unwrap().pop_front().unwrap_or_default();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }
    });
    let (base, task) = http_server::serve(app).await;
    (base, seen, task)
}

#[tokio::test]
async fn decision_providers_wire_refusal_deepseek_fallback_and_precancel() -> Result<()> {
    // 1. OpenAiDecisions wire shape, predicate/choice/score/refusal & cache usage.
    let oa_payload = json!({
        "model": "gpt-6-luna",
        "usage": {"input_tokens": 42, "output_tokens": 9, "cost_usd": 0.001, "input_tokens_details": {"cached_tokens": 20}},
        "answers": [
            {"name": "safe", "type": "predicate", "probability": 0.95},
            {"name": "choice", "type": "choice", "choice": "1", "probabilities": [{"value": "1", "probability": 0.8}, {"value": "none", "probability": 0.2}]},
            {"name": "severity", "type": "score", "score": 0.75, "probabilities": [{"label": "low", "value": 0, "probability": 0.25}, {"label": "high", "value": 1, "probability": 0.75}]},
            {"name": "refused", "type": "refusal"}
        ]
    });
    let (base, seen, srv) = fake_seq(vec![oa_payload]).await;
    let mut r = req(vec![
        pred_q("safe"),
        choice_q(),
        score_q(),
        pred_q("refused"),
    ]);
    r.model = "gpt-6-luna".into();
    let res = OpenAiDecisions::new("fixture-key", base)?
        .decide(r, CancellationToken::new())
        .await?;
    assert_eq!(seen.lock().unwrap()[0].0, "POST /v1/decisions HTTP/1.1");
    assert!(matches!(
        res.answers[0].kind,
        AnswerKind::Predicate { probability: 0.95 }
    ));
    assert!(matches!(&res.answers[1].kind, AnswerKind::Choice { choice, .. } if choice == "1"));
    assert!(matches!(&res.answers[2].kind, AnswerKind::Score { score, .. } if *score == 0.75));
    assert!(matches!(res.answers[3].kind, AnswerKind::Refusal));
    assert_eq!(
        (res.usage.input_tokens, res.usage.cache_read_tokens),
        (42, 20)
    );
    srv.abort();

    // 2. OpenRouterDecisions + LlmDecisions (DeepSeek cache usage & refusal mapping).
    let ds = json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 70, "prompt_cache_miss_tokens": 30, "cost": 0.002});
    let or_reply = json!({"model": "fixture", "answers": {"choice": {"type": "choice", "choice": "none", "probabilities": {"1": 0.1, "none": 0.9}}}, "usage": ds});
    let chat_reply =
        json!({"choices": [{"message": {"content": "{\"choice\":\"none\"}"}}], "usage": ds});
    let (base, _, srv) = fake_seq(vec![or_reply, chat_reply]).await;
    let or = OpenRouterDecisions::new("fixture-key", format!("{base}/decisions"))?
        .decide(req(vec![choice_q()]), CancellationToken::new())
        .await?;
    assert_eq!(
        (
            or.usage.input_tokens,
            or.usage.output_tokens,
            or.usage.cache_read_tokens
        ),
        (100, 5, 70)
    );
    assert!((or.usage.cost_usd.unwrap() - 0.002).abs() < 1e-12);
    let (llm, _) = LlmDecisions::new(Arc::new(ChatCompletionsProvider::api_key(
        "fixture-key",
        base,
    )?))
    .decide_with_reasoning(req(vec![choice_q()]), CancellationToken::new())
    .await?;
    assert_eq!(
        (llm.usage.input_tokens, llm.usage.cache_read_tokens),
        (100, 70)
    );
    srv.abort();

    for bad in [
        "not JSON",
        r#"{"safe":true,"choice":"bad","severity":"bad"}"#,
    ] {
        let res = LlmDecisions::new(Arc::new(ScriptedProvider::new(bad)))
            .decide(
                req(vec![pred_q("safe"), choice_q(), score_q()]),
                CancellationToken::new(),
            )
            .await?;
        assert!(
            matches!(res.answers[1].kind, AnswerKind::Refusal)
                && matches!(res.answers[2].kind, AnswerKind::Refusal)
        );
    }

    // 3. OpenCodeDecisions wire shape + ModelRole fallback chain with usage + LLM fallback.
    async fn upstream(
        State(seen): State<Seen>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        seen.lock().unwrap().push((
            headers["x-opencode-session"].to_str().unwrap().into(),
            body.clone(),
        ));
        assert!(body.get("session_id").is_none());
        if body["model"] == "jev-1.13-free" {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({"error": {"type": "FreeTierError"}, "usage": {"input_tokens": 7, "output_tokens": 1}}),
                ),
            );
        }
        let mut fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/opencode-jev-20261018-working.json"
        ))
        .unwrap();
        fixture["response"]["model"] = body["model"].clone();
        (StatusCode::OK, Json(fixture["response"].take()))
    }
    let oc_seen: Seen = Default::default();
    let app = Router::new()
        .route("/systemone", post(upstream))
        .with_state(oc_seen.clone());
    let (base, srv) = http_server::serve(app).await;
    let mut reg =
        ProviderRegistry::new("main", Arc::new(ScriptedProvider::new(r#"{"safe":true}"#)));
    reg.insert_decision(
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
    let (res, rows) = capture_request_usage("fixture-session", None, RequestKind::Decider, async {
        let mut r = req(vec![Question {
            name: "choice".into(),
            instructions: "Select.".into(),
            kind: QuestionKind::Choice {
                choices: vec![
                    DecisionChoice {
                        value: "apple".into(),
                        description: "apple".into(),
                    },
                    DecisionChoice {
                        value: "pear".into(),
                        description: "pear".into(),
                    },
                ],
            },
        }]);
        r.input = "Synthetic check: the word is apple.".into();
        let (res, _, sel) = role
            .decide_with_retry_selected(
                &reg,
                r.clone(),
                CancellationToken::new(),
                std::time::Duration::ZERO,
                Arc::new(|_, _, _| {}),
            )
            .await?;
        assert_eq!(
            (
                sel.as_str(),
                res.model.as_str(),
                res.usage.input_tokens,
                res.usage.output_tokens
            ),
            ("opencode-decisions/jev-1.13", "jev-1.13", 332, 32)
        );
        let sent = oc_seen.lock().unwrap();
        assert_eq!((sent.len(), sent[0].0.as_str()), (2, "s"));
        assert_eq!(
            sent[0].1,
            OpenCodeDecisions::body(&DecisionRequest {
                model: "jev-1.13-free".into(),
                ..r
            })
        );
        Ok::<_, anyhow::Error>(res)
    })
    .await;
    res?;
    assert_eq!(rows.len(), 2);
    srv.abort();

    let llm_fb = ModelRole {
        models: vec!["llm/missing/model".into(), "llm/main/fixture".into()],
        reasoning_effort: Default::default(),
        repeats: Some(1),
        threshold: Some(0.9),
        max_output_tokens: None,
    }
    .decide(&reg, req(vec![pred_q("safe")]), CancellationToken::new())
    .await?;
    assert_eq!(llm_fb.model, "fixture");

    // 4. Pre-cancel.
    let token = CancellationToken::new();
    token.cancel();
    let err = ModelRole {
        models: vec!["absent/a".into(), "absent/b".into()],
        reasoning_effort: Default::default(),
        repeats: Some(1),
        threshold: None,
        max_output_tokens: None,
    }
    .decide(&reg, req(vec![choice_q()]), token)
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "cancelled");
    Ok(())
}
