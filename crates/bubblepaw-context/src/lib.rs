//! Single-stage LCM context compaction and history snapshot crate.

use std::sync::Arc;

pub mod context_reads;
pub mod episode_models;
pub mod history_snapshot;
pub mod lcm;
pub mod lcm_archive;
pub mod lcm_context;
pub mod lcm_memory;
mod lcm_prompt;
pub mod lcm_render;
pub mod lcm_tokens;

/// Host runtime inventory hook injected into [`lcm_context::LcmContext`] without
/// coupling `bubblepaw-context` to runner process/REPL types.
pub trait RuntimeInventory: Send + Sync {
    fn note(&self, session: &str, mode: bubblepaw_core::ExecutionMode) -> String;
    fn live_note(&self, session: &str, mode: bubblepaw_core::ExecutionMode) -> String;
}

/// Live context controls: capacity, compaction threshold, and automatic preparation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextLive {
    pub window_tokens: Option<usize>,
    pub compact_threshold_tokens: usize,
    pub auto_summarize: bool,
}

/// Optional live catalog window lookup injected by the host for dynamic model switches.
pub type CatalogWindowResolver = Arc<dyn Fn(&str) -> Option<usize> + Send + Sync>;
