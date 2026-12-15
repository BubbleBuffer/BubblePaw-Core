//! OpenCode Console login and Go quota against a local fake console on 127.0.0.1.
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use bubblepaw_core::{
    CancellationToken, ModelResponse, ProviderError, ProviderErrorKind, QuotaReading, QuotaSource,
    Store,
};
use bubblepaw_runner::{
    opencode_console::{
        ConsoleClient, ConsoleCredential, OpenCodeUsagePoller, Sleeper, credential_path,
        delete_credential, parse_go_status, read_credential, write_credential,
    },
    quota::{LimitAction, QuotaHost, classify_limit},
    quota_sources::{UsagePollOutcome, UsagePollStatus},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration as StdDuration,
};

#[derive(Default)]
struct Fake {
    token_replies: Mutex<VecDeque<(u16, Value)>>,
    go_codes: Mutex<VecDeque<u16>>,
    go_body: Mutex<Value>,
    go_tokens: Mutex<Vec<String>>,
    go_calls: AtomicUsize,
}
fn check_headers(h: &HeaderMap) -> String {
    assert!(
        h["user-agent"].to_str().unwrap().starts_with("bubblepaw/") && h["x-org-id"] == "org_1"
    );
    h["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap()
        .to_owned()
}
async fn serve(fake: Arc<Fake>) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/console/auth/device/code", post(|| async {
            Json(json!({"device_code":"dev-secret-code","user_code":"ABCD-EFGH","verification_uri_complete":"device?code=ABCD-EFGH","interval":5,"expires_in":600}))
        }))
        .route("/console/auth/device/token", post(|State(f): State<Arc<Fake>>, Json(_): Json<Value>| async move {
            let (c, r) = f.token_replies.lock().unwrap().pop_front().unwrap_or((500, json!({})));
            (StatusCode::from_u16(c).unwrap(), Json(r))
        }))
        .route("/console/api/go/status", get(|State(f): State<Arc<Fake>>, h: HeaderMap| async move {
            f.go_calls.fetch_add(1, Ordering::SeqCst);
            f.go_tokens.lock().unwrap().push(check_headers(&h));
            let c = f.go_codes.lock().unwrap().pop_front().unwrap_or(200);
            (StatusCode::from_u16(c).unwrap(), Json(f.go_body.lock().unwrap().clone()))
        }))
        .route("/console/api/billing/status", get(|h: HeaderMap| async move {
            check_headers(&h);
            Json(json!({"billingMode":"prepaid","balanceMicroCents":"1032160675","availableMicroCents":"1032160675"}))
        }))
        .with_state(fake);
    let (base, h) = crate::serve(app).await;
    (format!("{base}/console/"), h)
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-21T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}
fn go_status(used: &str, resets_at: &str, use_balance: bool) -> Value {
    json!({"product":"go-plus","useBalance":use_balance,"access":{"startsAt":"2026-10-01T00:00:00Z","endsAt":"2026-11-01T00:00:00Z","meters":{
        "fiveHour":{"startsAt":"2026-10-21T10:00:00Z","resetsAt":resets_at,"limitMicroCents":"4800000000","usedMicroCents":used},
        "week":{"startsAt":"2026-10-19T00:00:00Z","resetsAt":"2026-10-26T00:00:00Z","limitMicroCents":"12000000000","usedMicroCents":"3000000000"},
        "month":{"resetsAt":"2026-11-01T00:00:00Z","limitMicroCents":"24000000000","usedMicroCents":"0"}}}})
}
fn granted(a: &str, r: &str) -> (u16, Value) {
    (
        200,
        json!({"access_token":a,"refresh_token":r,"expires_in":2_592_000,"org_id":"org_1","token_type":"Bearer"}),
    )
}
fn credential(a: &str, r: &str, exp: DateTime<Utc>) -> ConsoleCredential {
    ConsoleCredential {
        access_token: a.into(),
        refresh_token: r.into(),
        expires_at: exp,
        org_id: "org_1".into(),
    }
}

#[path = "opencode_console/login.rs"]
mod login;

struct Setup {
    fake: Arc<Fake>,
    srv: tokio::task::JoinHandle<()>,
    p: OpenCodeUsagePoller,
    _d: tempfile::TempDir,
    path: std::path::PathBuf,
}
impl Drop for Setup {
    fn drop(&mut self) {
        self.srv.abort();
    }
}
impl Setup {
    async fn poll(&self, secs: i64, seen: Option<&str>, force: bool) -> UsagePollOutcome {
        self.p
            .poll_if_stale(now() + Duration::seconds(secs), seen, force)
            .await
    }
}
async fn setup(stored: Option<ConsoleCredential>) -> Setup {
    let _d = tempfile::tempdir().unwrap();
    let path = credential_path(_d.path(), "opencode").unwrap();
    if let Some(c) = stored {
        write_credential(&path, &c).unwrap();
    }
    let fake = Arc::new(Fake::default());
    *fake.go_body.lock().unwrap() = go_status("53819227", "2026-10-21T15:00:00Z", true);
    let (base, srv) = serve(fake.clone()).await;
    let p = OpenCodeUsagePoller::new(
        "opencode",
        "opencode",
        &path,
        ConsoleClient::with_base_url(&base).unwrap(),
    )
    .unwrap();
    Setup {
        fake,
        srv,
        p,
        _d,
        path,
    }
}
fn stored_tokens(path: &Path) -> (String, String) {
    let (c, _) = read_credential(path).unwrap();
    (c.access_token, c.refresh_token)
}

#[tokio::test]
async fn polling_freshness_floor_token_refresh_and_backoff_contracts() {
    let s0 = setup(None).await;
    assert_eq!(
        s0.poll(0, None, true).await.status,
        UsagePollStatus::CredentialsUnavailable
    );
    assert_eq!(s0.fake.go_calls.load(Ordering::SeqCst), 0);

    let s = setup(Some(credential(
        "acc-live",
        "ref-live",
        now() + Duration::days(20),
    )))
    .await;
    assert_eq!(
        s.poll(0, Some(&now().to_rfc3339()), false).await.status,
        UsagePollStatus::Fresh
    );
    assert_eq!(s.poll(0, None, false).await.readings.len(), 4);
    assert_eq!(s.poll(59, None, true).await.status, UsagePollStatus::Floor);
    assert_eq!(s.poll(60, None, true).await.status, UsagePollStatus::Ok);
    assert_eq!(s.fake.go_calls.load(Ordering::SeqCst), 2);

    let sr = setup(Some(credential("acc-old", "ref-old", now()))).await;
    sr.fake
        .token_replies
        .lock()
        .unwrap()
        .push_back(granted("acc-new", "ref-new"));
    let out = sr.poll(0, None, true).await;
    assert_eq!(out.status, UsagePollStatus::Ok);
    assert_eq!(
        stored_tokens(&sr.path),
        ("acc-new".into(), "ref-new".into())
    );
    assert!(
        out.readings
            .iter()
            .all(|r| !serde_json::to_string(r).unwrap().contains("acc-"))
    );

    let s401 = setup(Some(credential(
        "acc-old",
        "ref-old",
        now() + Duration::days(20),
    )))
    .await;
    s401.fake
        .go_codes
        .lock()
        .unwrap()
        .extend([401, 200, 401, 401]);
    s401.fake
        .token_replies
        .lock()
        .unwrap()
        .extend([granted("acc-new", "ref-new"), granted("acc-3", "ref-3")]);
    assert_eq!(s401.poll(0, None, true).await.status, UsagePollStatus::Ok);
    assert_eq!(*s401.fake.go_tokens.lock().unwrap(), ["acc-old", "acc-new"]);
    let unauth = s401.poll(600, None, true).await;
    assert_eq!(unauth.status, UsagePollStatus::Unauthorized);
    assert!(unauth.message.unwrap().contains("bubblepaw login opencode"));

    let sg = setup(Some(credential("acc-old", "ref-old", now()))).await;
    sg.fake
        .token_replies
        .lock()
        .unwrap()
        .push_back((400, json!({"error":"invalid_grant"})));
    assert_eq!(
        sg.poll(0, None, true).await.status,
        UsagePollStatus::LoginExpired
    );
    assert!(sg.poll(3600, None, true).await.message.is_none());
    write_credential(
        &sg.path,
        &credential("acc-login", "ref-login", now() + Duration::days(30)),
    )
    .unwrap();
    assert_eq!(sg.poll(3600, None, true).await.status, UsagePollStatus::Ok);

    let sb = setup(Some(credential(
        "acc-live",
        "ref-live",
        now() + Duration::days(20),
    )))
    .await;
    sb.fake.go_codes.lock().unwrap().extend([500, 429]);
    assert_eq!(
        sb.poll(0, None, true).await.status,
        UsagePollStatus::Backoff
    );
    assert_eq!(
        sb.poll(240, None, true).await.status,
        UsagePollStatus::Backoff
    );
    assert_eq!(sb.fake.go_calls.load(Ordering::SeqCst), 1);
}
