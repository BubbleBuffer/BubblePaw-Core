use crate::{runtime_note::RuntimeNotes, summarization::*};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_context::history_snapshot::HistorySnapshot;
use bubblepaw_core::{
    CancellationToken, ContextPreparation, ContextView, ModelRequest, ModelResponse, Provider,
    Role, Store,
};
use serde_json::{Value, json};
use std::sync::Arc;

#[path = "summarization/bound_provider_tests.rs"]
mod bound_provider_tests;
#[path = "summarization_legacy_tests.rs"]
mod legacy_tests;
#[path = "summarization_live_tests.rs"]
mod live_tests;
