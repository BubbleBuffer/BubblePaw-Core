//! OpenCode Console login and Go quota against a local fake console on 127.0.0.1.
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use bubblepaw_runner::{
    opencode_console::{
        ConsoleClient, ConsoleCredential, OpenCodeUsagePoller, Sleeper, credential_path,
        delete_credential, parse_go_status, read_credential, write_credential,
    },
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

fn go_status(used: &str, resets_at: &str) -> Value {
    json!({"product":"go-plus","useBalance":true,"access":{"startsAt":"2026-10-01T00:00:00Z","endsAt":"2026-11-01T00:00:00Z","meters":{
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
    *fake.go_body.lock().unwrap() = go_status("53819227", "2026-10-21T15:00:00Z");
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
async fn device_login_credentials_redaction_and_go_status() {
    let dir = tempfile::tempdir().unwrap();
    let path = credential_path(dir.path(), "opencode").unwrap();
    assert!(path.ends_with("auth/opencode-console-opencode.json"));
    assert!(credential_path(dir.path(), "../x").is_err());
    let stored = credential("acc-a", "ref-a", now());
    write_credential(&path, &stored).unwrap();
    assert_eq!(read_credential(&path).unwrap().0, stored);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(delete_credential(&path).unwrap() && !delete_credential(&path).unwrap());

    let fake = Arc::new(Fake::default());
    fake.token_replies.lock().unwrap().extend([
        (400, json!({"error": "authorization_pending"})),
        (400, json!({"error": "slow_down"})),
        granted("acc-secret-1", "ref-secret-1"),
    ]);
    let (base, srv) = serve(fake).await;
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let r = sleeps.clone();
    let sleeper: Sleeper = Arc::new(move |d| {
        r.lock().unwrap().push(d.as_secs());
        Box::pin(async {})
    });
    let mut out = Vec::new();
    let cred = ConsoleClient::with_base_url(&base)
        .unwrap()
        .device_login(&mut out, &sleeper)
        .await
        .unwrap();
    srv.abort();
    let out = String::from_utf8(out).unwrap();
    assert!(cred.access_token == "acc-secret-1" && *sleeps.lock().unwrap() == [5, 5, 10]);
    assert!(out.contains("/console/device?code=ABCD-EFGH") && !out.contains("acc-secret-1"));
    assert!(!format!("{cred:?}").contains("acc-secret-1"));

    let fake2 = Arc::new(Fake::default());
    fake2
        .token_replies
        .lock()
        .unwrap()
        .push_back((400, json!({"error": "expired_token"})));
    let (base2, srv2) = serve(fake2).await;
    let err = ConsoleClient::with_base_url(&base2)
        .unwrap()
        .device_login(&mut Vec::new(), &sleeper)
        .await
        .unwrap_err();
    srv2.abort();
    assert!(format!("{err:#}").contains("bubblepaw login opencode"));

    let bill = json!({"billingMode":"prepaid","balanceMicroCents":"1032160675","availableMicroCents":"1032160675"});
    let st = go_status("53819227", "2026-10-21T15:00:00Z");
    let readings = parse_go_status("opencode", "opencode", &st, Some(&bill), now());
    let wins: Vec<_> = readings.iter().map(|x| x.window.as_str()).collect();
    assert_eq!(wins, ["five_hour", "week", "month", "credits"]);
    assert!(
        (readings[1].used_percent - 25.0).abs() < 1e-9
            && readings[3].balance.as_deref() == Some("10.32")
    );
    assert!(
        parse_go_status(
            "opencode",
            "opencode",
            &json!({"access":{"meters":{}}}),
            None,
            now()
        )
        .is_empty()
    );
}

#[tokio::test]
async fn poller_freshness_floor_refresh_redaction_401_and_backoff() {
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
    sb.fake.go_codes.lock().unwrap().push_back(500);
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
