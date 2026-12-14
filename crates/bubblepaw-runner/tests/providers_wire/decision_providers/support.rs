use axum::{
    Json, Router,
    http::{Method, Uri, header},
};
use bubblepaw_core::{DecisionChoice, DecisionRequest, Question, QuestionKind, ScoreLevel};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub const SPLIT_QUESTION: &str = "Which of the numbered user messages starts a new subject, different from the last chapter? A new subject is a different concrete task or workstream. Clarifications, corrections, approvals, \"continue\", complaints about the agent, and carrying out the same plan are not new subjects. If none of them starts a new subject, answer none.";
pub type Seen = Arc<Mutex<Vec<(String, Value)>>>;

pub fn pred_q(name: &str, instructions: &str) -> Question {
    Question {
        name: name.into(),
        instructions: instructions.into(),
        kind: QuestionKind::Predicate,
    }
}

pub fn choice_q(extra_two: bool) -> Question {
    let mut choices = vec![
        DecisionChoice {
            value: "1".into(),
            description: "Select option 1 from the state.".into(),
        },
        DecisionChoice {
            value: "none".into(),
            description: "No listed option applies.".into(),
        },
    ];
    if extra_two {
        choices.insert(
            1,
            DecisionChoice {
                value: "2".into(),
                description: "Select option 2 from the state.".into(),
            },
        );
    }
    Question {
        name: "choice".into(),
        instructions: SPLIT_QUESTION.into(),
        kind: QuestionKind::Choice { choices },
    }
}

pub fn score_q() -> Question {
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

pub fn req(questions: Vec<Question>) -> DecisionRequest {
    DecisionRequest {
        model: "fixture".into(),
        input: "read the file".into(),
        questions,
        session_id: Some("s".into()),
        reasoning_effort: Default::default(),
    }
}

pub async fn fake_seq(replies: Vec<String>) -> (String, Seen) {
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let seen: Seen = Default::default();
    let app = Router::new().fallback({
        let (queue, seen) = (queue.clone(), seen.clone());
        move |method: Method, uri: Uri, Json(body): Json<Value>| {
            let (queue, seen) = (queue.clone(), seen.clone());
            async move {
                seen.lock()
                    .unwrap()
                    .push((format!("{method} {} HTTP/1.1", uri.path()), body));
                let body = queue.lock().unwrap().pop_front().unwrap_or_default();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }
    });
    let (base, _task) = super::super::http_server::serve(app).await;
    (base, seen)
}

pub async fn fake_json(payload: Value) -> (String, Seen) {
    fake_seq(vec![payload.to_string()]).await
}
