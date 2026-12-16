//! Context preparation: the replaceable serving-view hook and the runner's summarizer.

pub use bubblepaw_core::{
    ContextPreparation, ContextWriter, PrepareCall, PrepareMode, PreparedContext,
};
pub use bubblepaw_runner::lcm::{LcmConfig, SummaryConfig, cached_context_window};
pub use bubblepaw_runner::lcm_context::LcmContext;
