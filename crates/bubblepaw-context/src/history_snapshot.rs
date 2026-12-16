//! Indexed cold-history access. Metadata may grow with history; decoded bodies do not.
use anyhow::{Context, Result};
use bubblepaw_core::{Message, Store};
use std::{collections::HashMap, sync::Mutex};

#[doc(hidden)]
pub struct HistorySnapshot {
    store: Store,
    session: String,
    pub metadata: Vec<Message>,
    sequences: Vec<i64>,
    positions: HashMap<String, usize>,
    tokens: Mutex<Vec<usize>>,
}

impl HistorySnapshot {
    pub fn index(store: &Store, session: &str) -> Result<Self> {
        let mut metadata = Vec::new();
        let mut sequences = Vec::new();
        let mut positions = HashMap::new();
        store.for_each_message_header(session, |seq, message| {
            positions
                .entry(message.id.clone())
                .or_insert(metadata.len());
            sequences.push(seq);
            metadata.push(message);
            Ok(())
        })?;
        let tokens = Mutex::new(vec![0; metadata.len()]);
        Ok(Self {
            store: store.clone(),
            session: session.into(),
            metadata,
            sequences,
            positions,
            tokens,
        })
    }

    pub fn position(&self, id: &str) -> Result<usize> {
        self.positions
            .get(id)
            .copied()
            .context("Saved context cutoff is missing from canonical history")
    }

    pub fn seq(&self, index: usize) -> i64 {
        self.sequences[index]
    }

    pub fn message(&self, index: usize) -> Result<Message> {
        self.store
            .messages_range(&self.session, self.seq(index), self.seq(index), 1)?
            .into_iter()
            .next()
            .map(|(_, message)| message)
            .context("Indexed canonical message disappeared")
    }

    pub fn walk(
        &self,
        start: usize,
        end: usize,
        mut visit: impl FnMut(usize, Message) -> Result<()>,
    ) -> Result<()> {
        if start >= end {
            return Ok(());
        }
        let mut index = start;
        self.store.for_each_message_range(
            &self.session,
            self.seq(start),
            self.seq(end - 1),
            |_, message| {
                visit(index, message)?;
                index += 1;
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Keep identities, roles, dates and call boundaries, never body/argument payloads.
    fn strip(mut message: Message) -> Message {
        message.content = bubblepaw_core::text_blocks(String::new());
        message.provider_state = None;
        for call in &mut message.tool_calls {
            call.name = String::new();
            call.arguments = serde_json::Value::Null;
        }
        message
    }

    /// Scan canonical messages from `start` with a caller-supplied token counter,
    /// stripping retained metadata and returning the full per-message token counts.
    pub fn scan_with(
        &mut self,
        start: usize,
        mut measure: impl FnMut(&Message) -> usize,
    ) -> Result<Vec<usize>> {
        let end = self.metadata.len();
        if start < end {
            let mut index = start;
            let mut counts = self.tokens.lock().unwrap();
            self.store.for_each_message_range(
                &self.session,
                self.seq(start),
                self.seq(end - 1),
                |_, message| {
                    counts[index] = measure(&message);
                    self.metadata[index] = Self::strip(message);
                    index += 1;
                    Ok(())
                },
            )?;
        }
        Ok(self.tokens.lock().unwrap().clone())
    }

    /// The serving boundary ends the prior context's pending-call scope.
    pub fn seed_complete_prefix(&mut self, end: usize) {
        for message in &mut self.metadata[..end] {
            message.tool_calls.clear();
            message.tool_call_id = None;
        }
    }
}
