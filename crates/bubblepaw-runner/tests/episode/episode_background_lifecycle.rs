#[allow(unused_imports)]
use crate::episode_fixture;
#[allow(unused_imports)]
use crate::hook;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, EventKind, HarnessEvent, Message, MessageOrigin, ModelRequest,
    ModelResponse, Provider, Role, Store, StreamCallback, ToolCall, Usage,
};
use bubblepaw_runner::{
    episode_background::EpisodeBackground,
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    summarization::{LcmConfig, SummarizingContext, SummaryConfig},
};
use episode_fixture::new_episode_worker;
use hook::prepare_fresh;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, broadcast};

struct UnusedProvider;
#[async_trait]
impl Provider for UnusedProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        panic!("background gathering must use the episode models");
    }
}

#[derive(Default)]
struct ScriptedModels {
    inputs: Mutex<Vec<SummaryInput>>,
    active: AtomicUsize,
    peak: AtomicUsize,
    pause_first: AtomicBool,
    entered: Notify,
    release: Notify,
}
struct ActiveCall<'a>(&'a AtomicUsize);
impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl EpisodeModels for ScriptedModels {
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        self.inputs.lock().unwrap().push(input);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let _active = ActiveCall(&self.active);
        self.entered.notify_one();
        if self.pause_first.swap(false, Ordering::SeqCst) {
            self.release.notified().await;
        }
        Ok(SummaryResult {
            title: "Progress".into(),
            summary: "Retained task progress.".into(),
            model: "script".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}

fn message(session: &str, id: &str, role: Role, content: String) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(content),
        created_at: "2026-10-17T00:00:00Z".into(),
        ..Default::default()
    }
}
fn long_child_history(session: &str) -> Vec<Message> {
    let mut task = message(
        session,
        &format!("{session}-task"),
        Role::User,
        "Investigate and implement the assigned task.".into(),
    );
    task.origin = Some(MessageOrigin::ChildTask);
    let mut history = vec![task];
    for index in 0..4 {
        let call_id = format!("{session}-call-{index}");
        let mut call = message(
            session,
            &format!("{session}-assistant-{index}"),
            Role::Assistant,
            format!("Working on phase {index}."),
        );
        call.tool_calls.push(ToolCall {
            id: call_id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"evidence.txt"}),
        });
        let mut result = message(
            session,
            &format!("{session}-result-{index}"),
            Role::Tool,
            " datum".repeat(35_000),
        );
        result.tool_call_id = Some(call_id);
        history.extend([call, result]);
    }
    history
}
fn wake(events: &broadcast::Sender<HarnessEvent>, session: &str) -> Result<()> {
    events.send(HarnessEvent {
        sequence: 1,
        durable: true,
        origin: None,
        session_id: session.into(),
        run_id: String::new(),
        created_at: String::new(),
        kind: EventKind::SessionSettled {},
    })?;
    Ok(())
}
type BgServices = (
    EpisodeBackground,
    broadcast::Sender<HarnessEvent>,
    Arc<SummarizingContext>,
    Arc<EpisodeWorker>,
);
fn start(store: &Store, models: Arc<ScriptedModels>) -> Result<BgServices> {
    let lcm = LcmConfig {
        child_compact_threshold_tokens: None,
        ..Default::default()
    };
    let cfg = SummaryConfig {
        threshold_cap: 1_000_000,
        lcm,
        ..Default::default()
    };
    let summary = Arc::new(SummarizingContext::new(
        store.clone(),
        Arc::new(UnusedProvider),
        cfg,
        None,
    )?);
    let worker = new_episode_worker(store.clone(), models, summary.clone());
    summary.set_episode_worker(&worker);
    let (events, receiver) = broadcast::channel(128);
    let bg = EpisodeBackground::start(
        receiver,
        store.clone(),
        summary.clone(),
        worker.clone(),
        hook::fixed_template(ModelRequest {
            model: "script".into(),
            ..Default::default()
        }),
    );
    Ok((bg, events, summary, worker))
}
async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("scripted background condition timed out");
}

#[tokio::test]
async fn long_hidden_child_assignment_gathers_before_apply_with_shared_single_flight() -> Result<()>
{
    let store = Store::in_memory()?;
    let root = store.create_session("root")?;
    let hidden = store.create_session_with_visibility(
        "parallel worker",
        Default::default(),
        Some(&root.id),
        true,
    )?;
    let history = long_child_history(&hidden.id);
    store.append_batch(&history)?;
    let models = Arc::new(ScriptedModels::default());
    models.pause_first.store(true, Ordering::SeqCst);
    let (bg, events, summary, worker) = start(&store, models.clone())?;
    let req = ModelRequest {
        model: "script".into(),
        messages: history.clone(),
        ..Default::default()
    };
    let before = prepare_fresh(&*summary, Arc::new(UnusedProvider), &hidden.id, req.clone())
        .await?
        .request;
    assert!(summary.estimated_tokens(&req) < 500_000);
    let _ = wake(&events, &hidden.id);
    tokio::task::yield_now().await;
    assert!(models.inputs.lock().unwrap().is_empty());

    worker.trigger(&hidden.id, 0, 0);
    tokio::time::timeout(Duration::from_secs(10), models.entered.notified()).await?;
    for _ in 0..32 {
        worker.trigger(&hidden.id, 0, 0);
    }
    let w2 = worker.clone();
    let s2 = hidden.id.clone();
    let catch_up = tokio::spawn(async move { w2.precompute(&s2).await });
    models.release.notify_one();
    catch_up.await??;
    bg.shutdown(Duration::from_secs(10)).await;
    let eps = store.context_episodes(&hidden.id)?;
    assert!(
        eps.len() >= 2
            && models.inputs.lock().unwrap().len() == eps.len()
            && models.peak.load(Ordering::SeqCst) == 1
    );
    assert!(store.context_view(&hidden.id)?.is_none() && store.messages(&hidden.id)? == history);
    let after = prepare_fresh(&*summary, Arc::new(UnusedProvider), &hidden.id, req)
        .await?
        .request;
    assert_eq!(serde_json::to_value(before)?, serde_json::to_value(after)?);
    assert_eq!(
        store.messages(&hidden.id)?[0].origin,
        Some(MessageOrigin::ChildTask)
    );
    Ok(())
}

#[tokio::test]
async fn hidden_worker_waits_for_out_of_order_tool_group_completion() -> Result<()> {
    let store = Store::in_memory()?;
    let session =
        store.create_session_with_visibility("parallel worker", Default::default(), None, true)?;
    let mut history = long_child_history(&session.id);
    history.truncate(3);
    let second_id = format!("{}-second-call", session.id);
    history[1].tool_calls.push(ToolCall {
        id: second_id.clone(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    });
    history[2].tool_call_id = Some(second_id);
    store.append_batch(&history)?;
    let models = Arc::new(ScriptedModels::default());
    let (bg, _events, _, worker) = start(&store, models.clone())?;
    worker.precompute(&session.id).await?;
    bg.shutdown(Duration::from_secs(10)).await;
    assert!(
        models.inputs.lock().unwrap().is_empty() && store.context_episodes(&session.id)?.is_empty()
    );

    let mut first = message(
        &session.id,
        "late-first-result",
        Role::Tool,
        " datum".repeat(35_000),
    );
    first.tool_call_id = Some(history[1].tool_calls[0].id.clone());
    store.append_batch(&[first])?;
    let (bg, _events, _, worker) = start(&store, models)?;
    worker.precompute(&session.id).await?;
    bg.shutdown(Duration::from_secs(10)).await;
    let eps = store.context_episodes(&session.id)?;
    assert!(eps.len() == 1 && eps[0].last_message_id == "late-first-result");
    Ok(())
}

#[tokio::test]
async fn shutdown_drop_and_retention_abort_in_flight_hidden_summary() -> Result<()> {
    for drop_host in [false, true] {
        let store = Store::in_memory()?;
        let session = store.create_session_with_visibility(
            "parallel worker",
            Default::default(),
            None,
            true,
        )?;
        store.append_batch(&long_child_history(&session.id))?;
        let models = Arc::new(ScriptedModels::default());
        models.pause_first.store(true, Ordering::SeqCst);
        let (bg, _events, _, worker) = start(&store, models.clone())?;
        worker.trigger(&session.id, 0, 0);
        tokio::time::timeout(Duration::from_secs(10), models.entered.notified()).await?;
        if drop_host {
            drop(bg);
        } else {
            bg.shutdown(Duration::from_millis(10)).await;
        }
        wait_until(|| models.active.load(Ordering::SeqCst) == 0).await;
        worker.wait_idle(&session.id).await;
        assert!(
            store.context_episodes(&session.id)?.is_empty()
                && models.inputs.lock().unwrap().len() == 1
        );
    }

    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let root = store.create_session("root")?;
    let hidden = store.create_session_with_visibility(
        "parallel worker",
        Default::default(),
        Some(&root.id),
        true,
    )?;
    store.append_batch(&long_child_history(&hidden.id))?;
    let models = Arc::new(ScriptedModels::default());
    models.pause_first.store(true, Ordering::SeqCst);
    let (bg, events, _, worker) = start(&store, models.clone())?;
    worker.trigger(&hidden.id, 0, 0);
    tokio::time::timeout(Duration::from_secs(10), models.entered.notified()).await?;
    store.delete_session(&hidden.id)?;
    wait_until(|| models.active.load(Ordering::SeqCst) == 0).await;
    let _ = wake(&events, &hidden.id);
    worker.trigger(&hidden.id, 0, 0);
    bg.shutdown(Duration::from_secs(10)).await;
    assert!(
        store.list_sessions()?.iter().all(|s| s.id != hidden.id)
            && models.inputs.lock().unwrap().len() == 1
    );
    drop(store);
    assert!(
        Store::open(dir.path())?
            .list_sessions()?
            .iter()
            .all(|s| s.id != hidden.id)
    );
    Ok(())
}
