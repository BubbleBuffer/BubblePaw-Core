use anyhow::Result;
use async_trait::async_trait;
use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};
use bubblepaw_core::{
    CancellationToken, EventKind, Harness, HarnessConfig, Message, ModelRequest, ModelResponse,
    Provider, ProviderError, ProviderErrorKind, QuotaReading, QuotaSource, Role, RunOptions, Store,
    StreamCallback, ToolRegistry,
};
use bubblepaw_runner::{
    provider::{MessagesProvider, ProviderRegistry, ResponsesProvider, RetryPolicy},
    quota::{LimitAction, QuotaHost, classify_limit},
    quota_recovery::{QuotaRecovery, resume_due_once, root_resume},
};
use chrono::{DateTime, Utc};
use serde_json::json;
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
fn park(at: DateTime<Utc>, w: &str) -> LimitAction {
    LimitAction::Park {
        resume_at: at,
        window: w.into(),
    }
}
fn user_req() -> ModelRequest {
    ModelRequest {
        model: "synthetic".into(),
        messages: vec![Message {
            id: "u".into(),
            session_id: "s".into(),
            role: Role::User,
            content: bubblepaw_core::text_blocks("hello"),
            ..Default::default()
        }],
        ..Default::default()
    }
}
async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    (
        base,
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() }),
    )
}

struct Mock<F>(AtomicUsize, F);
#[async_trait]
impl<F: Fn(usize) -> Result<ModelResponse> + Send + Sync> Provider for Mock<F> {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        (self.1)(self.0.fetch_add(1, Ordering::SeqCst))
    }
}

fn park_provider(
    calls: usize,
    reset: DateTime<Utc>,
    terminal: bool,
) -> (Arc<dyn Provider>, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(calls));
    let seen_bg = seen.clone();
    let p = Arc::new(Mock(AtomicUsize::new(calls), move |n| {
        seen_bg.store(n + 1, Ordering::SeqCst);
        if n == 0 {
            let (k, m) = if terminal {
                (ProviderErrorKind::Fatal, "enforced_spend_limit_reached")
            } else {
                (
                    ProviderErrorKind::RateLimit {
                        resets_at: Some(reset.to_rfc3339()),
                    },
                    "rejected",
                )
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
async fn classifies_short_park_fail_precedence_and_rejection_evidence() -> Result<()> {
    use QuotaSource::*;
    let now = Utc::now();
    let min10 = now + chrono::Duration::minutes(10);
    let m = |w, mins: i64, s| q(w, Some(now + chrono::Duration::minutes(mins)), s);
    let chk = |model, eq: &[QuotaReading], ch: &[QuotaReading]| {
        classify_limit(
            "shared",
            model,
            &rej(None, eq.to_vec()),
            ch,
            now,
            Duration::from_secs(3600),
        )
    };
    let s0 = LimitAction::Short(Duration::ZERO);
    let week = [m("seven_day", 4320, UsageApi)];

    assert_eq!(chk("sonnet", &[], &[]), s0);
    let soon = rej(Some(now + chrono::Duration::seconds(2)), vec![]);
    assert_eq!(
        classify_limit(
            "shared",
            "sonnet",
            &soon,
            &week,
            now,
            Duration::from_secs(3600)
        ),
        LimitAction::Short(Duration::from_secs(2))
    );
    assert_eq!(chk("sonnet", &[], &[m("five_hour", -1, Rejection)]), s0);

    let mut sdk95 = m("five_hour", 10, Rejection);
    sdk95.used_percent = 95.0;
    assert_eq!(
        chk("sonnet", &[m("seven_day", 4320, SdkEvent), sdk95], &week),
        park(min10, "five_hour")
    );
    assert_eq!(
        chk("sonnet", &[m("primary", 10, ResponseHeaders)], &week),
        park(min10, "primary")
    );

    let far = now + chrono::Duration::hours(2);
    let LimitAction::Fail(msg) = chk("sonnet", &[q("five_hour", Some(far), Rejection)], &[]) else {
        panic!()
    };
    assert!(msg.contains(&far.to_rfc3339()) && msg.contains("shared") && msg.contains("five_hour"));
    let term: anyhow::Error =
        ProviderError::new(ProviderErrorKind::Fatal, "enforced_spend_limit_reached").into();
    assert!(matches!(
        classify_limit(
            "shared",
            "sonnet",
            &term,
            &[],
            now,
            Duration::from_secs(3600)
        ),
        LimitAction::Fail(_)
    ));
    assert!(
        matches!(chk("sonnet", &[], &[q("five_hour", None, Rejection)]), LimitAction::Fail(s) if s.contains("reset time unknown"))
    );

    let fb = [
        m("weekly_all", 4320, UsageApi),
        q("seven_day", None, UsageApi),
        m("five_hour", 10, UsageApi),
    ];
    assert_eq!(chk("sonnet", &[], &fb), park(min10, "five_hour"));
    let scoped = [m("weekly_scoped:sonnet", 10, UsageApi)];
    assert_eq!(
        chk("claude-sonnet-5-5", &[], &scoped),
        park(min10, "weekly_scoped:sonnet")
    );
    assert_eq!(chk("claude-haiku-5-5", &[], &scoped), s0);

    let mut other = m("five_hour", 10, Rejection);
    other.account = "other".into();
    assert_eq!(
        chk(
            "sonnet",
            &[],
            &[
                other,
                q("unknown_limit", None, UsageApi),
                m("credits", 10, UsageApi)
            ]
        ),
        s0
    );
    assert_eq!(chk("sonnet", &[m("credits", 10, Rejection)], &[]), s0);
    let sub = [q("subscription", None, Rejection)];
    assert_eq!(chk("sonnet", &sub, &[]), s0);
    assert_eq!(
        chk("sonnet", &sub, &[m("five_hour", 10, UsageApi)]),
        park(min10, "five_hour")
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (base, srv) = serve(Router::new().route(
        "/responses",
        post(move || {
            let ord = c.fetch_add(1, Ordering::SeqCst);
            async move {
                if ord == 0 {
                    let h = [
                        ("x-codex-primary-used-percent", "100"),
                        ("x-codex-primary-reset-after-seconds", "36000"),
                    ];
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        h,
                        axum::Json(json!({"error":{"code":"server_error"}})),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(json!({"error":{"code":"rate_limit_exceeded"}})),
                    )
                        .into_response()
                }
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir()?;
    let auth = dir.path().join("auth.json");
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"synthetic","account_id":"synthetic"}}"#,
    )?;
    let mut reg = ProviderRegistry::new(
        "codex",
        Arc::new(ResponsesProvider::codex_auth(auth, base)?),
    );
    reg.set_retry_policy(RetryPolicy {
        max_attempts: 2,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        yield_rate_limits: false,
    });
    let err = reg
        .generate(user_req(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap_err();
    srv.abort();
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        matches!(typed.kind, ProviderErrorKind::RateLimit { .. })
            && (typed.quota[0].window.as_str(), calls.load(Ordering::SeqCst)) == ("primary", 2)
            && classify_limit(
                &typed.quota[0].account,
                "synthetic",
                &err,
                &[],
                Utc::now(),
                Duration::from_secs(3600)
            ) == LimitAction::Short(Duration::ZERO)
    );
    let store = Store::in_memory()?;
    let host = QuotaHost::new(store.clone(), Duration::ZERO)?;
    let mut pending = Some(err);
    let e = host
        .execute(
            "alias",
            "shared",
            "synthetic",
            CancellationToken::new(),
            || std::future::ready(Err::<ModelResponse, _>(pending.take().unwrap())),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("window primary")
            && e.to_string().contains("maximum wait exceeded")
            && host.latest("shared").len() == 1
            && store.quota_history()?.len() == 1
    );

    let calls2 = Arc::new(AtomicUsize::new(0));
    let c2 = calls2.clone();
    let (base2, srv2) = serve(Router::new().route("/messages", post(move || {
        let ord = c2.fetch_add(1, Ordering::SeqCst);
        async move {
            if ord == 0 {
                let h = [("anthropic-ratelimit-requests-limit", "100"), ("anthropic-ratelimit-requests-remaining", "0"), ("anthropic-ratelimit-requests-reset", "2028-01-01T00:00:00Z")];
                let b = json!({"content":[{"type":"text","text":"visible"}],"stop_reason":"max_tokens","usage":{"input_tokens":5,"output_tokens":1}});
                (StatusCode::OK, h, axum::Json(b)).into_response()
            } else {
                let h = [("anthropic-ratelimit-tokens-limit", "100"), ("anthropic-ratelimit-tokens-remaining", "0"), ("anthropic-ratelimit-tokens-reset", "2029-01-01T00:00:00Z")];
                (StatusCode::TOO_MANY_REQUESTS, h, axum::Json(json!({"error":{"type":"rate_limit_error"}}))).into_response()
            }
        }
    }))).await;
    let err2 = MessagesProvider::api_key("synthetic", base2)?
        .generate(user_req(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap_err();
    srv2.abort();
    let typed2 = ProviderError::of(&err2).unwrap().clone();
    assert!(
        typed2.published
            && typed2.quota.len() == 2
            && calls2.load(Ordering::SeqCst) == 2
            && typed2.quota[0].window == "tokens"
            && typed2.quota[1].window == "requests"
    );
    let reset = DateTime::parse_from_rfc3339(typed2.quota[0].resets_at.as_deref().unwrap())?
        .with_timezone(&Utc);
    let policy_err = err2.context(typed2.clone().with_published(false));
    assert_eq!(
        classify_limit(
            &typed2.quota[0].account,
            "synthetic",
            &policy_err,
            &[],
            Utc::now(),
            Duration::from_secs(10 * 365 * 86400)
        ),
        park(reset, "tokens")
    );
    Ok(())
}

#[tokio::test]
async fn in_process_wait_max_wait_spend_cap_and_cancellation() -> Result<()> {
    let (store, sid, p, h) = mem_park(Utc::now() + chrono::Duration::milliseconds(40), false, 10)?;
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
                    "quota_scheduling::restart_process_fixture",
                    "--nocapture",
                ])
                .env("BUBBLEPAW_QUOTA_TEST_DIR", root.path())
                .env("BUBBLEPAW_QUOTA_TEST_PHASE", phase)
                .env("BUBBLEPAW_QUOTA_TEST_MODE", resume_phase)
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
            park_provider(0, Utc::now() + chrono::Duration::milliseconds(300), false).0,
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
        if std::env::var("BUBBLEPAW_QUOTA_TEST_MODE").as_deref() == Ok("explicit") {
            let mut wait = store.quota_wait(&sid)?.unwrap();
            wait.resume_at = (Utc::now() - chrono::Duration::milliseconds(50)).to_rfc3339();
            store.put_quota_wait(&wait)?;
        }
        std::process::exit(0);
    }
    let wait = store.pending_quota_waits()?.pop().unwrap();
    let reset = DateTime::parse_from_rfc3339(&wait.resume_at)?.with_timezone(&Utc);
    let (p, calls) = park_provider(1, reset, false);
    let h = harness(store.clone(), p, 60)?;
    if phase == "explicit" {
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
