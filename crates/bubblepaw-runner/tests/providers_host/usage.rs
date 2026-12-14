use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, FullHistory, Harness, HarnessConfig, JsonSchema, LastRequestUsage,
    ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind, RunOptions, Store,
    StreamCallback, ToolRegistry, Usage,
};
use bubblepaw_runner::usage::{UsageContext, UsageSettings, session_usage};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

struct Metered(Mutex<Option<Usage>>);
#[async_trait]
impl Provider for Metered {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "complete".into(),
            usage: self.0.lock().unwrap().clone(),
            ..Default::default()
        })
    }
}
struct Outcomes(Mutex<VecDeque<Result<ModelResponse>>>);
#[async_trait]
impl Provider for Outcomes {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request")
    }
}
struct AwaitCancellation {
    first: Mutex<Option<ModelResponse>>,
    waiting: tokio::sync::Notify,
}
#[async_trait]
impl Provider for AwaitCancellation {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        c: CancellationToken,
    ) -> Result<ModelResponse> {
        if let Some(resp) = self.first.lock().unwrap().take() {
            return Ok(resp);
        }
        self.waiting.notify_one();
        c.cancelled().await;
        anyhow::bail!("cancelled")
    }
}

const PRICED: &str = "opencode-messages/claude-haiku-5-5";
fn tokens(input: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: 10,
        cache_read_tokens: input / 4,
        cache_creation_tokens: input / 4,
        reasoning_tokens: Some(3),
    }
}
fn schema_options() -> Result<RunOptions> {
    let raw = serde_json::json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false});
    Ok(RunOptions {
        output_schema: Some(JsonSchema::new("answer", raw)?),
        ..Default::default()
    })
}
fn ctx_harness(store: &Store, model: &str, prov: Arc<dyn Provider>, obs: bool) -> Harness {
    let mut cfg = HarnessConfig {
        model: model.into(),
        ..Default::default()
    };
    if obs {
        cfg.context = Arc::new(UsageContext::new(store.clone(), Arc::new(FullHistory)));
    }
    Harness::new(store.clone(), prov, ToolRegistry::new(), cfg)
}
fn metered(store: &Store, input: u64, model: &str, obs: bool) -> Harness {
    ctx_harness(
        store,
        model,
        Arc::new(Metered(Mutex::new(Some(tokens(input))))),
        obs,
    )
}

#[path = "usage/submission.rs"]
mod submission;

#[tokio::test]
async fn failed_and_cancelled_rounds_retain_known_usage_once() -> Result<()> {
    let store = Store::in_memory()?;
    let parent = store.create_session("parent")?.id;
    metered(&store, 10, "local/model", true)
        .prompt(&parent, "p", RunOptions::default())
        .await?;
    let child = store.fork(&parent, "failed child")?.id;
    let err =
        ProviderError::new(ProviderErrorKind::Fatal, "unavailable tool").with_usage(tokens(200));
    let prov = Arc::new(Outcomes(Mutex::new(VecDeque::from([
        Ok(ModelResponse {
            text: "bad JSON".into(),
            usage: Some(tokens(100)),
            ..Default::default()
        }),
        Err(err.into()),
    ]))));
    let run = ctx_harness(&store, "local/model", prov, true)
        .prompt(&child, "a", schema_options()?)
        .await?;
    let mut exp = tokens(100);
    exp.add(&tokens(200));
    assert!(
        run.status == "failed"
            && run.usage == Some(exp.clone())
            && store.run(&run.id)?.usage == Some(exp.clone())
    );
    let gc = store.fork(&child, "grandchild")?.id;
    metered(&store, 300, "local/model", true)
        .prompt(&gc, "gc", RunOptions::default())
        .await?;
    let (r, cr) = (
        session_usage(&store, &parent, &UsageSettings::default())?,
        session_usage(&store, &child, &UsageSettings::default())?,
    );
    assert!(r.total.tokens.input_tokens == 610 && r.total.recorded_entries == 3 && r.total.partial);
    assert!(
        cr.own.tokens == exp
            && cr.total.tokens.input_tokens == 600
            && cr.context.last_request_input_tokens == Some(100)
    );

    let sid = store.create_session("cancelled")?.id;
    let cp = Arc::new(AwaitCancellation {
        first: Mutex::new(Some(ModelResponse {
            text: "bad".into(),
            usage: Some(tokens(100)),
            ..Default::default()
        })),
        waiting: tokio::sync::Notify::new(),
    });
    let h = ctx_harness(&store, "local/model", cp.clone(), true);
    h.start(&sid, "a", schema_options()?)?;
    tokio::time::timeout(std::time::Duration::from_secs(5), cp.waiting.notified()).await?;
    assert!(h.cancel(&sid));
    let run = h.wait_for_idle(&sid).await?;
    let rep = session_usage(&store, &sid, &UsageSettings::default())?;
    assert!(
        run.status == "cancelled"
            && run.usage == Some(tokens(100))
            && rep.own.tokens == tokens(100)
    );
    assert_eq!(rep.context.last_request_input_tokens, Some(100));
    Ok(())
}

#[tokio::test]
async fn descendants_and_unknown_last_request_metadata_are_accurate() -> Result<()> {
    let store = Store::in_memory()?;
    let parent = store.create_session("parent")?.id;
    metered(&store, 100, PRICED, true)
        .prompt(&parent, "p", RunOptions::default())
        .await?;
    let child = store.fork(&parent, "child")?.id;
    metered(&store, 200, PRICED, true)
        .prompt(&child, "c", RunOptions::default())
        .await?;
    let gc = store.fork(&child, "gc")?.id;
    metered(&store, 300, "unknown/model", true)
        .prompt(&gc, "g", RunOptions::default())
        .await?;
    let unrel = store.create_session("unrelated")?.id;
    metered(&store, 9000, PRICED, true)
        .prompt(&unrel, "u", RunOptions::default())
        .await?;
    let set = UsageSettings {
        context_window_tokens: Some(100_000),
        compact_threshold_tokens: 90_000,
        ..Default::default()
    };
    let before = store.storage_stats()?.transaction_count;
    let r = session_usage(&store, &parent, &set)?;
    assert_eq!(store.storage_stats()?.transaction_count, before);
    let (own, tot, c) = (&r.own, &r.total, &r.context);
    assert!(
        own.tokens.input_tokens == 100
            && tot.tokens.input_tokens == 600
            && tot.tokens.output_tokens == 30
    );
    assert!(
        tot.tokens.cache_read_tokens == 150
            && tot.tokens.reasoning_tokens == Some(9)
            && r.descendants.len() == 2
    );
    assert!(
        c.last_request_input_tokens == Some(100)
            && c.compaction_trigger_tokens == 74_000
            && c.fill_ratio == Some(0.001)
    );
    assert!(
        (own.estimated_cost_usd.unwrap() - 13.375e-6).abs() < 1e-12
            && (tot.estimated_cost_usd.unwrap() - 35.125e-6).abs() < 1e-12
    );
    assert!(
        tot.entries_without_pricing == 1
            && tot.partial
            && session_usage(&store, &gc, &set)?
                .own
                .estimated_cost_usd
                .is_none()
    );

    let phys = store.create_session("physical")?.id;
    let resps = Arc::new(Outcomes(Mutex::new(VecDeque::from([
        Ok(ModelResponse {
            text: "j".into(),
            usage: Some(tokens(300)),
            last_request_usage: Some(LastRequestUsage {
                input_tokens: Some(200),
                output_tokens: Some(10),
            }),
            ..Default::default()
        }),
        Ok(ModelResponse {
            text: "u".into(),
            usage: Some(tokens(100)),
            last_request_usage: Some(LastRequestUsage::default()),
            ..Default::default()
        }),
    ]))));
    let ph = ctx_harness(&store, "local/model", resps, true);
    ph.prompt(&phys, "known", RunOptions::default()).await?;
    let pk = session_usage(
        &store,
        &phys,
        &UsageSettings {
            auto_summarize: false,
            ..Default::default()
        },
    )?;
    assert!(
        pk.context.last_request_input_tokens == Some(200)
            && !pk.context.auto_compaction_enabled
            && pk.context.window_tokens.is_none()
    );
    ph.prompt(&phys, "unknown", RunOptions::default()).await?;
    let pr = session_usage(&store, &phys, &UsageSettings::default())?;
    assert!(
        pr.context.last_request_input_tokens.is_none()
            && pr.context.last_request_observed_at.is_some()
            && pr.own.tokens.input_tokens == 400
    );
    Ok(())
}
