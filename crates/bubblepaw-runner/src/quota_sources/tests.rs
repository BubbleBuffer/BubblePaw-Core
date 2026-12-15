use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-20T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn sdk_success_unified_and_rejection_use_reported_window() {
    let readings = parse_claude_rate_limit(
        "claude-code",
        "a",
        &json!({"status":"allowed_warning","utilization":0.72,"rateLimitType":"five_hour","resetsAt":1792490400,"unifiedWindows":{"seven_day":{"utilization":0.13,"resetsAt":1792490400}}}),
        now(),
    );
    assert_eq!(readings.len(), 2);
    assert_eq!(readings[0].used_percent, 13.0);
    assert_eq!(readings[1].used_percent, 72.0);
    let rejection = parse_claude_rate_limit(
        "claude-code",
        "a",
        &json!({"status":"rejected","rateLimitType":"seven_day"}),
        now(),
    );
    assert_eq!(rejection[0].used_percent, 100.0);
    assert_eq!(rejection[0].source, QuotaSource::Rejection);
    assert!(rejection[0].resets_at.is_none());
    assert!(
        parse_claude_rate_limit("claude-code", "a", &json!({"status":"allowed"}), now()).is_empty()
    );
    // Extra usage can be disabled while the subscription request is allowed.
    // Its status alone is not evidence that any usage bucket is 100% used.
    assert!(
        parse_claude_rate_limit(
            "claude-code",
            "a",
            &json!({"status":"allowed","overageStatus":"rejected","overageDisabledReason":"overage_not_provisioned"}),
            now(),
        )
        .is_empty()
    );
}

#[test]
fn usage_api_percent_is_not_sdk_fraction() {
    let readings = parse_claude_usage(
        "claude-code",
        "a",
        &json!({"five_hour":{"utilization":0.5,"resets_at":"2026-10-20T13:00:00Z"}, "seven_day":{"utilization":95.0,"resets_at":null}, "access_token":"ignored", "bad":{"utilization":101}}),
        now(),
    );
    assert_eq!(readings.len(), 2);
    assert_eq!(readings[0].used_percent, 0.5);
    assert_eq!(readings[1].used_percent, 95.0);
}

#[test]
fn usage_api_limits_keep_distinct_scopes_without_arbitrary_fields() {
    let readings = parse_claude_usage(
        "claude-code",
        "a",
        &json!({"limits":[
            {"kind":"weekly_scoped","percent":42.0,"resets_at":"2026-10-24T12:00:00Z","scope":"sonnet"},
            {"kind":"weekly_scoped","percent":63.0,"resets_at":null,"scope":{"model":{"display_name":"Claude Opus"},"private":"ignored"}},
            {"kind":"weekly_scoped","percent":101,"scope":"invalid-meter"},
            {"kind":"bad space","percent":20},
            {"kind":"unknown_reset","percent":0,"resets_at":"broken","scope":"safe"}
        ]}),
        now(),
    );
    assert_eq!(readings.len(), 3);
    assert_eq!(readings[0].window, "weekly_scoped:sonnet");
    assert_eq!(readings[0].used_percent, 42.0);
    assert!(readings[0].resets_at.is_some());
    assert_eq!(readings[1].window, "weekly_scoped:Claude Opus");
    assert_eq!(readings[1].used_percent, 63.0);
    assert!(readings[1].resets_at.is_none());
    assert_eq!(readings[2].used_percent, 0.0);
    assert!(readings[2].resets_at.is_none());
}

fn credentials(path: &Path, token: &str, expiry: DateTime<Utc>) {
    std::fs::write(
        path,
        json!({"claudeAiOauth":{"accessToken":token,"expiresAt":expiry.timestamp_millis(),"refreshToken":"never-read-or-used"}}).to_string(),
    )
    .unwrap();
}

async fn fake_poller(
    path: &Path,
    statuses: Vec<u16>,
) -> (
    ClaudeUsagePoller,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let app = Router::new().route(
        "/api/oauth/usage",
        get(move |headers: HeaderMap| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            let code = statuses[index.min(statuses.len() - 1)];
            async move {
                assert!(
                    headers["authorization"]
                        .to_str()
                        .unwrap()
                        .starts_with("Bearer synthetic-")
                );
                assert_eq!(headers["anthropic-beta"], "oauth-2025-04-20");
                (
                    StatusCode::from_u16(code).unwrap(),
                    axum::Json(json!({"five_hour":{"utilization":25,"resets_at":"2026-10-20T13:00:00Z"},"seven_day":{"utilization":50,"resets_at":"2026-10-24T12:00:00Z"}})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut poller = ClaudeUsagePoller::new("claude-code", "a", path).unwrap();
    poller.endpoint = format!("http://{addr}/api/oauth/usage");
    (poller, calls, server)
}

#[tokio::test]
async fn oauth_staleness_force_floor_and_read_only_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(".credentials.json");
    credentials(&path, "synthetic-one", now() + Duration::hours(1));
    let original = std::fs::read(&path).unwrap();
    let original_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let (poller, calls, server) = fake_poller(&path, vec![200]).await;
    assert_eq!(
        poller
            .poll_if_stale(now(), Some(&now().to_rfc3339()), false)
            .await
            .status,
        UsagePollStatus::Fresh
    );
    let outcome = poller.poll_if_stale(now(), None, false).await;
    assert_eq!(outcome.status, UsagePollStatus::Ok);
    assert_eq!(outcome.readings.len(), 2);
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::seconds(59), None, true)
            .await
            .status,
        UsagePollStatus::Floor
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::seconds(60), None, false)
            .await
            .status,
        UsagePollStatus::Fresh
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::seconds(60), None, true)
            .await
            .status,
        UsagePollStatus::Ok
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        original_modified
    );
    server.abort();
}

#[tokio::test]
async fn oauth_unauthorized_pauses_until_credentials_change_even_forced() {
    for status in [401, 403] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".credentials.json");
        credentials(&path, "synthetic-one", now() + Duration::hours(1));
        let (poller, calls, server) = fake_poller(&path, vec![status, 200]).await;
        assert_eq!(
            poller.poll_if_stale(now(), None, true).await.status,
            UsagePollStatus::Unauthorized
        );
        assert_eq!(
            poller
                .poll_if_stale(now() + Duration::minutes(10), None, true)
                .await
                .status,
            UsagePollStatus::Unauthorized
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        credentials(&path, "synthetic-two", now() + Duration::hours(1));
        assert_eq!(
            poller
                .poll_if_stale(now() + Duration::minutes(10), None, true)
                .await
                .status,
            UsagePollStatus::Ok
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.abort();
    }
}

#[tokio::test]
async fn oauth_expired_credentials_and_failure_backoff() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(".credentials.json");
    credentials(&path, "synthetic-one", now());
    let (poller, calls, server) = fake_poller(&path, vec![429, 500, 200]).await;
    assert_eq!(
        poller.poll_if_stale(now(), None, true).await.status,
        UsagePollStatus::LoginExpired
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    credentials(&path, "synthetic-two", now() + Duration::hours(1));
    assert_eq!(
        poller.poll_if_stale(now(), None, true).await.http_status,
        Some(429)
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::minutes(4), None, true)
            .await
            .status,
        UsagePollStatus::Backoff
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::minutes(5), None, true)
            .await
            .http_status,
        Some(500)
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::minutes(14), None, true)
            .await
            .status,
        UsagePollStatus::Backoff
    );
    assert_eq!(
        poller
            .poll_if_stale(now() + Duration::minutes(15), None, true)
            .await
            .status,
        UsagePollStatus::Ok
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    server.abort();
}
