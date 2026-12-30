//! P4/P5 acceptance: an LCM apply changes only the cold tier; system & tools stay byte-identical.
use crate::common::{Sink, new_repl};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::*;
use bubblepaw_runner::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    lcm::{HISTORY_RETRIEVAL_INSTRUCTION, LcmConfig, RESUME_AFTER_COMPACTION, SummaryConfig},
    lcm_context::LcmContext,
    provider::MessagesProvider,
    runtime_note::RuntimeNotes,
    todo::after_compaction,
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

const TASK_LIST: &str = "<harness kind=\"todo\">";

fn save_tasks(store: &Store, session: &str) -> Result<()> {
    store.update_host_state_snapshot(session, "run", "todo", |_| {
        Ok(json!([
            {"id":1,"text":"Port the parser","status":"done","note":"Keeps the old names","from":0,"to":1},
            {"id":2,"text":"Move the callers","status":"in_progress","from":1},
            {"id":3,"text":"Update the docs","status":"pending"}
        ]))
    })?;
    Ok(())
}

#[tokio::test]
async fn automatic_compaction_ends_with_the_task_list_and_the_instruction_to_go_on() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store
        .create_session_with_strategy("Resume", ContextStrategy::Lcm)?
        .id;
    store.append_batch(&[
        Message::new(&session, Role::User, "Initial task".into()),
        Message::new(&session, Role::Assistant, " datum".repeat(34_000)),
    ])?;
    save_tasks(&store, &session)?;
    let main = Arc::new(Main::default());
    let ctx = LcmContext::new(
        store.clone(),
        main.clone(),
        Arc::new(Models),
        SummaryConfig {
            threshold_cap: 5_000,
            lcm: LcmConfig {
                output_reserve_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        Some(Arc::new(RuntimeNotes::without_processes(new_repl(dir.path()))) as _),
    )?
    .with_task_list(after_compaction(store.clone()));
    let hc = HarnessConfig {
        model: "scripted".into(),
        context: Arc::new(ctx),
        execution_mode: ExecutionMode::Native,
        ..Default::default()
    };
    let harness = Harness::new(store, main.clone(), ToolRegistry::new(), hc);
    for text in ["Go on", "Next"] {
        let run = harness
            .prompt(&session, text, RunOptions::default())
            .await?;
        assert_eq!(run.status, "completed");
    }
    let reqs = main.0.lock().unwrap().clone();
    let count = |r: &ModelRequest, text: &str| {
        r.messages
            .iter()
            .filter(|m| m.text().contains(text))
            .count()
    };
    assert_eq!(reqs.len(), 2);
    let last = reqs[0].messages.last().unwrap().text().into_owned();
    let inventory = last.find(RUNTIME_INVENTORY_HEADER).unwrap();
    let list = last.find(TASK_LIST).unwrap();
    assert!(inventory < list);
    for line in [
        "#1 [done] (messages 0..1) Port the parser\n  note: Keeps the old names\n",
        "#2 [in_progress] (messages 1..) Move the callers\n",
        "#3 [pending] Update the docs\n",
    ] {
        assert!(last[list..].contains(line), "{last}");
    }
    // It follows the kept messages, and the next request repeats none of the
    // notes and leaves everything before it as it was.
    assert_eq!(count(&reqs[0], TASK_LIST), 1);
    assert!(!reqs[0].system_prompt.contains(TASK_LIST));
    assert_eq!(reqs[1].messages[..reqs[0].messages.len()], reqs[0].messages);
    assert_eq!(count(&reqs[1], TASK_LIST), 1);
    assert_eq!(count(&reqs[1], RUNTIME_INVENTORY_HEADER), 1);
    // Nothing was open when the new request came in, so nothing asks to go on.
    assert_eq!(count(&reqs[1], RESUME_AFTER_COMPACTION), 0);
    Ok(())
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
        LcmContext::new(
            store.clone(),
            main.clone(),
            Arc::new(Models),
            SummaryConfig::default(),
            notes,
        )?
        .with_task_list(after_compaction(store.clone()))
        .with_auto_summarize(false),
    );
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
    save_tasks(&store, &session)?;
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
    let listed = |r: &ModelRequest| {
        r.messages
            .iter()
            .filter(|m| m.text().contains(TASK_LIST))
            .count()
    };
    assert_eq!((listed(before), listed(after)), (0, 1));
    let last = after.messages.last().unwrap();
    assert!(last.text().contains(TASK_LIST));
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
    let memory_pos = after
        .messages
        .iter()
        .position(|m| m.text().contains("<harness kind=\"lcm_memory\">"))
        .unwrap();
    assert!(
        !body.contains("[host notice]")
            && body.contains(RUNTIME_INVENTORY_HEADER)
            && after.messages[memory_pos]
                .text()
                .contains(HISTORY_RETRIEVAL_INSTRUCTION)
    );
    assert!(
        after.messages[memory_pos + 1..]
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
