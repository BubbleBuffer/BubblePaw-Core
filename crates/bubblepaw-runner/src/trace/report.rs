use anyhow::{Result, ensure};
use bubblepaw_core::ObservationRecord;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use super::writer::rotation;

/// Prompt-cache totals for one provider/model, from records that carry `cache_group`.
/// Null numbers count as zero.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CacheAggregate {
    /// Model requests with cache accounting (main-loop and episode calls).
    pub requests: u64,
    pub input_tokens: u64,
    pub measured_cache_read_tokens: u64,
    pub expected_cacheable_tokens: u64,
    pub unexplained_miss_tokens: u64,
    /// Main-loop prefix breaks the harness declared, from `cache_bust` records.
    pub declared_busts: u64,
    /// Prefix breaks the harness did not declare, from `cache_bust` records.
    pub undeclared_busts: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TraceReport {
    pub records: u64,
    pub model_calls: u64,
    pub model_errors: u64,
    pub preparation_errors: u64,
    pub run_errors: u64,
    pub tool_errors: u64,
    /// Per result observation, so repeated polls can count the same process exit again.
    pub process_observations: u64,
    pub process_nonzero_exits: u64,
    pub process_statuses: BTreeMap<String, u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_calls_without_usage: u64,
    pub model_latency_ms: u64,
    pub tool_latency_ms: u64,
    pub first_text_latency_ms: u64,
    pub first_text_observations: u64,
    pub tool_calls: BTreeMap<String, u64>,
    pub calls_per_execution: BTreeMap<String, u64>,
    pub command_kinds: BTreeMap<String, u64>,
    pub command_errors: BTreeMap<String, u64>,
    pub program_attempts: BTreeMap<String, u64>,
    pub completed_program_calls: BTreeMap<String, u64>,
    pub script_prefixes: BTreeMap<String, u64>,
    pub execution_statuses: BTreeMap<String, u64>,
    pub execution_errors: u64,
    pub outputs: u64,
    pub accepted_inputs: BTreeMap<String, u64>,
    pub cancel_intents: u64,
    pub template_parts: u64,
    pub template_values: u64,
    pub repeated_inputs: BTreeMap<String, u64>,
    pub labels: BTreeMap<String, u64>,
    pub dropped_records: u64,
    pub write_errors: u64,
    pub rotations: u64,
    pub retention_evictions: u64,
    pub incomplete_calls: u64,
    pub malformed_records: u64,
    /// Prompt-cache accounting keyed "provider/model" (the model alone when the provider is empty).
    pub cache: BTreeMap<String, CacheAggregate>,
}

/// Provider/model key; the model name alone when the provider is unknown.
fn cache_key(provider: &str, model: &str) -> String {
    if provider.is_empty() {
        model.to_owned()
    } else {
        format!("{provider}/{model}")
    }
}

/// Add one request's cache numbers from its `cache_group` and metrics.
fn add_cache_request(report: &mut TraceReport, group: &Value, metrics: &Value) {
    let key = cache_key(
        group["provider"].as_str().unwrap_or(""),
        group["model"].as_str().unwrap_or(""),
    );
    let entry = report.cache.entry(key).or_default();
    entry.requests += 1;
    entry.input_tokens += metrics["usage"]["input_tokens"].as_u64().unwrap_or(0);
    entry.measured_cache_read_tokens += metrics["measured_cache_read_tokens"].as_u64().unwrap_or(0);
    entry.expected_cacheable_tokens += metrics["expected_cacheable_tokens"].as_u64().unwrap_or(0);
    entry.unexplained_miss_tokens += metrics["unexplained_miss_tokens"].as_u64().unwrap_or(0);
}

/// Aggregate a bounded rotation set. Repeats mean exact serialized inputs, not semantic equivalence.
pub fn read_report(path: impl AsRef<Path>) -> Result<TraceReport> {
    let path = path.as_ref();
    let mut files: Vec<_> = (1..16)
        .rev()
        .map(|i| rotation(path, i))
        .filter(|p| p.is_file())
        .collect();
    if path.exists() {
        files.push(path.to_path_buf());
    }
    ensure!(!files.is_empty(), "No trace files found");
    let mut report = TraceReport::default();
    let mut fingerprints = BTreeMap::<String, u64>::new();
    let mut pending = BTreeMap::<String, (String, Option<String>)>::new();
    let mut gaps = BTreeMap::<String, (u64, u64, u64, u64)>::new();
    for file in files {
        for line in BufReader::new(File::open(file)?).lines() {
            let line = line?;
            let envelope: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => {
                    report.malformed_records += 1;
                    continue;
                }
            };
            let trace_id = envelope["trace_id"].as_str().unwrap_or("");
            let record: ObservationRecord = match serde_json::from_value(envelope["record"].clone())
            {
                Ok(v) => v,
                Err(_) => {
                    report.malformed_records += 1;
                    continue;
                }
            };
            report.records += 1;
            *report
                .labels
                .entry(envelope["label"].as_str().unwrap_or("").into())
                .or_default() += 1;
            let metrics = &record.metrics;
            let call = format!(
                "{}:{}",
                trace_id,
                record.scope.call_id.as_deref().unwrap_or("")
            );
            match record.kind.as_str() {
                "model_started" => {
                    report.model_calls += 1;
                }
                "model_failed" => {
                    report.model_errors += 1;
                    report.model_calls_without_usage += 1;
                }
                "model_prepare_failed" => {
                    report.preparation_errors += 1;
                }
                "run_failed" => {
                    report.run_errors += 1;
                }
                "model_finished" => {
                    report.model_latency_ms += metrics["elapsed_ms"].as_u64().unwrap_or(0);
                    if let Some(first) = metrics["first_text_ms"].as_u64() {
                        report.first_text_latency_ms += first;
                        report.first_text_observations += 1;
                    }
                    if metrics["usage"].is_object() {
                        report.input_tokens +=
                            metrics["usage"]["input_tokens"].as_u64().unwrap_or(0);
                        report.output_tokens +=
                            metrics["usage"]["output_tokens"].as_u64().unwrap_or(0);
                    } else {
                        report.model_calls_without_usage += 1;
                    }
                    if metrics["cache_group"].is_object() {
                        add_cache_request(&mut report, &metrics["cache_group"], metrics);
                    }
                }
                "runtime_info"
                    if metrics["event"] == "episode_model_call"
                        && metrics["cache_group"].is_object() =>
                {
                    add_cache_request(&mut report, &metrics["cache_group"], metrics);
                }
                "cache_bust" => {
                    let key = cache_key(
                        metrics["provider"].as_str().unwrap_or(""),
                        metrics["model"].as_str().unwrap_or(""),
                    );
                    let entry = report.cache.entry(key).or_default();
                    match metrics["declared"].as_bool() {
                        Some(true) => entry.declared_busts += 1,
                        Some(false) => entry.undeclared_busts += 1,
                        None => {}
                    }
                }
                "tool_started" => {
                    let tool = metrics["tool"].as_str().unwrap_or("unknown");
                    *report.tool_calls.entry(tool.into()).or_default() += 1;
                    if let Some(execution) = &record.scope.execution_id {
                        *report
                            .calls_per_execution
                            .entry(execution.clone())
                            .or_default() += 1;
                    }
                    let fingerprint = metrics["input_fingerprint"].as_str().unwrap_or("");
                    *fingerprints
                        .entry(format!("{tool}:{fingerprint}"))
                        .or_default() += 1;
                    let kind = metrics["command_kind"].as_str().unwrap_or("none");
                    if kind != "none" {
                        *report.command_kinds.entry(kind.into()).or_default() += 1;
                    }
                    let program = metrics["program_name"].as_str().map(str::to_string);
                    if let Some(program) = &program {
                        *report.program_attempts.entry(program.clone()).or_default() += 1;
                    }
                    if let Some(prefix) = metrics["script_prefix"].as_str() {
                        *report.script_prefixes.entry(prefix.into()).or_default() += 1;
                    }
                    report.template_parts += metrics["template_parts"].as_u64().unwrap_or(0);
                    report.template_values += metrics["template_values"].as_u64().unwrap_or(0);
                    pending.insert(call, (kind.into(), program));
                }
                "tool_finished" => {
                    let started = pending.remove(&call);
                    report.tool_latency_ms += metrics["elapsed_ms"].as_u64().unwrap_or(0);
                    if let Some(process) = metrics["process"].as_object() {
                        report.process_observations += 1;
                        if process
                            .get("exit_code")
                            .and_then(Value::as_i64)
                            .is_some_and(|code| code != 0)
                        {
                            report.process_nonzero_exits += 1;
                        }
                        if let Some(status) = process.get("status").and_then(Value::as_str) {
                            *report.process_statuses.entry(status.into()).or_default() += 1;
                        }
                    }
                    if metrics["is_error"].as_bool() == Some(true) {
                        report.tool_errors += 1;
                        if let Some((kind, _)) = started
                            && kind != "none"
                        {
                            *report.command_errors.entry(kind).or_default() += 1;
                        }
                    } else if let Some((_, Some(program))) = started {
                        *report.completed_program_calls.entry(program).or_default() += 1;
                    }
                }
                "tool_failed" => {
                    if let Some((kind, _)) = pending.remove(&call)
                        && kind != "none"
                    {
                        *report.command_errors.entry(kind).or_default() += 1;
                    }
                    report.tool_latency_ms += metrics["elapsed_ms"].as_u64().unwrap_or(0);
                    report.tool_errors += 1;
                }
                "output_emitted" => {
                    report.outputs += 1;
                    if metrics["output_type"] == "execution"
                        && let Some(status) = metrics["status"].as_str()
                    {
                        *report.execution_statuses.entry(status.into()).or_default() += 1;
                        if status == "failed" {
                            report.execution_errors += 1;
                        }
                    }
                }
                "input_accepted" => {
                    *report
                        .accepted_inputs
                        .entry(metrics["input_kind"].as_str().unwrap_or("unknown").into())
                        .or_default() += 1;
                }
                "cancel_intent" => {
                    report.cancel_intents += 1;
                }
                "trace_status" => {
                    gaps.insert(
                        trace_id.into(),
                        (
                            metrics["dropped"].as_u64().unwrap_or(0),
                            metrics["write_errors"].as_u64().unwrap_or(0),
                            metrics["rotations"].as_u64().unwrap_or(0),
                            metrics["retention_evictions"].as_u64().unwrap_or(0),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
    report.incomplete_calls = pending.len() as u64;
    report.repeated_inputs = fingerprints
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .collect();
    report.dropped_records = gaps.values().map(|(d, _, _, _)| d).sum();
    report.write_errors = gaps.values().map(|(_, e, _, _)| e).sum();
    report.rotations = gaps.values().map(|(_, _, r, _)| r).sum();
    report.retention_evictions = gaps.values().map(|(_, _, _, e)| e).sum();
    Ok(report)
}
