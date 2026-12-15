use anyhow::{Result, anyhow};
use bubblepaw_core::{ObservationRecord, ObservationScope};
use serde_json::json;
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

use super::{Counters, QueueItem, TraceConfig};

pub(super) fn rotation(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    name.into()
}

struct Output {
    config: TraceConfig,
    writer: Option<BufWriter<File>>,
    bytes: u64,
    trace_id: String,
    sequence: u64,
}

impl Output {
    fn flush(&mut self) -> Result<()> {
        if let Some(writer) = &mut self.writer {
            writer.flush()?;
        }
        Ok(())
    }

    fn write(&mut self, mut record: ObservationRecord, counters: &Counters) -> Result<()> {
        if self.writer.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.config.path)?;
            self.bytes = file.metadata()?.len();
            self.writer = Some(BufWriter::new(file));
        }
        self.sequence += 1;
        let envelope = |record: &ObservationRecord| json!({"schema_version":1,"trace_id":self.trace_id,"sequence":self.sequence,"label":self.config.label,"record":record});
        let mut bytes = serde_json::to_vec(&envelope(&record))?;
        if bytes.len() + 1 > self.config.max_record_bytes {
            record.payload = None;
            record.payload_truncated = true;
            bytes = serde_json::to_vec(&envelope(&record))?;
        }
        if bytes.len() + 1 > self.config.max_record_bytes {
            counters.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if self.bytes + bytes.len() as u64 + 1 > self.config.max_file_bytes {
            self.flush()?;
            // Close the old handle before renaming it on Windows.
            self.writer.take();
            if self.config.retained_files > 1 {
                for index in (1..self.config.retained_files).rev() {
                    let target = rotation(&self.config.path, index);
                    if target.exists() {
                        std::fs::remove_file(&target)?;
                        if index == self.config.retained_files - 1 {
                            counters.retention_evictions.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let source = if index == 1 {
                        self.config.path.clone()
                    } else {
                        rotation(&self.config.path, index - 1)
                    };
                    if source.exists() {
                        std::fs::rename(source, target)?;
                    }
                }
            } else {
                counters.retention_evictions.fetch_add(1, Ordering::Relaxed);
            }
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.config.path)?;
            self.writer = Some(BufWriter::new(file));
            self.bytes = 0;
            counters.rotations.fetch_add(1, Ordering::Relaxed);
        }
        bytes.push(b'\n');
        self.writer
            .as_mut()
            .ok_or_else(|| anyhow!("Trace file unavailable"))?
            .write_all(&bytes)?;
        self.bytes += bytes.len() as u64;
        counters.written.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn status(&mut self, counters: &Counters) -> Result<()> {
        self.write(
            ObservationRecord {
                created_at: String::new(),
                kind: "trace_status".into(),
                scope: ObservationScope::default(),
                metrics: serde_json::to_value(counters.snapshot())?,
                payload: None,
                payload_truncated: false,
            },
            counters,
        )?;
        self.flush()?;
        Ok(())
    }
}

pub(super) fn writer_loop(
    config: TraceConfig,
    file: File,
    bytes: u64,
    receiver: Receiver<QueueItem>,
    counters: &Counters,
) {
    let mut output = Output {
        config,
        writer: Some(BufWriter::new(file)),
        bytes,
        trace_id: uuid::Uuid::new_v4().to_string(),
        sequence: 0,
    };
    let mut reported_health = (0, 0, 0, 0);
    let mut stderr_error = None;
    loop {
        let first = match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(value) => value,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Err(error) = output.flush() {
                    counters.error(&error);
                }
                report_health(
                    &mut output,
                    counters,
                    &mut reported_health,
                    &mut stderr_error,
                );
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut items = vec![first];
        for _ in 1..64 {
            match receiver.try_recv() {
                Ok(value) => items.push(value),
                Err(_) => break,
            }
        }
        for item in items {
            let result = match item {
                QueueItem::Record(record) => output.write(*record, counters),
                QueueItem::Flush(ack) => {
                    let result = output.status(counters);
                    if let Err(error) = &result {
                        counters.error(error);
                    }
                    let _ = ack.send(());
                    continue;
                }
            };
            if let Err(error) = result {
                counters.error(&error);
                counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Err(error) = output.flush() {
            counters.error(&error);
        }
        report_health(
            &mut output,
            counters,
            &mut reported_health,
            &mut stderr_error,
        );
    }
    if let Err(error) = output.status(counters) {
        counters.error(&error);
    }
}

fn report_health(
    output: &mut Output,
    counters: &Counters,
    reported: &mut (u64, u64, u64, u64),
    stderr_error: &mut Option<String>,
) {
    let current = counters.snapshot();
    if (
        current.dropped,
        current.write_errors,
        current.rotations,
        current.retention_evictions,
    ) == *reported
    {
        return;
    }
    if let Err(error) = output.status(counters) {
        counters.error(&error);
        let message = error.to_string();
        if stderr_error.as_ref() != Some(&message) {
            let _ = counters.diagnostics.stderr(format!(
                "Trace writer could not persist loss status: {message}\n"
            ));
            *stderr_error = Some(message);
        }
    } else {
        *stderr_error = None;
    }
    let latest = counters.snapshot();
    *reported = (
        latest.dropped,
        latest.write_errors,
        latest.rotations,
        latest.retention_evictions,
    );
}
