use super::*;

fn credit_reading(acct: &str, at: &str, bal: &str) -> QuotaReading {
    QuotaReading {
        provider: "codex".into(),
        account: acct.into(),
        window: "credits".into(),
        used_percent: 0.0,
        resets_at: None,
        observed_at: at.into(),
        source: QuotaSource::ResponseHeaders,
        balance: Some(bal.into()),
    }
}
fn sec_reading(acct: &str, at: &str, pct: f64) -> QuotaReading {
    QuotaReading {
        window: "secondary".into(),
        balance: None,
        used_percent: pct,
        ..credit_reading(acct, at, "0")
    }
}

#[test]
fn changed_meter_carries_freshest_balance_and_preserves_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (store, host) = quota_host(&data);
    host.observe(
        "codex",
        "personal",
        &[credit_reading("personal", "2026-10-21T00:00:00Z", "100.00")],
    )
    .unwrap();
    host.observe(
        "codex",
        "personal",
        &[
            sec_reading("personal", "2026-10-21T00:00:10Z", 25.0),
            credit_reading("personal", "2026-10-21T00:00:10Z", "90.00"),
        ],
    )
    .unwrap();
    let tx = store.storage_stats().unwrap().catalog_transaction_count;
    host.observe(
        "codex",
        "personal",
        &[credit_reading("personal", "2026-10-21T00:00:11Z", "89.00")],
    )
    .unwrap();
    assert_eq!(store.storage_stats().unwrap().catalog_transaction_count, tx);
    let rows = store.quota_history().unwrap();
    assert!(rows.len() == 2 && rows[1].balance.as_deref() == Some("90.00"));

    host.observe(
        "codex",
        "personal",
        &[credit_reading("personal", "2026-10-21T00:00:05Z", "7.00")],
    )
    .unwrap();
    assert_eq!(
        host.latest_balance("personal"),
        Some(("89.00".into(), "2026-10-21T00:00:11Z".into()))
    );
    drop((host, store));
    let (store, host) = quota_host(&data);
    let sec = host
        .latest("personal")
        .into_iter()
        .find(|r| r.window == "secondary")
        .unwrap();
    assert!(sec.balance.as_deref() == Some("90.00") && sec.observed_at == "2026-10-21T00:00:10Z");

    host.observe(
        "codex",
        "other",
        &[credit_reading("other", "2026-10-21T00:00:00Z", "100.00")],
    )
    .unwrap();
    host.observe(
        "codex",
        "other",
        &[
            credit_reading("other", "2026-10-21T00:00:20Z", "90.00"),
            sec_reading("other", "2026-10-21T00:00:05Z", 25.0),
        ],
    )
    .unwrap();
    let last = store.quota_history().unwrap().pop().unwrap();
    assert!(
        last.observed_at == "2026-10-21T00:00:05Z" && last.balance.as_deref() == Some("100.00")
    );
}
