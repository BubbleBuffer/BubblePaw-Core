//! The current rejection supplies scheduling evidence; earlier attempts do not.
use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};
use bubblepaw_core::{CancellationToken, Provider, ProviderError, ProviderErrorKind, Store};
use bubblepaw_runner::provider::{
    MessagesProvider, ProviderRegistry, ResponsesProvider, RetryPolicy,
};
use bubblepaw_runner::quota::{LimitAction, QuotaHost, classify_limit};
use chrono::{DateTime, Utc};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[tokio::test]
async fn retry_readings_do_not_name_a_later_429() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route(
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
    );
    let (base, srv) = crate::serve(app).await;
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth.json");
    crate::write_codex_auth(&auth);
    let prov = ResponsesProvider::codex_auth(auth, base).unwrap();
    let mut reg = ProviderRegistry::new("codex", Arc::new(prov));
    reg.set_retry_policy(RetryPolicy {
        max_attempts: 2,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        yield_rate_limits: false,
    });
    let err = reg
        .generate(
            crate::user_req("synthetic", "hello"),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    srv.abort();
    let typed = ProviderError::of(&err).unwrap();
    assert!(matches!(typed.kind, ProviderErrorKind::RateLimit { .. }));
    assert_eq!(
        (typed.quota[0].window.as_str(), calls.load(Ordering::SeqCst)),
        ("primary", 2)
    );
    assert_eq!(
        classify_limit(
            &typed.quota[0].account,
            "synthetic",
            &err,
            &[],
            Utc::now(),
            Duration::from_secs(3600)
        ),
        LimitAction::Short(Duration::ZERO)
    );

    let store = Store::in_memory().unwrap();
    let host = QuotaHost::new(store.clone(), Duration::ZERO).unwrap();
    let mut pending = Some(err);
    let e = host
        .execute(
            "alias",
            "shared",
            "synthetic",
            CancellationToken::new(),
            || {
                std::future::ready(Err::<bubblepaw_core::ModelResponse, _>(
                    pending.take().unwrap(),
                ))
            },
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("window primary") && e.to_string().contains("maximum wait exceeded")
    );
    assert!(host.latest("shared").len() == 1 && store.quota_history().unwrap().len() == 1);
}

#[tokio::test]
async fn successful_continuation_readings_do_not_name_a_later_429() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route("/messages", post(move || {
        let ord = c.fetch_add(1, Ordering::SeqCst);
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
    }));
    let (base, srv) = crate::serve(app).await;
    let err = MessagesProvider::api_key("synthetic", base)
        .unwrap()
        .generate(
            crate::user_req("synthetic", "hello"),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    srv.abort();
    let typed = ProviderError::of(&err).unwrap().clone();
    assert!(typed.published && typed.quota.len() == 2 && calls.load(Ordering::SeqCst) == 2);
    assert!(typed.quota[0].window == "tokens" && typed.quota[1].window == "requests");
    let reset = DateTime::parse_from_rfc3339(typed.quota[0].resets_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let policy_err = err.context(typed.clone().with_published(false));
    let act = classify_limit(
        &typed.quota[0].account,
        "synthetic",
        &policy_err,
        &[],
        Utc::now(),
        Duration::from_secs(10 * 365 * 86400),
    );
    assert_eq!(
        act,
        LimitAction::Park {
            resume_at: reset,
            window: "tokens".into()
        }
    );
}
