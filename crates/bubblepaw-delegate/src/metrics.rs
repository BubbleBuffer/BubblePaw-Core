//! Attempt metrics from what the harness already reports: the live event stream the
//! host subscribes to, the existing observation records (the same ones the JSONL trace
//! writes), stored messages and context rows. Nothing here decides acceptance.
#[path = "metrics_helpers.rs"]
mod metrics_helpers;

pub use metrics_helpers::{Collector, Observed, recorded_execs};

use super::checks::CheckResult;
use super::diff::DiffStat;
use super::pricing::TokenClasses;
use super::report::FinalReport;
use bubblepaw_core::{Message, ObservationRecord, Usage};
use chrono::{DateTime, Utc};
use metrics_helpers::{percentile, route_origin, same_command};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// One provider request of the worker turn.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CallRow {
    pub seq: usize,
    pub model: String,
    pub provider_route: Option<String>,
    /// Not recorded by any provider today.
    pub account: Option<String>,
    pub fallback_reason: Option<String>,
    pub tokens: Option<TokenClasses>,
    pub ttft_ms: Option<u64>,
    pub generation_ms: Option<u64>,
    pub tokens_per_s: Option<f64>,
    /// ok, fallback, error or cancelled.
    pub outcome: String,
    /// Prompt-cache accounting; None when the call carried none.
    pub expected_cacheable_tokens: Option<u64>,
    pub unexplained_miss_tokens: Option<u64>,
    /// Main-loop prefix break reason, or None when the prefix extended.
    pub prefix_break: Option<String>,
    /// Serialized request body size, from the matching `model_started`.
    pub wire_bytes: Option<u64>,
    #[serde(skip)]
    pub at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Reliability {
    pub provider_errors: u64,
    /// Provider adapters retry internally without reporting a count.
    pub retries: Option<u64>,
    pub fallbacks: Option<u64>,
    /// Not distinguished from other provider errors in what is recorded.
    pub rate_limits: Option<u64>,
    pub timeouts: Option<u64>,
    pub unknown_effects: u64,
    pub no_final_report: bool,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct AttemptMetrics {
    pub call_count: usize,
    pub cache_hit_ratio: Option<f64>,
    pub tps: Vec<f64>,
    pub median_tps: Option<f64>,
    pub p90_tps: Option<f64>,
    pub model_ms: Option<u64>,
    pub tool_ms: Option<u64>,
    pub tool_calls_by_name: BTreeMap<String, u64>,
    pub tool_errors: u64,
    pub malformed_calls: u64,
    pub repeated_calls: u64,
    pub done_without_check: bool,
    pub tokens_to_first_pass: Option<u64>,
    pub ms_to_first_pass: Option<u64>,
    pub lcm_gathers: Option<u64>,
    /// Applies overwrite one context view row; rejected summaries are not recorded.
    pub lcm_applies: Option<u64>,
    pub lcm_rejected: Option<u64>,
    pub files_changed: Option<u64>,
    pub lines_added: Option<u64>,
    pub lines_removed: Option<u64>,
    pub reliability: Reliability,
    /// Observation records lost to the in-memory bound.
    pub dropped_records: u64,
    /// Main-loop prefix breaks the harness did not declare.
    pub undeclared_busts: u64,
    /// Sum of unexplained cache misses over the calls that reported one (nulls skipped);
    /// None when no call reported one.
    pub unexplained_miss_tokens: Option<u64>,
}

pub struct Input<'a> {
    pub started_at: DateTime<Utc>,
    pub messages: &'a [Message],
    pub observed: &'a Observed,
    pub records: &'a [ObservationRecord],
    pub dropped_records: u64,
    pub checks: &'a [CheckResult],
    pub assignment_checks: &'a [String],
    pub report: Option<&'a FinalReport>,
    pub diff: Option<&'a DiffStat>,
    pub model: &'a str,
    pub model_phase: Duration,
    pub attempt_tokens: &'a TokenClasses,
    pub new_episodes: Option<u64>,
    pub unknown_effects: u64,
}

pub struct Collected {
    pub attempt: AttemptMetrics,
    pub calls: Vec<CallRow>,
}

pub fn collect(input: Input<'_>) -> Collected {
    let records = input.records;
    let route = route_origin(input.messages);
    // Model calls, paired with their start record by request id.
    let mut models = HashMap::<String, String>::new();
    let mut wire_sizes = HashMap::<String, u64>::new();
    let mut calls = Vec::new();
    let mut tool_nested = HashMap::<String, bool>::new();
    let mut attempt = AttemptMetrics {
        dropped_records: input.dropped_records,
        ..Default::default()
    };
    let mut model_ms = None::<u64>;
    let mut tool_ms = None::<u64>;
    let mut fallbacks = 0u64;
    for record in records {
        let metrics = &record.metrics;
        let at = DateTime::parse_from_rfc3339(&record.created_at)
            .ok()
            .map(|t| t.with_timezone(&Utc));
        let elapsed = metrics.get("elapsed_ms").and_then(Value::as_u64);
        match record.kind.as_str() {
            "model_started" => {
                if let (Some(id), Some(model)) = (
                    &record.scope.model_request_id,
                    metrics.get("model").and_then(Value::as_str),
                ) {
                    models.insert(id.clone(), model.to_owned());
                }
                if let (Some(id), Some(bytes)) = (
                    &record.scope.model_request_id,
                    metrics.get("wire_bytes").and_then(Value::as_u64),
                ) {
                    wire_sizes.insert(id.clone(), bytes);
                }
            }
            "model_finished" | "model_failed" => {
                let model = record
                    .scope
                    .model_request_id
                    .as_ref()
                    .and_then(|id| models.get(id).cloned())
                    .unwrap_or_else(|| input.model.to_owned());
                let tokens = metrics
                    .get("usage")
                    .and_then(|u| serde_json::from_value::<Usage>(u.clone()).ok())
                    .map(|u| TokenClasses::from(&u));
                let ttft = metrics.get("first_text_ms").and_then(Value::as_u64);
                let generation = elapsed.map(|e| e.saturating_sub(ttft.unwrap_or(0)));
                let tps = match (tokens, generation) {
                    (Some(t), Some(g)) if g > 0 && t.output > 0 => {
                        Some(t.output as f64 * 1000.0 / g as f64)
                    }
                    _ => None,
                };
                let fallback = metrics.get("fallback_from").map(|from| {
                    let reasons = metrics
                        .get("fallback_reasons")
                        .cloned()
                        .unwrap_or(Value::Null);
                    format!("from {from}: {reasons}")
                });
                let outcome = if record.kind == "model_failed" {
                    match metrics.get("error_category").and_then(Value::as_str) {
                        Some("cancelled") => "cancelled",
                        _ => {
                            attempt.reliability.provider_errors += 1;
                            "error"
                        }
                    }
                } else if fallback.is_some() {
                    fallbacks += 1;
                    "fallback"
                } else {
                    "ok"
                };
                if let Some(e) = elapsed {
                    *model_ms.get_or_insert(0) += e;
                }
                // The cache group names the route that answered; the route origin is the fallback.
                let provider_route = metrics
                    .get("cache_group")
                    .filter(|g| g.is_object())
                    .and_then(|g| {
                        let provider = g.get("provider")?.as_str().filter(|p| !p.is_empty())?;
                        Some(format!("{provider}/{}", g.get("model")?.as_str()?))
                    })
                    .or_else(|| route.clone());
                calls.push(CallRow {
                    seq: calls.len(),
                    model,
                    provider_route,
                    account: None,
                    fallback_reason: fallback,
                    tokens,
                    ttft_ms: ttft,
                    generation_ms: generation,
                    tokens_per_s: tps,
                    outcome: outcome.to_owned(),
                    expected_cacheable_tokens: metrics
                        .get("expected_cacheable_tokens")
                        .and_then(Value::as_u64),
                    unexplained_miss_tokens: metrics
                        .get("unexplained_miss_tokens")
                        .and_then(Value::as_u64),
                    prefix_break: metrics
                        .get("prefix_break")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    wire_bytes: record
                        .scope
                        .model_request_id
                        .as_ref()
                        .and_then(|id| wire_sizes.get(id).copied()),
                    at,
                });
            }
            "cache_bust" => {
                if metrics.get("declared").and_then(Value::as_bool) == Some(false) {
                    attempt.undeclared_busts += 1;
                }
            }
            "tool_started" => {
                if let Some(name) = metrics.get("tool").and_then(Value::as_str) {
                    *attempt
                        .tool_calls_by_name
                        .entry(name.to_owned())
                        .or_default() += 1;
                }
                if let Some(id) = &record.scope.call_id {
                    let nested = metrics
                        .get("nested")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    tool_nested.insert(id.clone(), nested);
                }
            }
            "tool_finished" | "tool_failed" => {
                let nested = record
                    .scope
                    .call_id
                    .as_ref()
                    .and_then(|id| tool_nested.get(id))
                    .copied()
                    .unwrap_or(false);
                // Nested calls run inside a top-level js cell; count time once.
                if !nested && let Some(e) = elapsed {
                    *tool_ms.get_or_insert(0) += e;
                }
                if record.kind == "tool_failed" {
                    attempt.tool_errors += 1;
                    if metrics.get("error_category").and_then(Value::as_str)
                        == Some("dispatch_error")
                    {
                        attempt.malformed_calls += 1;
                    }
                } else if metrics.get("is_error").and_then(Value::as_bool) == Some(true) {
                    attempt.tool_errors += 1;
                }
            }
            _ => {}
        }
    }
    attempt.call_count = calls.len();
    let unexplained: Vec<u64> = calls
        .iter()
        .filter_map(|c| c.unexplained_miss_tokens)
        .collect();
    attempt.unexplained_miss_tokens = (!unexplained.is_empty()).then(|| unexplained.iter().sum());
    attempt.model_ms = model_ms;
    attempt.tool_ms = tool_ms;
    attempt.reliability.fallbacks = (!calls.is_empty()).then_some(fallbacks);
    let mut tps: Vec<f64> = calls.iter().filter_map(|c| c.tokens_per_s).collect();
    tps.sort_by(f64::total_cmp);
    attempt.median_tps = percentile(&tps, 0.5);
    attempt.p90_tps = percentile(&tps, 0.9);
    attempt.tps = tps;
    let tokens = input.attempt_tokens;
    attempt.cache_hit_ratio =
        (tokens.input() > 0).then(|| tokens.cache_read as f64 / tokens.input() as f64);

    // Repeated identical calls; polling the same handle is how waiting works.
    let mut seen = HashMap::<(String, String), u64>::new();
    for call in &input.observed.started {
        if matches!(call.name.as_str(), "poll" | "wait" | "jobs") {
            continue;
        }
        let count = seen
            .entry((call.name.clone(), call.arguments.to_string()))
            .or_default();
        if *count > 0 {
            attempt.repeated_calls += 1;
        }
        *count += 1;
    }

    let execs = input.observed.execs();
    let is_check = |command: &str| {
        if input.assignment_checks.is_empty() {
            true
        } else {
            input
                .assignment_checks
                .iter()
                .any(|check| same_command(check, command))
        }
    };
    attempt.done_without_check = input.report.is_some_and(|r| r.status == "done")
        && !execs.iter().any(|(exec, _)| is_check(&exec.command));

    // First passing check: a worker exec of an acceptance check, else the harness run.
    let worker_pass = if input.assignment_checks.is_empty() {
        None
    } else {
        execs
            .iter()
            .filter(|(exec, _)| exec.exit_code == Some(0) && is_check(&exec.command))
            .filter_map(|(_, at)| *at)
            .min()
    };
    if let Some(at) = worker_pass {
        attempt.ms_to_first_pass = Some((at - input.started_at).num_milliseconds().max(0) as u64);
        attempt.tokens_to_first_pass = calls.iter().all(|c| c.tokens.is_some()).then(|| {
            calls
                .iter()
                .filter(|c| c.at.is_none_or(|t| t <= at))
                .filter_map(|c| c.tokens.map(|t| t.input() + t.output))
                .sum()
        });
    } else if let Some(index) = input.checks.iter().position(CheckResult::passed) {
        let check_ms: u64 = input.checks[..=index].iter().map(|c| c.duration_ms).sum();
        attempt.ms_to_first_pass = Some(input.model_phase.as_millis() as u64 + check_ms);
        attempt.tokens_to_first_pass = Some(tokens.input() + tokens.output);
    }

    attempt.lcm_gathers = input.new_episodes;
    if let Some(diff) = input.diff {
        attempt.files_changed = Some(diff.files.len() as u64);
        attempt.lines_added = Some(diff.added);
        attempt.lines_removed = Some(diff.removed);
    }
    attempt.reliability.unknown_effects = input.unknown_effects;
    attempt.reliability.no_final_report = input.report.is_none();
    Collected { attempt, calls }
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
