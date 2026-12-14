use super::*;
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use bubblepaw_core::{Harness, HarnessConfig, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::{
    episode_worker::EpisodeWorker,
    episodes::{EpisodeConfig, EpisodeSummaryInput},
    provider::{ProviderEndpoints, ProviderKeys},
    summarization::{SummarizingContext, SummaryConfig},
};

struct MainLarge;
#[async_trait]
impl Provider for MainLarge {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: " datum".repeat(17_000),
            ..Default::default()
        })
    }
}

async fn run_worker(models: Arc<dyn EpisodeModels>) -> Result<(Store, String, Harness, u64)> {
    let store = Store::in_memory()?;
    let sid = store.create_session("worker")?.id;
    let provider = Arc::new(MainLarge);
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    for i in 0..3 {
        harness
            .prompt(&sid, format!("request {i}"), RunOptions::default())
            .await?;
    }
    let est = Arc::new(SummarizingContext::new(
        store.clone(),
        provider,
        SummaryConfig::default(),
        None,
    )?);
    let cfg = EpisodeConfig {
        summary_input: EpisodeSummaryInput::Episode,
        ..Default::default()
    };
    let worker = EpisodeWorker::new_with_config(store.clone(), models, est, cfg)?;
    let tx_before = store.storage_stats()?.transaction_count;
    assert!(worker.trigger(&sid, 50, 100));
    tokio::time::timeout(Duration::from_secs(15), worker.wait_idle(&sid)).await?;
    Ok((store, sid, harness, tx_before))
}

#[tokio::test]
async fn actual_http_retry_exhaustion_retains_usage_without_derived_memory_and_main_harness_succeeds()
-> Result<()> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(VecDeque::from(vec![
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({})
        );
        4
    ])));
    let reqs_c = requests.clone();
    let handler = move |State((r, q)): State<(Replies, Arc<Mutex<Vec<Value>>>)>,
                        Json(b): Json<Value>| async move {
        q.lock().unwrap().push(b);
        let (st, p) = r.lock().unwrap().pop_front().expect("Unplanned HTTP call");
        (st, Json(p))
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/chat/completions", post(handler))
                .with_state((replies, reqs_c)),
        )
        .await
        .unwrap();
    });
    let mut reg = ProviderRegistry::new("main", Arc::new(NoProvider));
    ProviderEndpoints {
        opencode_base_url: Some(url),
        ..Default::default()
    }
    .register_with_keys(
        &mut reg,
        ProviderKeys {
            opencode: Some("fake-key".into()),
            ..Default::default()
        },
    )?;
    let http = HttpEpisodeModels::from_registry(
        cfg_roles("opencode/deepseek-v4.1-flash"),
        Arc::new(reg),
        None,
    )?;
    let (store, sid, harness, tx) = run_worker(Arc::new(http)).await?;
    task.abort();
    assert_eq!(requests.lock().unwrap().len(), 4);
    assert!(
        store.context_episodes(&sid)?.is_empty()
            && store.context_subject_chapters(&sid)?.is_empty()
            && store.context_decisions(&sid)?.is_empty()
    );
    assert_eq!(store.storage_stats()?.transaction_count, tx + 1);
    let aux: Vec<_> = store
        .request_usage()?
        .into_iter()
        .filter(|r| r.kind == bubblepaw_core::RequestKind::SummaryFork)
        .collect();
    assert!(aux.len() == 4 && aux.iter().all(|r| r.failed));
    harness
        .prompt(&sid, "main remains usable", RunOptions::default())
        .await?;
    assert_eq!(store.messages(&sid)?.len(), 8);
    Ok(())
}

#[tokio::test]
async fn empty_summary_and_background_drain_failures_are_traced_with_usage() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let (path, trace) = open_trace(dir.path());
    let server = serve(vec![chat(" \n\t "); 2]);
    let (store, sid, _, tx) =
        run_worker(Arc::new(models_with(&server, Some(trace.clone())))).await?;
    assert!(
        store.context_episodes(&sid)?.is_empty()
            && store.storage_stats()?.transaction_count == tx + 1
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    trace.flush(Duration::from_secs(2)).unwrap();
    assert_eq!(
        (trace.status().dropped, trace.status().write_errors),
        (0, 0)
    );
    let recs: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            let env: Value = serde_json::from_str(l).unwrap();
            assert_eq!(env["schema_version"], 1);
            env["record"].clone()
        })
        .collect();
    let call = recs
        .iter()
        .find(|v| v.to_string().contains("episode_model_call"))
        .unwrap()
        .to_string();
    assert!(
        call.contains("\"input_tokens\":17")
            && call.contains("\"output_tokens\":4")
            && call.contains("\"outcome\":\"error\"")
    );
    let failed: Vec<_> = recs
        .iter()
        .filter(|r| r["metrics"]["event"] == "episode_model_output_failed")
        .collect();
    assert_eq!(
        (failed.len(), failed[0]["metrics"]["reason"].as_str()),
        (2, Some("empty_output"))
    );
    assert_eq!(
        (
            failed[0]["metrics"]["usage"]["input_tokens"].as_i64(),
            failed[0]["metrics"]["usage"]["output_tokens"].as_i64()
        ),
        (Some(17), Some(4))
    );
    let drains: Vec<_> = recs
        .iter()
        .filter(|r| r["metrics"]["event"] == "episode_drain_failed")
        .collect();
    assert_eq!(drains.len(), 1);
    assert_eq!(
        (
            drains[0]["metrics"]["session_id"].as_str(),
            drains[0]["metrics"]["usage"]["input_tokens"].as_i64(),
            drains[0]["metrics"]["usage"]["output_tokens"].as_i64()
        ),
        (Some(sid.as_str()), Some(34), Some(8))
    );
    assert!(recs.iter().all(|r| r["payload"].is_null()));
    Ok(())
}
