//! Standalone LCM context compaction, episode gathering, and history snapshot crate.

use std::sync::Arc;

pub mod basic_context;
pub mod basic_lcm;
pub mod context_reads;
pub mod episode_background;
pub mod episode_models;
pub mod episode_worker;
pub mod episodes;
pub mod history_snapshot;
pub mod summarization;

/// Host runtime inventory hook injected into `SummarizingContext` without
/// coupling `bubblepaw-context` to runner process/REPL types.
pub trait RuntimeInventory: Send + Sync {
    fn note(&self, session: &str, mode: bubblepaw_core::ExecutionMode) -> String;
    fn live_note(&self, session: &str, mode: bubblepaw_core::ExecutionMode) -> String;
}

/// The live context controls: capacity, compaction threshold, and automatic preparation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextLive {
    pub window_tokens: Option<usize>,
    pub compact_threshold_tokens: usize,
    pub auto_summarize: bool,
}

/// Optional live catalog window lookup injected by the host for dynamic model switches.
pub type CatalogWindowResolver = Arc<dyn Fn(&str) -> Option<usize> + Send + Sync>;
