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
use serde_json::{Map, Value, json};

pub struct OpenRouterDecisions {
    client: reqwest::Client,
    key: String,
    endpoint: String,
}

/// OpenCode's System One transport shares Jev validation with OpenRouter, but
/// rejects a body `session_id`; session attribution is an HTTP header instead.
pub struct OpenCodeDecisions(OpenRouterDecisions);

impl OpenCodeDecisions {
    pub fn new(key: impl Into<String>, endpoint: impl Into<String>) -> Result<Self> {
        Ok(Self(OpenRouterDecisions::new(key, endpoint)?))
    }

    pub fn body(request: &DecisionRequest) -> Value {
        let mut body = OpenRouterDecisions::body(request);
        body.as_object_mut().unwrap().remove("session_id");
        body
    }
}

#[async_trait]
impl DecisionProvider for OpenCodeDecisions {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        let mut meter = super::super::PhysicalRequest::new("opencode", &request.model);
        let mut reported_usage = None;
        let result: Result<DecisionResponse> = async {
            let payload = post_json(
                &self.0.client,
                &self.0.endpoint,
                &self.0.key,
                &Self::body(&request),
                "x-opencode-session",
                request
                    .session_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .unwrap_or("bubblepaw-decisions"),
                cancellation,
            )
            .await?;
            reported_usage = payload
                .get("usage")
                .is_some_and(Value::is_object)
                .then(|| physical_usage(&payload));
            let mut response = metered_parse(
                OpenRouterDecisions::parse(&request, &payload),
                decision_usage(&payload),
            )?;
            response.model = payload["model"].as_str().unwrap().into();
            Ok(response)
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

impl OpenRouterDecisions {
    pub fn new(key: impl Into<String>, endpoint: impl Into<String>) -> Result<Self> {
        let key = key.into();
        ensure!(!key.is_empty(), "API key is empty");
        let endpoint = endpoint.into();
        validate_url(&endpoint)?;
        Ok(Self {
            client: http_client()?,
            key,
            endpoint,
        })
    }

    pub fn body(request: &DecisionRequest) -> Value {
        let questions: Map<String, Value> = request
            .questions
            .iter()
            .map(|question| {
                let criteria: Map<String, Value> = match &question.kind {
                    QuestionKind::Predicate => [("yes".into(), json!("Yes.")), ("no".into(), json!("No."))]
                        .into_iter()
                        .collect(),
                    QuestionKind::Choice { choices } => choices
                        .iter()
                        .map(|choice| (choice.value.clone(), json!(choice.description)))
                        .collect(),
                    QuestionKind::Score { levels } => levels
                        .iter()
                        .map(|level| (level.label.clone(), json!(level.description)))
                        .collect(),
                };
                (
                    question.name.clone(),
                    json!({"type": "choice", "instructions": question.instructions, "criteria": criteria}),
                )
            })
            .collect();
        let mut body =
            json!({"model": request.model, "state": request.input, "questions": questions});
        if let Some(session) = &request.session_id {
            body["session_id"] = json!(session);
        }
        body
    }

    fn parse(request: &DecisionRequest, payload: &Value) -> Result<DecisionResponse> {
        let model = payload["model"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing decision model"))?;
        ensure!(
            model == request.model || model.starts_with(&format!("{}-", request.model)),
            "Unexpected Jev response model"
        );
        let answers = request
            .questions
            .iter()
            .map(|question| {
                let answer = &payload["answers"][&question.name];
                if answer["type"] == "refusal" {
                    return Ok(Answer {
                        name: question.name.clone(),
                        kind: AnswerKind::Refusal,
                    });
                }
                ensure!(answer["type"] == "choice", "Invalid Jev choice");
                let labels: Vec<String> = match &question.kind {
                    QuestionKind::Predicate => vec!["yes".into(), "no".into()],
                    QuestionKind::Choice { choices } => {
                        choices.iter().map(|choice| choice.value.clone()).collect()
                    }
                    QuestionKind::Score { levels } => {
                        levels.iter().map(|level| level.label.clone()).collect()
                    }
                };
                let choice = answer["choice"]
                    .as_str()
                    .filter(|choice| labels.iter().any(|label| label == choice))
                    .ok_or_else(|| anyhow!("Invalid Jev choice"))?
                    .to_owned();
                let probabilities = distribution(&answer["probabilities"], &labels)?;
                let kind = match question.kind {
                    QuestionKind::Predicate => AnswerKind::Predicate {
                        probability: probabilities
                            .iter()
                            .find(|(label, _)| label == "yes")
                            .unwrap()
                            .1,
                    },
                    QuestionKind::Choice { .. } => AnswerKind::Choice {
                        choice,
                        probabilities,
                    },
                    QuestionKind::Score { .. } => AnswerKind::Score {
                        score: probabilities
                            .iter()
                            .enumerate()
                            .map(|(index, (_, p))| index as f64 * p)
                            .sum(),
                        probabilities,
                    },
                };
                Ok(Answer {
                    name: question.name.clone(),
                    kind,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(DecisionResponse {
            answers,
            model: request.model.clone(),
            usage: decision_usage(payload),
        })
    }
}

#[async_trait]
impl DecisionProvider for OpenRouterDecisions {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        let mut meter = super::super::PhysicalRequest::new("openrouter", &request.model);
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
