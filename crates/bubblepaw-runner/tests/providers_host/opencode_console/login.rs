use super::*;

#[tokio::test]
async fn device_login_pending_slow_down_secrets_and_expiry() {
    let fake = Arc::new(Fake::default());
    let replies = [
        (400, json!({"error": "authorization_pending"})),
        (400, json!({"error": "slow_down"})),
        granted("acc-secret-1", "ref-secret-1"),
    ];
    fake.token_replies.lock().unwrap().extend(replies);
    let (base, srv) = serve(fake).await;
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let r = sleeps.clone();
    let sleeper: Sleeper = Arc::new(move |d| {
        r.lock().unwrap().push(d.as_secs());
        Box::pin(async {})
    });
    let mut out = Vec::new();
    let c = ConsoleClient::with_base_url(&base).unwrap();
    let cred = c.device_login(&mut out, &sleeper).await.unwrap();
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
    let c2 = ConsoleClient::with_base_url(&base2).unwrap();
    let err = c2
        .device_login(&mut Vec::new(), &sleeper)
        .await
        .unwrap_err();
    srv2.abort();
    assert!(format!("{err:#}").contains("bubblepaw login opencode"));
}

#[test]
fn credential_file_go_status_and_window_classification() {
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

    let bill = json!({"billingMode":"prepaid","balanceMicroCents":"1032160675","availableMicroCents":"1032160675"});
    let st = go_status("53819227", "2026-10-21T15:00:00Z", true);
    let r = parse_go_status("opencode", "opencode", &st, Some(&bill), now());
    let wins: Vec<_> = r.iter().map(|x| x.window.as_str()).collect();
    assert_eq!(wins, ["five_hour", "week", "month", "credits"]);
    assert!((r[1].used_percent - 25.0).abs() < 1e-9 && r[3].balance.as_deref() == Some("10.32"));
    let empty = json!({"access":{"meters":{}}});
    assert!(parse_go_status("opencode", "opencode", &empty, None, now()).is_empty());

    let t = Utc::now();
    let reset = t + Duration::hours(2);
    let mk = |w: &str, u| QuotaReading {
        provider: "opencode".into(),
        account: "opencode".into(),
        window: w.into(),
        used_percent: u,
        resets_at: Some(reset.to_rfc3339()),
        observed_at: t.to_rfc3339(),
        source: QuotaSource::UsageApi,
        balance: None,
    };
    let kind = ProviderErrorKind::RateLimit { resets_at: None };
    let rl: anyhow::Error = ProviderError::new(kind, "rejected").into();
    let day = StdDuration::from_secs(86_400);
    let p_act = classify_limit("opencode", "glm-5", &rl, &[mk("five_hour", 100.0)], t, day);
    assert_eq!(
        p_act,
        LimitAction::Park {
            resume_at: reset,
            window: "five_hour".into()
        }
    );
    let cr = QuotaReading {
        resets_at: None,
        balance: Some("0.00".into()),
        ..mk("credits", 100.0)
    };
    let s_act = classify_limit("opencode", "glm-5", &rl, &[cr, mk("week", 40.0)], t, day);
    assert!(matches!(s_act, LimitAction::Short(_)));
}

#[tokio::test]
async fn opencode_429_with_exhausted_five_hour_parks_until_reset() {
    let dir = tempfile::tempdir().unwrap();
    let path = credential_path(dir.path(), "opencode").unwrap();
    write_credential(
        &path,
        &credential("acc-live", "ref-live", Utc::now() + Duration::days(20)),
    )
    .unwrap();
    let fake = Arc::new(Fake::default());
    let reset = Utc::now() + Duration::milliseconds(350);
    *fake.go_body.lock().unwrap() = go_status("4800000000", &reset.to_rfc3339(), false);
    let (base, srv) = serve(fake.clone()).await;
    let c = ConsoleClient::with_base_url(&base).unwrap();
    let poller = OpenCodeUsagePoller::new("opencode", "opencode", &path, c).unwrap();
    let store = Store::open_data_dir(dir.path().join("data")).unwrap();
    let host = QuotaHost::new(store, StdDuration::from_secs(60))
        .unwrap()
        .with_opencode_poller(poller);
    let calls = AtomicUsize::new(0);
    let resp = host
        .execute(
            "opencode",
            "opencode",
            "deepseek-v4.1-flash",
            CancellationToken::new(),
            || {
                let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                let rl: anyhow::Error = ProviderError::new(
                    ProviderErrorKind::RateLimit { resets_at: None },
                    "rejected",
                )
                .into();
                async move {
                    if first {
                        Err(rl)
                    } else {
                        Ok(ModelResponse {
                            text: "ok".into(),
                            ..Default::default()
                        })
                    }
                }
            },
        )
        .await
        .unwrap();
    srv.abort();
    assert!(resp.text == "ok" && calls.load(Ordering::SeqCst) == 2 && Utc::now() >= reset);
    assert!(
        fake.go_calls.load(Ordering::SeqCst) == 1
            && host
                .latest("opencode")
                .iter()
                .any(|r| r.window == "five_hour" && r.used_percent == 100.0)
    );
}
