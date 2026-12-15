use super::metered_error;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{
    Answer, AnswerKind, CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse,
    DecisionUsage, Provider, QuestionKind,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub struct LlmDecisions {
    provider: Arc<dyn Provider>,
    context_route: crate::context_routes::ContextRoute,
}

impl LlmDecisions {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            context_route: Default::default(),
        }
    }

    pub fn prompt(request: &DecisionRequest) -> Result<String> {
        if let [question] = request.questions.as_slice()
            && question.name == "choice"
            && let QuestionKind::Choice { choices } = &question.kind
        {
            return Ok(format!(
                "{}\nReturn only JSON {{\"choice\":\"<option>\"}}.\nAllowed options: {}",
                question.instructions,
                serde_json::to_string(
                    &choices
                        .iter()
                        .map(|choice| &choice.value)
                        .collect::<Vec<_>>()
                )?
            ));
        }
        let mut prompt = String::from(
            "Answer each question using the supplied input. Return only a JSON object {name: value}, with exactly one entry per question. Predicates use true or false; choices use a choice value; scores use a level label. Use low reasoning.\n",
        );
        for question in &request.questions {
            let choices = match &question.kind {
                QuestionKind::Predicate => json!([true, false]),
                QuestionKind::Choice { choices } => json!(choices),
                QuestionKind::Score { levels } => json!(levels),
            };
            prompt.push_str(&format!(
                "{}: {}\nAllowed answers: {}\n",
                question.name, question.instructions, choices
            ));
        }
        Ok(prompt)
    }

    fn answers(request: &DecisionRequest, text: &str) -> Vec<Answer> {
        let object = serde_json::from_str::<Value>(text).ok().filter(|value| {
            value
                .as_object()
                .is_some_and(|object| object.len() == request.questions.len())
        });
        request
            .questions
            .iter()
            .map(|question| {
                let value = object
                    .as_ref()
                    .and_then(|object| object.get(&question.name));
                let kind = match &question.kind {
                    QuestionKind::Predicate => {
                        value
                            .and_then(Value::as_bool)
                            .map(|value| AnswerKind::Predicate {
                                probability: if value { 1.0 } else { 0.0 },
                            })
                    }
                    QuestionKind::Choice { choices } => value
                        .and_then(Value::as_str)
                        .filter(|value| choices.iter().any(|choice| choice.value == *value))
                        .map(|value| AnswerKind::Choice {
                            choice: value.into(),
                            probabilities: choices
                                .iter()
                                .map(|choice| {
                                    (
                                        choice.value.clone(),
                                        if choice.value == value { 1.0 } else { 0.0 },
                                    )
                                })
                                .collect(),
                        }),
                    QuestionKind::Score { levels } => value
                        .and_then(Value::as_str)
                        .and_then(|value| {
                            levels
                                .iter()
                                .position(|level| level.label == value)
                                .map(|index| (value, index))
                        })
                        .map(|(value, index)| AnswerKind::Score {
                            score: index as f64,
                            probabilities: levels
                                .iter()
                                .map(|level| {
                                    (
                                        level.label.clone(),
                                        if level.label == value { 1.0 } else { 0.0 },
                                    )
                                })
                                .collect(),
                        }),
                }
                .unwrap_or(AnswerKind::Refusal);
                Answer {
                    name: question.name.clone(),
                    kind,
                }
            })
            .collect()
    }

    pub async fn decide_with_reasoning(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<(DecisionResponse, Option<String>)> {
        Self::decide_using(
            self.provider.as_ref(),
            request,
            cancellation,
            None,
            &self.context_route,
        )
        .await
    }

    pub(crate) async fn decide_using(
        provider: &dyn Provider,
        request: DecisionRequest,
        cancellation: CancellationToken,
        reported_model: Option<&str>,
        context_route: &crate::context_routes::ContextRoute,
    ) -> Result<(DecisionResponse, Option<String>)> {
        let session = request.session_id.as_deref().unwrap_or_default();
        let kind = Self::context_kind(&request);
        let route = context_route.inherited();
        let model_request = route.build_side(Self::model_request(&request)?, session, &kind, None);
        let response = provider
            .generate_decision(model_request, Arc::new(|_| {}), cancellation)
            .await?;
        route.finish_response(session, &kind, &request.model, &response);
        if !response.tool_calls.is_empty() {
            return Err(metered_error(
                anyhow!("Decision model returned a tool call with tools disabled"),
                response
                    .usage
                    .as_ref()
                    .map(DecisionUsage::from)
                    .unwrap_or_default(),
            ));
        }
        let reasoning = super::super::ProviderRegistry::reply_reasoning(&response);
        Ok((
            DecisionResponse {
                answers: Self::answers(&request, &response.text),
                model: super::super::ProviderRegistry::selected_model(&response)
                    .and_then(|route| route.split_once('/').map(|(_, model)| model))
                    .unwrap_or_else(|| reported_model.unwrap_or(&request.model))
                    .to_owned(),
                usage: response.usage.map(DecisionUsage::from).unwrap_or_default(),
            },
            reasoning,
        ))
    }
}

#[async_trait]
impl DecisionProvider for LlmDecisions {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        self.decide_with_reasoning(request, cancellation)
            .await
            .map(|(response, _)| response)
    }
}
