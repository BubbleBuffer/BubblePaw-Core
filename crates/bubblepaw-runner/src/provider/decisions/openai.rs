use super::{
    decision_usage, distribution, http_client, metered_parse, physical_usage, post_json,
    validate_url,
};
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    Answer, AnswerKind, CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse,
    QuestionKind,
};
use serde_json::{Value, json};

pub struct OpenAiDecisions {
    client: reqwest::Client,
    key: String,
    endpoint: String,
}

impl OpenAiDecisions {
    /// `base` is an origin, or an API base ending in `/v1`.
    pub fn new(key: impl Into<String>, base: impl Into<String>) -> Result<Self> {
        let key = key.into();
        ensure!(!key.is_empty(), "API key is empty");
        let base = base.into();
        validate_url(&base)?;
        let base = base.trim_end_matches('/');
        let endpoint = if base.ends_with("/v1") {
            format!("{base}/decisions")
        } else {
            format!("{base}/v1/decisions")
        };
        Ok(Self {
            client: http_client()?,
            key,
            endpoint,
        })
    }

    pub fn body(request: &DecisionRequest) -> Value {
        let questions: Vec<Value> = request
            .questions
            .iter()
            .map(|question| {
                let mut value =
                    json!({"name": question.name, "instructions": question.instructions});
                match &question.kind {
                    QuestionKind::Predicate => value["type"] = json!("predicate"),
                    QuestionKind::Choice { choices } => {
                        value["type"] = json!("choice");
                        value["choices"] = json!(choices);
                    }
                    QuestionKind::Score { levels } => {
                        value["type"] = json!("score");
                        value["levels"] = json!(levels);
                    }
                }
                value
            })
            .collect();
        json!({"model": request.model, "input": request.input, "questions": questions})
    }

    fn parse(request: &DecisionRequest, payload: &Value) -> Result<DecisionResponse> {
        let raw = payload["answers"]
            .as_array()
            .ok_or_else(|| anyhow!("Missing decision answers"))?;
        ensure!(
            raw.len() == request.questions.len(),
            "Decision answers do not match questions"
        );
        let answers = request
            .questions
            .iter()
            .map(|question| {
                let answer = raw
                    .iter()
                    .find(|answer| answer["name"] == question.name)
                    .ok_or_else(|| anyhow!("Missing decision answer"))?;
                let kind = if answer["type"] == "refusal"
                    || answer
                        .get("refusal")
                        .is_some_and(|refusal| !refusal.is_null() && refusal != false)
                {
                    AnswerKind::Refusal
                } else {
                    match &question.kind {
                        QuestionKind::Predicate => {
                            ensure!(answer["type"] == "predicate", "Invalid predicate answer");
                            let probability = answer["probability"]
                                .as_f64()
                                .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
                                .ok_or_else(|| anyhow!("Invalid predicate probability"))?;
                            AnswerKind::Predicate { probability }
                        }
                        QuestionKind::Choice { choices } => {
                            ensure!(answer["type"] == "choice", "Invalid choice answer");
                            let labels = choices
                                .iter()
                                .map(|choice| choice.value.clone())
                                .collect::<Vec<_>>();
                            let choice = answer["choice"]
                                .as_str()
                                .filter(|value| labels.iter().any(|label| label == value))
                                .ok_or_else(|| anyhow!("Invalid decision choice"))?
                                .into();
                            AnswerKind::Choice {
                                choice,
                                probabilities: distribution(&answer["probabilities"], &labels)?,
                            }
                        }
                        QuestionKind::Score { levels } => {
                            ensure!(answer["type"] == "score", "Invalid score answer");
                            let labels = levels
                                .iter()
                                .map(|level| level.label.clone())
                                .collect::<Vec<_>>();
                            let score = answer["score"]
                                .as_f64()
                                .filter(|value| {
                                    value.is_finite()
                                        && (0.0..=levels.len().saturating_sub(1) as f64)
                                            .contains(value)
                                })
                                .ok_or_else(|| anyhow!("Invalid decision score"))?;
                            AnswerKind::Score {
                                score,
                                probabilities: distribution(&answer["probabilities"], &labels)?,
                            }
                        }
                    }
                };
                Ok(Answer {
                    name: question.name.clone(),
                    kind,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(DecisionResponse {
            answers,
            model: payload["model"].as_str().unwrap_or(&request.model).into(),
            usage: decision_usage(payload),
        })
    }
}

#[async_trait]
impl DecisionProvider for OpenAiDecisions {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        let mut meter = super::super::PhysicalRequest::new("openai", &request.model);
        let mut reported_usage = None;
        let result: Result<DecisionResponse> = async {
            let payload = post_json(
                &self.client,
                &self.endpoint,
                &self.key,
                &Self::body(&request),
                "x-session-id",
                request.session_id.as_deref().unwrap_or(""),
                cancellation,
            )
            .await?;
            reported_usage = payload
                .get("usage")
                .is_some_and(Value::is_object)
                .then(|| physical_usage(&payload));
            metered_parse(Self::parse(&request, &payload), decision_usage(&payload))
        }
        .await;
        let usage = reported_usage.or_else(|| match &result {
            Ok(response) => Some(bubblepaw_core::Usage::from(response.usage.clone())),
            Err(error) => {
                bubblepaw_core::ProviderError::of(error).and_then(|error| error.usage.clone())
            }
        });
        meter.finish(usage.as_ref(), result.is_err());
        result
    }
}
