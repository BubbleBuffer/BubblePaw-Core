use crate::report::RecordedExec;
use bubblepaw_core::{
    EventKind, HarnessEvent, Message, Observation, ObservationMode, ObservationRecord,
    ObservationSink,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Records kept in memory per process; later ones are counted as dropped.
const RECORD_LIMIT: usize = 200_000;

/// An observation sink that keeps records for delegate metrics and forwards each
/// record to an optional inner sink, such as the user's JSONL trace.
pub struct Collector {
    records: Mutex<Vec<ObservationRecord>>,
    dropped: std::sync::atomic::AtomicU64,
    inner: Option<Observation>,
}
impl Collector {
    pub fn new(inner: Option<Observation>) -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            dropped: Default::default(),
            inner,
        })
    }
    /// The observation to give the harness. A forwarded trace keeps its own mode.
    pub fn observation(self: &Arc<Self>) -> Observation {
        Observation {
            sink: self.clone(),
            mode: self
                .inner
                .as_ref()
                .map_or(ObservationMode::Metadata, |o| o.mode),
            max_payload_bytes: self.inner.as_ref().map_or(0, |o| o.max_payload_bytes),
        }
    }
    /// Remove and return the records of one session collected so far.
    pub fn take(&self, session_id: &str) -> Vec<ObservationRecord> {
        let mut records = self.records.lock().unwrap();
        let (mine, rest) = std::mem::take(&mut *records)
            .into_iter()
            .partition(|r| r.scope.session_id == session_id);
        *records = rest;
        mine
    }
    pub fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }
}
impl ObservationSink for Collector {
    fn record(&self, record: ObservationRecord) {
        if let Some(inner) = &self.inner {
            inner.sink.record(record.clone());
        }
        let mut records = self.records.lock().unwrap();
        if records.len() < RECORD_LIMIT {
            records.push(record);
        } else {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Started {
    id: String,
    pub(super) name: String,
    pub(super) arguments: Value,
}

/// Tool activity seen on the live event stream during one attempt, including the
/// transient nested calls a `js` cell makes.
#[derive(Debug, Default)]
pub struct Observed {
    pub(super) started: Vec<Started>,
    finished: HashMap<String, (Value, bool, DateTime<Utc>)>,
    /// Final events after which the stream has nothing more for this attempt.
    pub settled: bool,
    /// Events missed because the subscriber fell behind the broadcast buffer.
    pub lagged: u64,
}
impl Observed {
    pub fn push(&mut self, at: DateTime<Utc>, event: &HarnessEvent) {
        match &event.kind {
            EventKind::ToolStarted { call } => self.started.push(Started {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            }),
            EventKind::ToolFinished {
                call_id, result, ..
            } => {
                // A native exec reads as plain text and carries its facts in details.
                let content = result.details.clone().unwrap_or_else(|| {
                    serde_json::from_str(&result.body())
                        .unwrap_or_else(|_| Value::String(result.owned_text()))
                });
                self.finished
                    .insert(call_id.clone(), (content, result.is_error, at));
            }
            EventKind::SessionSettled {} => self.settled = true,
            _ => {}
        }
    }

    /// Exec commands in call order, with exit codes from the exec result or a later
    /// poll or wait of the same handle.
    pub fn execs(&self) -> Vec<(RecordedExec, Option<DateTime<Utc>>)> {
        let mut execs: Vec<(RecordedExec, Option<DateTime<Utc>>)> = Vec::new();
        let mut handles = HashMap::<String, usize>::new();
        for call in &self.started {
            let finished = self.finished.get(&call.id);
            if call.name == "exec" {
                let Some(command) = command_text(&call.arguments) else {
                    continue;
                };
                let index = execs.len();
                execs.push((
                    RecordedExec {
                        command,
                        exit_code: None,
                    },
                    None,
                ));
                if let Some((content, _, at)) = finished {
                    if let Some(handle) = content.get("handle").and_then(Value::as_str) {
                        handles.insert(handle.to_owned(), index);
                    }
                    if let Some(code) = exit_code(content) {
                        execs[index] = (
                            RecordedExec {
                                exit_code: Some(code),
                                ..execs[index].0.clone()
                            },
                            Some(*at),
                        );
                    }
                }
            } else if matches!(call.name.as_str(), "poll" | "wait")
                && let Some((content, _, at)) = finished
            {
                let mut results = Vec::new();
                collect_handles(content, &mut results);
                for (handle, code) in results {
                    if let Some(&index) = handles.get(&handle) {
                        execs[index].0.exit_code = Some(code);
                        execs[index].1 = Some(*at);
                    }
                }
            }
        }
        execs
    }
}

fn command_text(arguments: &Value) -> Option<String> {
    match arguments.get("command")? {
        Value::String(command) => Some(command.clone()),
        Value::Object(template) => {
            let parts = template.get("parts")?.as_array()?;
            let values = template.get("values")?.as_array()?;
            let mut text = String::new();
            for (index, part) in parts.iter().enumerate() {
                text.push_str(part.as_str()?);
                if let Some(value) = values.get(index) {
                    text.push_str(value.as_str()?);
                }
            }
            Some(text)
        }
        _ => None,
    }
}
fn exit_code(content: &Value) -> Option<i64> {
    content.get("exitCode").and_then(Value::as_i64)
}
fn collect_handles(value: &Value, out: &mut Vec<(String, i64)>) {
    match value {
        Value::Object(map) => {
            if let (Some(handle), Some(code)) = (
                map.get("handle").and_then(Value::as_str),
                map.get("exitCode").and_then(Value::as_i64),
            ) {
                out.push((handle.to_owned(), code));
            }
            map.values().for_each(|v| collect_handles(v, out));
        }
        Value::Array(values) => values.iter().for_each(|v| collect_handles(v, out)),
        _ => {}
    }
}

/// Exec commands recorded for an attempt, for false-green detection.
pub fn recorded_execs(observed: &Observed) -> Vec<RecordedExec> {
    observed.execs().into_iter().map(|(exec, _)| exec).collect()
}

pub(super) fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p * (sorted.len() - 1) as f64).round() as usize;
    Some(sorted[rank.min(sorted.len() - 1)])
}

pub(super) fn same_command(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

pub(super) fn route_origin(messages: &[Message]) -> Option<String> {
    let mut routes = messages.iter().filter_map(|m| {
        m.provider_state
            .as_ref()?
            .get("_bubblepaw_route_origin")?
            .get("provider")?
            .as_str()
            .map(str::to_owned)
    });
    let first = routes.next()?;
    routes.all(|r| r == first).then_some(first)
}
