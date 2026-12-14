//! Local HTTP acceptance: no provider credentials or paid model calls.
use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};
use bubblepaw_core::{
    CancellationToken, Provider, ProviderError, ProviderErrorKind, QuotaReading, QuotaSource, Store,
};
use bubblepaw_runner::{
    provider::{
        MessagesProvider, ProviderRegistry, ResponsesProvider, RetryPolicy, is_terminal_quota_error,
    },
    quota::QuotaHost,
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn quota_host(dir: &std::path::Path) -> (Store, QuotaHost) {
    let store = Store::open_data_dir(dir).unwrap();
    let host = QuotaHost::new(store.clone(), Duration::ZERO).unwrap();
    (store, host)
}

#[path = "provider_quota/balance_history.rs"]
mod balance_history;

#[tokio::test]
async fn codex_and_anthropic_quota_headers_and_zero_reset_work() {
    for (ex, pct, reset, exp_reset) in [(false, "72", "3600", true), (true, "100", "0", false)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let app = Router::new().route("/responses", post(move || {
            c.fetch_add(1, Ordering::SeqCst);
            async move {
                let (st, body) = if ex {
                    (StatusCode::TOO_MANY_REQUESTS, json!({"error":{"code":"rate_limit_exceeded"}}).to_string())
                } else {
                    let ok = json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":4,"output_tokens":1}}});
                    (StatusCode::OK, format!("data: {ok}\n\n"))
                };
                (st, [("content-type", "text/event-stream"), ("x-codex-primary-used-percent", pct), ("x-codex-primary-window-minutes", "300"), ("x-codex-primary-reset-after-seconds", reset)], body).into_response()
            }
        }));
        let (base, srv) = crate::serve(app).await;
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        crate::write_codex_auth(&auth);
        let res = ResponsesProvider::codex_auth(&auth, base)
            .unwrap()
            .generate(
                crate::user_req("synthetic", "hello"),
                Arc::new(|_| {}),
                CancellationToken::new(),
            )
            .await;
        srv.abort();
        let quota = if ex {
            let e = res.unwrap_err();
            let t = ProviderError::of(&e).unwrap();
            assert!(matches!(t.kind, ProviderErrorKind::RateLimit { .. }));
            t.quota.clone()
        } else {
            res.unwrap().quota
        };
        assert!(
            quota.len() == 1
                && quota[0].window == "primary"
                && quota[0].resets_at.is_some() == exp_reset
        );
        assert_eq!(
            (quota[0].used_percent, calls.load(Ordering::SeqCst)),
            (pct.parse().unwrap(), 1)
        );
    }

    for (exhausted, opencode) in [(false, false), (true, false), (false, true)] {
        let app = Router::new().route("/messages", post(move || async move {
            let st = if exhausted { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::OK };
            let body = if exhausted { json!({"error":{"type":"rate_limit_error"}}) } else { json!({"content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":1}}) };
            (st, [("anthropic-ratelimit-requests-limit", "200"), ("anthropic-ratelimit-requests-remaining", if exhausted { "0" } else { "50" }), ("anthropic-ratelimit-requests-reset", "2026-10-21T00:00:00Z")], axum::Json(body))
        }));
        let (base, srv) = crate::serve(app).await;
        let mut prov = MessagesProvider::api_key("s", base).unwrap();
        if opencode {
            prov = prov.with_opencode_route();
        }
        let res = prov
            .generate(
                crate::user_req("synthetic", "hello"),
                Arc::new(|_| {}),
                CancellationToken::new(),
            )
            .await;
        srv.abort();
        let quota = if exhausted {
            ProviderError::of(&res.unwrap_err()).unwrap().quota.clone()
        } else {
            res.unwrap().quota
        };
        if opencode {
            assert!(quota.is_empty());
        } else {
            assert!(
                quota[0].used_percent == if exhausted { 100.0 } else { 75.0 }
                    && quota[0].source == QuotaSource::ResponseHeaders
            );
        }
    }
}

#[tokio::test]
async fn billing_and_explicit_nonretryable_429_and_backoff_cancellation() {
    for (payload, explicit) in [
        (
            json!({"error":{"code":"insufficient_quota","message":"synthetic"}}),
            false,
        ),
        (
            json!({"error":{"type":"rate_limit_error","retryable":false}}),
            true,
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let app = Router::new().route(
            "/responses",
            post(move || {
                c.fetch_add(1, Ordering::SeqCst);
                let p = payload.clone();
                async move { (StatusCode::TOO_MANY_REQUESTS, axum::Json(p)) }
            }),
        );
        let (base, srv) = crate::serve(app).await;
        let err = ResponsesProvider::api_key("s", base)
            .unwrap()
            .generate(
                crate::user_req("synthetic", "hello"),
                Arc::new(|_| {}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        srv.abort();
        let typed = ProviderError::of(&err).unwrap();
        assert!(
            is_terminal_quota_error(typed)
                && !typed.retryable()
                && calls.load(Ordering::SeqCst) == 1
        );
        if explicit {
            assert!(
                typed
                    .message
                    .starts_with("provider marked request non-retryable")
            );
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            c.fetch_add(1, Ordering::SeqCst);
            async move {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [
                        ("x-codex-primary-used-percent", "42"),
                        ("retry-after", "60"),
                    ],
                    axum::Json(json!({"error":{"code":"server_error"}})),
                )
            }
        }),
    );
    let (base, srv) = crate::serve(app).await;
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth.json");
    crate::write_codex_auth(&auth);
    let mut reg = ProviderRegistry::new(
        "codex",
        Arc::new(ResponsesProvider::codex_auth(&auth, base).unwrap()),
    );
    reg.set_retry_policy(RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_secs(120),
        yield_rate_limits: false,
    });
    let cancel = CancellationToken::new();
    let work = bubblepaw_core::capture_request_usage(
        "s",
        None,
        bubblepaw_core::RequestKind::Main,
        async {
            let fut = reg.generate(
                crate::user_req("synthetic", "hello"),
                Arc::new(|_| {}),
                cancel.clone(),
            );
            tokio::pin!(fut);
            tokio::select! {
                r = &mut fut => r,
                _ = async { while bubblepaw_core::request_usage_count() != Some(1) { tokio::task::yield_now().await; } cancel.cancel(); } => fut.await,
            }
        },
    );
    let (res, attempts) = tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .unwrap();
    srv.abort();
    let err = res.unwrap_err();
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.message == "cancelled"
            && typed.quota[0].used_percent == 42.0
            && attempts.len() == 1
            && calls.load(Ordering::SeqCst) == 1
    );
}
