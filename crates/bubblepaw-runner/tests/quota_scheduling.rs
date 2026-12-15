use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, EventKind, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider,
    ProviderError, ProviderErrorKind, QuotaReading, QuotaSource, RunOptions, Store, StreamCallback,
    StreamEvent, ToolRegistry,
};
use bubblepaw_runner::{
    provider::ProviderRegistry,
    quota::{LimitAction, QuotaHost, classify_limit},
    quota_recovery::{QuotaRecovery, resume_due_once, root_resume},
};
use chrono::{DateTime, Utc};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn q(w: &str, reset: Option<DateTime<Utc>>, source: QuotaSource) -> QuotaReading {
    QuotaReading {
        provider: "p".into(),
        account: "shared".into(),
        window: w.into(),
        used_percent: 100.0,
        resets_at: reset.map(|r| r.to_rfc3339()),
        observed_at: Utc::now().to_rfc3339(),
        source,
        balance: None,
    }
}

fn rej(reset: Option<DateTime<Utc>>, qs: Vec<QuotaReading>) -> anyhow::Error {
    let kind = ProviderErrorKind::RateLimit {
        resets_at: reset.map(|r| r.to_rfc3339()),
    };
    let e = ProviderError::new(kind, "rejected");
    if qs.is_empty() {
        e.into()
    } else {
        e.with_quota(qs).into()
    }
}

fn resp(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        ..Default::default()
    }
}

#[path = "quota_scheduling/classify.rs"]
mod classify;

#[tokio::test]
async fn pre_request_exhausted_allows_dispatch_and_chronology() -> Result<()> {
    let now = Utc::now();
    let store = Store::in_memory()?;
    let host = QuotaHost::new(store.clone(), Duration::ZERO)?;
    let calls = AtomicUsize::new(0);
    let mut cur = q(
        "primary",
        Some(now + chrono::Duration::minutes(10)),
        QuotaSource::ResponseHeaders,
    );
    cur.observed_at = now.to_rfc3339();
    let mut prior = cur.clone();
    prior.observed_at = (now - chrono::Duration::seconds(1)).to_rfc3339();
    prior.used_percent = 10.0;
    host.observe("p", "shared", &[cur, prior.clone()])?;
    let h = store.quota_history()?;
    assert!(h.len() == 2 && h[0].used_percent == 10.0 && h[1].used_percent == 100.0);
    host.observe("p", "shared", &[prior])?;
    assert!(store.quota_history()?.len() == 2 && host.latest("shared")[0].used_percent == 100.0);
    let out = host
        .execute("p", "shared", "sonnet", CancellationToken::new(), || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(resp("done")) }
        })
        .await?;
    assert!(out.text == "done" && calls.load(Ordering::SeqCst) == 1);
    Ok(())
}

struct Mock<F>(AtomicUsize, F);
#[async_trait]
impl<F: Fn(usize, StreamCallback) -> Result<ModelResponse> + Send + Sync> Provider for Mock<F> {
    async fn generate(
        &self,
        _: ModelRequest,
        cb: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        (self.1)(self.0.fetch_add(1, Ordering::SeqCst), cb)
    }
}

fn park_provider(
    calls: usize,
    reset: DateTime<Utc>,
    terminal: bool,
) -> (Arc<dyn Provider>, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(calls));
    let seen_bg = seen.clone();
    let p = Arc::new(Mock(AtomicUsize::new(calls), move |n, _| {
        seen_bg.store(n + 1, Ordering::SeqCst);
        if n == 0 {
            let k = if terminal {
                ProviderErrorKind::Fatal
            } else {
                ProviderErrorKind::RateLimit {
                    resets_at: Some(reset.to_rfc3339()),
                }
            };
            let m = if terminal {
                "enforced_spend_limit_reached"
            } else {
                "rejected"
            };
            return Err(ProviderError::new(k, m)
                .with_quota(vec![q("five_hour", Some(reset), QuotaSource::Rejection)])
                .into());
        }
        assert!(Utc::now() >= reset, "dispatched before quota reset");
        Ok(resp("finished"))
    }));
    (p, seen)
}

fn harness(store: Store, provider: Arc<dyn Provider>, max_s: u64) -> Result<Arc<Harness>> {
    let mut reg = ProviderRegistry::new("p", provider);
    reg.set_account("p", "shared");
    reg.set_usage_store(store.clone());
    reg.set_quota_host(Arc::new(QuotaHost::new(
        store.clone(),
        Duration::from_secs(max_s),
    )?));
    Ok(Arc::new(Harness::new(
        store,
        Arc::new(reg),
        ToolRegistry::new(),
        HarnessConfig {
            model: "p/model".into(),
            ..Default::default()
        },
    )))
}

fn mem_park(
    reset: DateTime<Utc>,
    terminal: bool,
    max_s: u64,
) -> Result<(Store, String, Arc<AtomicUsize>, Arc<Harness>)> {
    let store = Store::in_memory()?;
    let sid = store.create_session("quota")?.id;
    let (p, calls) = park_provider(0, reset, terminal);
    Ok((store.clone(), sid, calls, harness(store, p, max_s)?))
}

async fn wait_for<F: FnMut() -> Result<bool>>(secs: u64, mut pred: F) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(secs), async {
        while !pred()? {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn short_rejection_published_guard_and_retry_counter() -> Result<()> {
    for publish in [false, true] {
        let store = Store::in_memory()?;
        let sid = store.create_session("short")?.id;
        let p = Arc::new(Mock(AtomicUsize::new(0), move |n, cb: StreamCallback| {
            if n == 0 {
                if publish {
                    cb(StreamEvent::TextDelta("already visible"));
                }
                return Err(rej(None, vec![]));
            }
            Ok(resp("finished"))
        }));
        let run = harness(store.clone(), p.clone(), 60)?
            .prompt(&sid, "go", RunOptions::default())
            .await?;
        assert_eq!(
            (run.status.as_str(), p.0.load(Ordering::SeqCst)),
            (
                if publish { "failed" } else { "completed" },
                if publish { 1 } else { 2 }
            )
        );
        let usage = store.request_usage()?;
        assert!(
            store.pending_quota_waits()?.is_empty()
                && usage.len() == if publish { 1 } else { 2 }
                && usage.iter().all(|r| r.account == "shared")
        );
    }
    let host = QuotaHost::new(Store::in_memory()?, Duration::from_secs(60))?;
    let calls = AtomicUsize::new(0);
    let err = host
        .execute("p", "shared", "m", CancellationToken::new(), || {
            let ord = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if ord == 2 {
                    let reset = Utc::now() + chrono::Duration::milliseconds(10);
                    return Err(rej(
                        Some(reset),
                        vec![q("five_hour", Some(reset), QuotaSource::Rejection)],
                    ));
                }
                Err(rej(None, vec![]))
            }
        })
        .await
        .expect_err("short rejections exhaust retry counter");
    assert!(
        matches!(
            ProviderError::of(&err).unwrap().kind,
            ProviderErrorKind::RateLimit { .. }
        ) && calls.load(Ordering::SeqCst) == 5
    );
    Ok(())
}

#[tokio::test]
async fn unchanged_meter_adds_no_normal_model_step_transaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let sid = store.create_session("meter")?.id;
    let p = Arc::new(Mock(AtomicUsize::new(0), |_, _| {
        let mut r = q(
            "five_hour",
            Some("2030-01-01T00:00:00Z".parse().unwrap()),
            QuotaSource::SdkEvent,
        );
        r.used_percent = 30.0;
        Ok(ModelResponse {
            quota: vec![r],
            ..resp("done")
        })
    }));
    let h = harness(store.clone(), p, 60)?;
    assert_eq!(
        h.prompt(&sid, "warm", RunOptions::default()).await?.status,
        "completed"
    );
    let b = store.storage_stats()?;
    assert_eq!(
        h.prompt(&sid, "same", RunOptions::default()).await?.status,
        "completed"
    );
    let a = store.storage_stats()?;
    assert!(
        a.chat_transaction_count - b.chat_transaction_count == 2
            && a.serving_transaction_count - b.serving_transaction_count == 1
            && a.catalog_transaction_count - b.catalog_transaction_count == 0
            && store.quota_history()?.len() == 1
    );
    Ok(())
}

#[tokio::test]
async fn in_process_wait_max_wait_spend_cap_and_cancellation() -> Result<()> {
    let (store, sid, p, h) = mem_park(Utc::now() + chrono::Duration::milliseconds(150), false, 10)?;
    let mut events = h.subscribe();
    let started = h.start(
        &sid,
        "go",
        RunOptions {
            max_rounds: Some(1),
            ..Default::default()
        },
    )?;
    let waited = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let EventKind::RunWaitingForQuota { wait } = events.recv().await?.kind {
                break Ok::<_, anyhow::Error>(wait);
            }
        }
    })
    .await??;
    assert!(
        waited.run_id == started.id
            && waited.account == "shared"
            && store.run(&started.id)?.status == "waiting_for_quota"
    );
    let done = h.wait_for_idle(&sid).await?;
    assert!(
        done.id == started.id
            && done.status == "completed"
            && p.load(Ordering::SeqCst) == 2
            && store.pending_quota_waits()?.is_empty()
    );

    for terminal in [false, true] {
        let (store, sid, p, h) =
            mem_park(Utc::now() + chrono::Duration::hours(7), terminal, 21600)?;
        let run = h.prompt(&sid, "go", RunOptions::default()).await?;
        let msg = run.error.unwrap();
        assert!(
            run.status == "failed"
                && p.load(Ordering::SeqCst) == 1
                && store.pending_quota_waits()?.is_empty()
        );
        assert!(if terminal {
            msg.contains("enforced_spend_limit_reached")
        } else {
            msg.contains("quota exhausted until")
                && msg.contains("shared")
                && msg.contains("five_hour")
        });
    }

    let (store, sid, p, h) = mem_park(Utc::now() + chrono::Duration::seconds(30), false, 60)?;
    h.start(&sid, "go", RunOptions::default())?;
    wait_for(2, || Ok(store.quota_wait(&sid)?.is_some())).await?;
    assert!(h.cancel(&sid));
    assert!(
        h.wait_for_idle(&sid).await?.status == "cancelled"
            && store.pending_quota_waits()?.is_empty()
            && p.load(Ordering::SeqCst) == 1
    );
    Ok(())
}

#[test]
fn process_restart_resumes_at_reset_in_a_new_run() -> Result<()> {
    for resume_phase in ["resume", "explicit"] {
        let root = tempfile::tempdir()?;
        for phase in ["park", resume_phase] {
            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--exact",
                    "restart_process_fixture",
                    "--nocapture",
                ])
                .env("BUBBLEPAW_QUOTA_TEST_DIR", root.path())
                .env("BUBBLEPAW_QUOTA_TEST_PHASE", phase)
                .output()?;
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let store = Store::open_data_dir(root.path().join("data"))?;
        let runs = store.runs(&store.list_sessions()?.pop().unwrap().id)?;
        assert!(
            runs.len() == 2
                && runs[0].status == "interrupted"
                && runs[1].status == "completed"
                && runs[0].id != runs[1].id
                && store.pending_quota_waits()?.is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "invoked as a real subprocess by the restart test"]
async fn restart_process_fixture() -> Result<()> {
    let root = std::path::PathBuf::from(std::env::var_os("BUBBLEPAW_QUOTA_TEST_DIR").unwrap());
    let store = Store::open_data_dir(root.join("data"))?;
    let phase = std::env::var("BUBBLEPAW_QUOTA_TEST_PHASE")?;
    if phase == "park" {
        let sid = store.create_session("restart")?.id;
        let h = harness(
            store.clone(),
            park_provider(0, Utc::now() + chrono::Duration::seconds(2), false).0,
            60,
        )?;
        h.start(
            &sid,
            "go",
            RunOptions {
                max_rounds: Some(1),
                ..Default::default()
            },
        )?;
        wait_for(2, || Ok(store.quota_wait(&sid)?.is_some())).await?;
        std::process::exit(0);
    }
    let wait = store.pending_quota_waits()?.pop().unwrap();
    let reset = DateTime::parse_from_rfc3339(&wait.resume_at)?.with_timezone(&Utc);
    let (p, calls) = park_provider(1, reset, false);
    let h = harness(store.clone(), p, 60)?;
    if phase == "explicit" {
        tokio::time::sleep(
            reset
                .signed_duration_since(Utc::now())
                .to_std()
                .unwrap_or_default(),
        )
        .await;
        assert_eq!(
            resume_due_once(&h, &root_resume(h.clone()), Some(wait.session_id.as_str())).await?,
            0
        );
        h.resume(&wait.session_id, RunOptions::default()).await?;
        assert_eq!(store.runs(&wait.session_id)?.len(), 2);
        return Ok(());
    }
    let recovery = QuotaRecovery::start(h.clone(), root_resume(h.clone()))?;
    wait_for(5, || Ok(store.runs(&wait.session_id)?.len() >= 2)).await?;
    let run = h.wait_for_idle(&wait.session_id).await?;
    assert!(
        run.status == "completed" && calls.load(Ordering::SeqCst) == 2 && run.id != wait.run_id
    );
    recovery.shutdown().await;
    Ok(())
}
