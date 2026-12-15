//! Decision adapters make exactly one provider call. Roles own sampling and retry.
use super::{cancelled, classify, validate_url};
use anyhow::{Result, anyhow, ensure};
use bubblepaw_core::CancellationToken;
use bubblepaw_core::{DecisionResponse, DecisionUsage, ProviderErrorKind};
use serde_json::{Map, Value};
use std::time::Duration;

#[path = "../decisions_http.rs"]
mod http;
#[path = "../decision_request.rs"]
mod request_assembly;

mod llm;
mod openai;
mod openrouter;

pub(super) use http::post_json;
pub use llm::LlmDecisions;
pub use openai::OpenAiDecisions;
pub use openrouter::{OpenCodeDecisions, OpenRouterDecisions};

pub(super) fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

#[derive(Debug)]
struct DecisionParseError {
    message: String,
    usage: DecisionUsage,
}

impl std::fmt::Display for DecisionParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DecisionParseError {}

/// The usage a failed decision attempt billed: its decision metadata, or the
/// facts an adapter attached to the error it raised.
pub fn decision_error_usage(error: &anyhow::Error) -> Option<DecisionUsage> {
    if let Some(error) = error.downcast_ref::<DecisionParseError>() {
        return Some(error.usage.clone());
    }
    error
        .downcast_ref::<bubblepaw_ai::adapter::MeteredModelError>()
        .map(|error| {
            error
                .usage
                .as_ref()
                .map(DecisionUsage::from)
                .unwrap_or_default()
        })
}

pub(crate) fn with_decision_usage(error: anyhow::Error, usage: DecisionUsage) -> anyhow::Error {
    let mut source = bubblepaw_core::ProviderError::of(&error)
        .cloned()
        .unwrap_or_else(|| {
            bubblepaw_core::ProviderError::new(ProviderErrorKind::Fatal, error.to_string())
        });
    source.usage = Some(usage.clone().into());
    let metadata = DecisionParseError {
        message: error.to_string(),
        usage,
    };
    error.context(source).context(metadata)
}

fn metered_parse(
    result: Result<DecisionResponse>,
    usage: DecisionUsage,
) -> Result<DecisionResponse> {
    result.map_err(|error| metered_error(error, usage))
}

pub(super) fn metered_error(error: anyhow::Error, usage: DecisionUsage) -> anyhow::Error {
    let model_usage = usage.clone().into();
    metered_error_parts(error, usage, Some(model_usage))
}

fn metered_error_parts(
    error: anyhow::Error,
    usage: DecisionUsage,
    model_usage: Option<bubblepaw_core::Usage>,
) -> anyhow::Error {
    let mut source =
        bubblepaw_core::ProviderError::new(ProviderErrorKind::Fatal, error.to_string());
    source.usage = model_usage;
    let metadata = DecisionParseError {
        message: error.to_string(),
        usage,
    };
    error.context(source).context(metadata)
}

/// Full usage of a decision body. Chat's parser reads the provider aliases,
/// including DeepSeek's prompt-cache hit/miss counts. The decision parser's
/// top-level names keep the precedence they had over those aliases.
fn physical_usage(payload: &Value) -> bubblepaw_core::Usage {
    let value = &payload["usage"];
    let (mut result, _) = bubblepaw_ai::adapter::chat_response_usage(payload);
    if let Some(tokens) = value["input_tokens"].as_u64() {
        result.input_tokens = tokens;
    }
    if let Some(tokens) = value["output_tokens"].as_u64() {
        result.output_tokens = tokens;
    }
    let nested_cache_read = value["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| value["input_tokens_details"]["cached_tokens"].as_u64());
    if nested_cache_read.is_none()
        && let Some(tokens) = value["cache_read_tokens"].as_u64()
    {
        result.cache_read_tokens = tokens;
    }
    let nested_cache_creation = value["prompt_tokens_details"]["cache_creation_tokens"]
        .as_u64()
        .or_else(|| value["input_tokens_details"]["cache_creation_tokens"].as_u64());
    if nested_cache_creation.is_none()
        && let Some(tokens) = value["cache_creation_tokens"].as_u64()
    {
        result.cache_creation_tokens = tokens;
    }
    result
}

/// What a decision response reports to its consumers: the full usage plus the
/// cost the endpoint reports, which `Usage` has no field for.
fn decision_usage(payload: &Value) -> DecisionUsage {
    let value = &payload["usage"];
    DecisionUsage {
        cost_usd: value["cost_usd"]
            .as_f64()
            .or_else(|| value["cost"].as_f64()),
        ..DecisionUsage::from(physical_usage(payload))
    }
}

fn distribution(value: &Value, labels: &[String]) -> Result<Vec<(String, f64)>> {
    ensure!(
        value
            .as_array()
            .is_none_or(|items| items.len() == labels.len()),
        "Decision probabilities do not match options"
    );
    let from_array = value.as_array().map(|items| {
        items
            .iter()
            .map(|item| {
                let label = item["label"]
                    .as_str()
                    .or_else(|| item["value"].as_str())
                    .ok_or_else(|| anyhow!("Invalid decision probability label"))?;
                Ok((label.to_owned(), item["probability"].clone()))
            })
            .collect::<Result<Map<String, Value>>>()
    });
    let object = match &from_array {
        Some(result) => result
            .as_ref()
            .map_err(|error| anyhow!(error.to_string()))?,
        None => value
            .as_object()
            .ok_or_else(|| anyhow!("Missing decision probabilities"))?,
    };
    ensure!(
        object.len() == labels.len(),
        "Decision probabilities do not match options"
    );
    let mut values = Vec::new();
    for label in labels {
        let p = object
            .get(label)
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
            .ok_or_else(|| anyhow!("Invalid decision probability"))?;
        values.push((label.clone(), p));
    }
    let sum: f64 = values.iter().map(|(_, p)| p).sum();
    ensure!(
        (sum - 1.0).abs() <= 1e-3,
        "Decision probabilities do not sum to one"
    );
    for (_, p) in &mut values {
        *p /= sum;
    }
    Ok(values)
}
