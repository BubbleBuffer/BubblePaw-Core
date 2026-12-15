//! P4/P5 acceptance: an LCM apply changes only the cold tier; system & tools stay byte-identical.
use crate::common::{Sink, new_repl};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::*;
use bubblepaw_runner::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    episodes::{EpisodeConfig, EpisodeSummaryInput},
    provider::MessagesProvider,
    runtime_note::RuntimeNotes,
    summarization::{HISTORY_RETRIEVAL_INSTRUCTION, SummarizingContext, SummaryConfig},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Main(Mutex<Vec<ModelRequest>>);
#[async_trait]
impl Provider for Main {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.0.lock().unwrap().push(req);
        Ok(ModelResponse {
            text: "Scripted answer".into(),
            ..Default::default()
        })
    }
}

struct Models;
#[async_trait]
impl EpisodeModels for Models {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        Ok(SummaryResult {
            title: "Retained".into(),
            summary: "# Retained\nDecisions retained.".into(),
            model: "scripted".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}

#[tokio::test]
async fn lcm_apply_changes_only_the_cold_tier() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store
        .create_session_with_strategy("Cold tier", ContextStrategy::Lcm)?
        .id;
    let (repl, main, sink) = (
        new_repl(dir.path()),
        Arc::new(Main::default()),
        Arc::new(Sink::default()),
    );
    let notes = Some(Arc::new(RuntimeNotes::without_processes(repl.clone())) as _);
    let ctx = Arc::new(
        SummarizingContext::new(store.clone(), main.clone(), SummaryConfig::default(), notes)?
            .with_auto_summarize(false),
    );
    let worker = EpisodeWorker::new_with_config(
        store.clone(),
        Arc::new(Models),
        ctx.clone(),
        EpisodeConfig {
            summary_input: EpisodeSummaryInput::Episode,
            ..Default::default()
        },
    )?;
    ctx.set_episode_worker(&worker);
    let mut tools = ToolRegistry::new();
    repl.register(&mut tools, &store)?;
    let hc = HarnessConfig {
        model: "scripted".into(),
        system_prompt: "Keep original instructions".into(),
        context: ctx,
        observation: Some(Observation {
            sink: sink.clone(),
            mode: ObservationMode::Metadata,
            max_payload_bytes: 0,
        }),
        ..Default::default()
    };
    let harness = Harness::new(store, main.clone(), tools, hc);
    for i in 0..3 {
        assert_eq!(
            harness
                .prompt(&session, &format!("Req {i}"), RunOptions::default())
                .await?
                .status,
            "completed"
        );
    }
    harness.compact_session(&session, None).await?;
    let run = harness
        .prompt(&session, "After the apply", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed");

    let reqs = main.0.lock().unwrap().clone();
    let (before, after) = (&reqs[reqs.len() - 2], reqs.last().unwrap());
    let frozen = |r: &ModelRequest| {
        serde_json::to_vec(&json!({"system": r.system_prompt, "tools": r.tools})).unwrap()
    };
    assert!(!after.tools.is_empty() && frozen(after) == frozen(before));
    let sink_recs = sink.0.lock().unwrap();
    let build = &sink_recs
        .iter()
        .rfind(|r| r.kind == "context_built" && r.scope.run_id == run.id)
        .unwrap()
        .metrics;
    assert!(
        build["classification"]["kind"] == "cold_change"
            && build["declared"] == true
            && build["declaration_reason"] == "lcm_apply"
            && build["cold"]["message_count"].as_u64() > Some(1)
    );

    let body: String = after
        .messages
        .iter()
        .map(|m| m.text().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let lookup = after
        .messages
        .iter()
        .position(|m| m.text().contains("<harness kind=\"history_lookup\">"))
        .unwrap();
    assert!(
        !body.contains("[host notice]")
            && body.contains(RUNTIME_INVENTORY_HEADER)
            && after.messages[lookup]
                .text()
                .contains(HISTORY_RETRIEVAL_INSTRUCTION)
    );
    assert!(
        after.messages[lookup + 1..]
            .iter()
            .all(|m| !m.text().starts_with("<harness>\nClosed chapter")
                && !m.text().starts_with("<harness>\nOpen chapter"))
    );

    let wire = |r: &ModelRequest| -> Result<(Vec<u8>, Vec<String>)> {
        let w = Mutex::new(Value::Null);
        MessagesProvider::api_key("k", "http://127.0.0.1:1")?.estimate_input_tokens(r, &|i| {
            *w.lock().unwrap() = i.clone();
            0
        })?;
        let v = w.into_inner().unwrap();
        let u = v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["role"] == "user")
            .flat_map(|t| t["content"].as_array().unwrap())
            .filter_map(|b| b["text"].as_str().map(str::to_owned))
            .collect();
        Ok((serde_json::to_vec(&v["system"])?, u))
    };
    let ((sb, _), (sa, utext)) = (wire(before)?, wire(after)?);
    assert!(sb == sa && after.messages.iter().all(|m| m.role != Role::System));
    assert!(
        after
            .messages
            .iter()
            .filter(|m| m.text().starts_with("<harness"))
            .all(|m| utext.iter().any(|u| u == &*m.text()))
    );
    Ok(())
}
