use super::*;
use bubblepaw_core::{
    AnswerKind, DecisionChoice, DecisionProvider, DecisionRequest, Question, QuestionKind,
    ScoreLevel,
};
use bubblepaw_runner::config::{EffectiveConfig, LoadOptions, Override};
use bubblepaw_runner::model_roles::RoleDecisionProvider;
use bubblepaw_runner::provider::{LlmDecisions, ProviderRegistry, ScriptedProvider};

fn decision_request() -> DecisionRequest {
    DecisionRequest {
        model: "llm/opencode-messages/claude-haiku-5-5".into(),
        input: "Synthetic decision fixture.".into(),
        session_id: Some("decision-session".into()),
        reasoning_effort: ReasoningEffort::Low,
        questions: vec![
            Question {
                name: "yes".into(),
                instructions: "True?".into(),
                kind: QuestionKind::Predicate,
            },
            Question {
                name: "choice".into(),
                instructions: "Which?".into(),
                kind: QuestionKind::Choice {
                    choices: vec![
                        DecisionChoice {
                            value: "one".into(),
                            description: "One".into(),
                        },
                        DecisionChoice {
                            value: "two".into(),
                            description: "Two".into(),
                        },
                    ],
                },
            },
            Question {
                name: "score".into(),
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
            },
        ],
    }
}

#[tokio::test]
async fn messages_decisions_hard_samples_refusal_and_summary_alias() {
    let text = r#"{"yes":true,"choice":"one","score":"high"}"#;
    let (base, fixture, server) = serve(vec![
        (
            StatusCode::OK,
            payload(json!([{"type":"text","text":text}]), "end_turn"),
        ),
        (
            StatusCode::OK,
            payload(json!([{"type":"text","text":"not JSON"}]), "end_turn"),
        ),
        (
            StatusCode::OK,
            payload(
                json!([{"type":"text","text":r#"{"yes":true}"#}]),
                "end_turn",
            ),
        ),
    ])
    .await;
    let mut registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    registry
        .insert(
            "opencode-messages",
            Arc::new(api(base).with_opencode_route()),
        )
        .unwrap();

    let response =
        DecisionProvider::decide(&registry, decision_request(), CancellationToken::new())
            .await
            .unwrap();
    assert_eq!(
        (
            response.model.as_str(),
            response.usage.input_tokens,
            response.usage.output_tokens
        ),
        ("claude-haiku-5-5", 60, 4)
    );
    assert!(matches!(
        response.answers[0].kind,
        AnswerKind::Predicate { probability: 1.0 }
    ));
    assert!(matches!(
        &response.answers[1].kind,
        AnswerKind::Choice { choice, probabilities }
        if choice == "one" && probabilities == &vec![("one".into(), 1.0), ("two".into(), 0.0)]
    ));
    assert!(matches!(
        &response.answers[2].kind,
        AnswerKind::Score { score: 1.0, probabilities }
        if probabilities == &vec![("low".into(), 0.0), ("high".into(), 1.0)]
    ));

    let refusal = DecisionProvider::decide(&registry, decision_request(), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        refusal
            .answers
            .iter()
            .all(|a| matches!(a.kind, AnswerKind::Refusal))
    );

    let root = tempfile::tempdir().unwrap();
    let settings = EffectiveConfig::load(LoadOptions {
        workspace: root.path().to_owned(),
        home: None,
        custom_file: None,
        env: Vec::new(),
        cli: vec![
            Override::set(r#"roles.summary=["opencode-messages/claude-haiku-5-5"]"#).unwrap(),
            Override::set(r#"roles.approver={models=["llm/summary"],reasoning_effort="high"}"#)
                .unwrap(),
        ],
    })
    .unwrap()
    .settings()
    .unwrap();
    let mut alias_req = decision_request();
    alias_req.model.clear();
    alias_req.questions.truncate(1);
    let voted = RoleDecisionProvider {
        registry: Arc::new(registry),
        role: settings.roles.approver,
    }
    .decide(alias_req, CancellationToken::new())
    .await
    .unwrap();
    assert!(
        matches!(voted.answers[0].kind, AnswerKind::Predicate { probability } if (probability - 1.0).abs() < 1e-12)
    );

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for ((headers, body), effort) in requests.iter().zip(["low", "low", "high"]) {
        assert_eq!(body["output_config"]["effort"], effort);
        assert_eq!(body["thinking"], json!({"type":"adaptive"}));
        assert_eq!(headers["x-opencode-session"], "decision-session");
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    }
    assert_eq!(
        requests[0].1["system"][0]["text"],
        LlmDecisions::prompt(&decision_request()).unwrap()
    );
    server.abort();
}
