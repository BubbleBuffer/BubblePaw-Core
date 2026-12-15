use super::{REPLY_BYTES, RETAIN_BYTES};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Default)]
pub(super) struct Output {
    pub(super) head: Vec<u8>,
    pub(super) tail: VecDeque<u8>,
    pub(super) total: u64,
    pub(super) error: bool,
    pub(super) spool: Option<File>,
    pub(super) spool_bytes: u64,
    pub(super) spool_budget: Option<Arc<Mutex<usize>>>,
}

impl Output {
    pub(super) fn full_text(&mut self) -> Result<Option<String>> {
        if self.error {
            return Ok(None);
        }
        if self.total == self.head.len() as u64 {
            return Ok(Some(String::from_utf8_lossy(&self.head).into_owned()));
        }
        if self.spool_bytes != self.total {
            return Ok(None);
        }
        let Some(spool) = self.spool.as_mut() else {
            return Ok(None);
        };
        spool.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        spool.take(self.total).read_to_end(&mut bytes)?;
        // Reading a spool must not change where a later append would write.
        self.spool.as_mut().unwrap().seek(SeekFrom::End(0))?;
        ensure!(
            bytes.len() as u64 == self.total,
            "process spool is incomplete"
        );
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub(super) fn append(&mut self, bytes: &[u8]) {
        if let Some(spool) = self.spool.as_mut()
            && let Some(budget) = &self.spool_budget
        {
            match budget.lock() {
                Ok(mut budget) => {
                    let count = bytes.len().min(*budget);
                    if count > 0 {
                        match spool.write_all(&bytes[..count]) {
                            Ok(()) => {
                                self.spool_bytes += count as u64;
                                *budget -= count;
                            }
                            Err(_) => {
                                self.error = true;
                                *budget = 0;
                            }
                        }
                    }
                }
                Err(_) => self.error = true,
            }
        }
        self.total = self.total.saturating_add(bytes.len() as u64);
        let keep = bytes
            .len()
            .min(RETAIN_BYTES.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&bytes[..keep]);
        if bytes.len() >= RETAIN_BYTES {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - RETAIN_BYTES..]);
        } else {
            while self.tail.len() + bytes.len() > RETAIN_BYTES {
                self.tail.pop_front();
            }
            self.tail.extend(bytes);
        }
    }

    pub(super) fn since(&mut self, cursor: u64) -> Result<(String, Value)> {
        ensure!(
            cursor <= self.total,
            "output cursor exceeds captured stream length"
        );
        let head_end = self.head.len() as u64;
        let tail_start = self
            .total
            .saturating_sub(self.tail.len() as u64)
            .max(head_end);
        let retained_start = self.total.saturating_sub(self.tail.len() as u64);
        let mut retained = Vec::new();
        if cursor < head_end {
            retained.push((cursor, head_end));
        }
        if cursor.max(tail_start) < self.total {
            retained.push((cursor.max(tail_start), self.total));
        }
        let available = retained.iter().map(|(from, to)| to - from).sum::<u64>();
        // Reserve space for visible omission markers without expanding the reply.
        let payload_budget = if available > REPLY_BYTES as u64 || available < self.total - cursor {
            REPLY_BYTES - 256
        } else {
            REPLY_BYTES
        } as u64;
        let mut selected = Vec::new();
        if available <= payload_budget {
            selected = retained;
        } else {
            let mut offset = 0;
            for (from, to) in retained {
                let len = to - from;
                let prefix = (payload_budget / 2).saturating_sub(offset).min(len);
                if prefix > 0 {
                    selected.push((from, from + prefix));
                }
                let suffix = (available - payload_budget / 2)
                    .saturating_sub(offset)
                    .min(len);
                if suffix < len {
                    selected.push((from + suffix, to));
                }
                offset += len;
            }
        }
        let mut bytes = Vec::new();
        let mut gaps = Vec::new();
        let mut position = cursor;
        for (from, to) in selected {
            if position < from {
                gaps.push(json!({"from": position, "to": from}));
                bytes.extend_from_slice(
                    format!("\n[... omitted bytes {position}..{from} ...]\n").as_bytes(),
                );
            }
            if to <= head_end {
                bytes.extend_from_slice(&self.head[from as usize..to as usize]);
            } else {
                bytes.extend(
                    self.tail
                        .iter()
                        .skip((from - retained_start) as usize)
                        .take((to - from) as usize),
                );
            }
            position = to;
        }
        if position < self.total {
            gaps.push(json!({"from": position, "to": self.total}));
            bytes.extend_from_slice(
                format!("\n[... omitted bytes {position}..{} ...]\n", self.total).as_bytes(),
            );
        }
        let spool_gaps = if self.spool.is_some() && self.spool_bytes < self.total {
            vec![json!({"from": self.spool_bytes, "to": self.total})]
        } else {
            Vec::new()
        };
        Ok((
            String::from_utf8_lossy(&bytes).into_owned(),
            json!({
                "gaps": gaps,
                "captureError": self.error,
                "totalBytes": self.total,
                "lossyUtf8": std::str::from_utf8(&bytes).is_err(),
                "spoolRetainedBytes": self.spool_bytes,
                "spoolGaps": spool_gaps,
            }),
        ))
    }

    pub(super) fn remove_spool(&mut self) {
        self.spool = None;
        self.spool_bytes = 0;
        self.spool_budget = None;
    }
}

pub(super) async fn drain(mut stream: impl AsyncRead + Unpin, output: Arc<Mutex<Output>>) {
    let mut bytes = [0u8; 8192];
    loop {
        match stream.read(&mut bytes).await {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut output) = output.lock() {
                    output.append(&bytes[..n]);
                }
            }
            Err(_) => {
                if let Ok(mut output) = output.lock() {
                    output.error = true;
                }
                break;
            }
        }
    }
}
