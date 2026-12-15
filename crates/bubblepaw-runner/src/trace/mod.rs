//! Opt-in local JSONL observations. This adapter never opens the canonical archive.
//! A path must have a single writer; use a separate path for concurrent runners.
use anyhow::{Context, Result, anyhow, ensure};
use bubblepaw_core::{
    Observation, ObservationMode, ObservationRecord, ObservationScope, ObservationSink,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod report;
#[cfg(test)]
mod tests;
mod writer;

pub use report::{CacheAggregate, TraceReport, read_report};
use writer::writer_loop;

#[derive(Clone, Debug)]
pub struct TraceConfig {
    pub path: PathBuf,
    pub mode: ObservationMode,
    pub label: String,
    pub queue_capacity: usize,
    pub max_record_bytes: usize,
    pub max_payload_bytes: usize,
    pub max_file_bytes: u64,
    /// Total files including the current file. Rotation names are PATH.1, PATH.2, ...
    pub retained_files: usize,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            path: "trace.jsonl".into(),
            mode: ObservationMode::Metadata,
            label: String::new(),
            queue_capacity: 256,
            max_record_bytes: 64 * 1024,
            max_payload_bytes: 32 * 1024,
            max_file_bytes: 32 * 1024 * 1024,
            retained_files: 3,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TraceStatus {
    pub accepted: u64,
    pub written: u64,
    pub dropped: u64,
    pub write_errors: u64,
    pub rotations: u64,
    pub retention_evictions: u64,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct Counters {
    diagnostics: crate::cli_output::Output,
    accepted: AtomicU64,
    written: AtomicU64,
    dropped: AtomicU64,
    write_errors: AtomicU64,
    rotations: AtomicU64,
    retention_evictions: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl Counters {
    fn snapshot(&self) -> TraceStatus {
        TraceStatus {
            accepted: self.accepted.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            rotations: self.rotations.load(Ordering::Relaxed),
            retention_evictions: self.retention_evictions.load(Ordering::Relaxed),
            last_error: self.last_error.lock().unwrap().clone(),
        }
    }

    fn error(&self, error: &dyn std::fmt::Display) {
        self.write_errors.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap() = Some(error.to_string());
    }
}

enum QueueItem {
    Record(Box<ObservationRecord>),
    Flush(SyncSender<()>),
}

struct Inner {
    config: TraceConfig,
    sender: Mutex<Option<SyncSender<QueueItem>>>,
    counters: Arc<Counters>,
    done: Mutex<Receiver<()>>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.sender.get_mut().unwrap().take();
        if self.writer.get_mut().unwrap().is_none() {
            return;
        }
        // A stuck filesystem must never hang shutdown. Detached writer owns its buffer.
        if self
            .done
            .get_mut()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .is_ok()
            && let Some(writer) = self.writer.get_mut().unwrap().take()
        {
            let _ = writer.join();
        }
    }
}

#[derive(Clone)]
pub struct JsonlTrace(Arc<Inner>);

impl JsonlTrace {
    pub fn open(config: TraceConfig) -> Result<Self> {
        Self::open_with_output(config, crate::cli_output::Output::default())
    }

    pub fn open_with_output(
        config: TraceConfig,
        diagnostics: crate::cli_output::Output,
    ) -> Result<Self> {
        ensure!(
            config.queue_capacity > 0 && config.queue_capacity <= 65536,
            "Trace queue capacity must be 1..65536"
        );
        ensure!(
            config.max_record_bytes >= 1024 && config.max_record_bytes <= 1024 * 1024,
            "Trace record bound must be 1KiB..1MiB"
        );
        ensure!(
            config.max_file_bytes >= config.max_record_bytes as u64,
            "Trace file bound must fit one record"
        );
        ensure!(
            (1..=16).contains(&config.retained_files),
            "Trace retention must be 1..16 files"
        );
        ensure!(
            config.max_payload_bytes <= config.max_record_bytes,
            "Trace payload bound exceeds record bound"
        );
        ensure!(config.label.len() <= 1024, "Trace label exceeds 1024 bytes");
        if let Some(parent) = config.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.path)
            .context("Open trace output")?;
        let bytes = file.metadata()?.len();
        let (sender, receiver) = mpsc::sync_channel(config.queue_capacity);
        let (done_tx, done) = mpsc::sync_channel(1);
        let counters = Arc::new(Counters {
            diagnostics,
            ..Counters::default()
        });
        let writer_counters = counters.clone();
        let writer_config = config.clone();
        let writer = thread::Builder::new()
            .name("bubblepaw-trace".into())
            .spawn(move || {
                writer_loop(writer_config, file, bytes, receiver, &writer_counters);
                let _ = done_tx.send(());
            })?;
        let trace = Self(Arc::new(Inner {
            config,
            sender: Mutex::new(Some(sender)),
            counters,
            done: Mutex::new(done),
            writer: Mutex::new(Some(writer)),
        }));
        trace.runtime_info(json!({"event":"trace_started","mode":trace.0.config.mode,"max_record_bytes":trace.0.config.max_record_bytes,"max_payload_bytes":trace.0.config.max_payload_bytes,"max_file_bytes":trace.0.config.max_file_bytes,"retained_files":trace.0.config.retained_files,"queue_capacity":trace.0.config.queue_capacity}));
        Ok(trace)
    }

    pub fn observation(&self) -> Observation {
        Observation {
            sink: Arc::new(self.clone()),
            mode: self.0.config.mode,
            max_payload_bytes: self.0.config.max_payload_bytes,
        }
    }

    /// Supply non-secret build/provider/shell metadata. This never captures a content payload.
    pub fn runtime_info(&self, metrics: Value) {
        self.record(ObservationRecord {
            created_at: String::new(),
            kind: "runtime_info".into(),
            scope: ObservationScope::default(),
            metrics,
            payload: None,
            payload_truncated: false,
        });
    }

    pub fn status(&self) -> TraceStatus {
        self.0.counters.snapshot()
    }

    pub fn flush(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let (ack, receiver) = mpsc::sync_channel(1);
        let mut item = QueueItem::Flush(ack);
        loop {
            let result = self
                .0
                .sender
                .lock()
                .unwrap()
                .as_ref()
                .ok_or_else(|| anyhow!("Trace already finished"))?
                .try_send(item);
            match result {
                Ok(()) => break,
                Err(TrySendError::Full(value)) => {
                    item = value;
                    ensure!(Instant::now() < deadline, "Trace flush queue timed out");
                    thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err(anyhow!("Trace writer disconnected"));
                }
            }
        }
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("Trace flush timed out")?;
        ensure!(
            self.status().write_errors == 0,
            "Trace writer reported errors: {:?}",
            self.status().last_error
        );
        Ok(())
    }

    pub fn finish(&self, timeout: Duration) -> Result<()> {
        self.0.sender.lock().unwrap().take();
        let mut writer = self.0.writer.lock().unwrap();
        if writer.is_none() {
            return Ok(());
        }
        self.0
            .done
            .lock()
            .unwrap()
            .recv_timeout(timeout)
            .context("Trace shutdown timed out; writer detached until filesystem responds")?;
        if let Some(handle) = writer.take() {
            handle
                .join()
                .map_err(|_| anyhow!("Trace writer panicked"))?;
        }
        ensure!(
            self.status().write_errors == 0,
            "Trace writer reported errors: {:?}",
            self.status().last_error
        );
        Ok(())
    }
}

impl ObservationSink for JsonlTrace {
    fn record(&self, mut record: ObservationRecord) {
        // Defend metadata mode at the adapter boundary too.
        if self.0.config.mode == ObservationMode::Metadata {
            record.payload = None;
            record.payload_truncated = false;
        }
        // Bound queued records too, including metadata supplied by a host.
        let bound = self.0.config.max_record_bytes;
        if serde_json::to_vec(&record).map_or(true, |bytes| bytes.len() > bound) {
            record.payload = None;
            record.payload_truncated = true;
            if serde_json::to_vec(&record).map_or(true, |bytes| bytes.len() > bound) {
                self.0.counters.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        let sender = self.0.sender.lock().unwrap();
        match sender
            .as_ref()
            .map(|s| s.try_send(QueueItem::Record(Box::new(record))))
        {
            Some(Ok(())) => {
                self.0.counters.accepted.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.0.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
