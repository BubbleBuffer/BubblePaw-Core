use bubblepaw_core::{QuotaReading, QuotaSource, Store};
use serde_json::Value;
use std::fs;

fn setup() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("config.toml"),
        "[providers.codex]\nauth_file = 'missing.json'\n",
    )
    .unwrap();
    let store = Store::open_data_dir(root.path().join("data")).unwrap();
    for (at, used, src, prov) in [
        (
            "2026-10-20T12:00:00Z",
            25.0,
            QuotaSource::SdkEvent,
            "claude-a",
        ),
        (
            "2026-10-20T13:00:00Z",
            25.0,
            QuotaSource::UsageApi,
            "claude-alias",
        ),
        (
            "2026-10-20T14:00:00Z",
            100.0,
            QuotaSource::Rejection,
            "claude-a",
        ),
    ] {
        let r = QuotaReading {
            provider: prov.into(),
            account: "shared".into(),
            window: "five_hour".into(),
            used_percent: used,
            resets_at: Some("2026-10-20T17:00:00Z".into()),
            observed_at: at.into(),
            source: src,
            balance: None,
        };
        store.record_quota(&r).unwrap();
    }
    let codex = QuotaReading {
        provider: "codex".into(),
        account: "personal".into(),
        window: "primary".into(),
        used_percent: 17.5,
        resets_at: None,
        observed_at: "2026-10-20T15:00:00Z".into(),
        source: QuotaSource::ResponseHeaders,
        balance: None,
    };
    store.record_quota(&codex).unwrap();
    root
}
fn run(root: &std::path::Path, args: &[&str]) -> String {
    crate::run_cli(root, &root.join("data"), args)
}
fn credit(win: &str, at: &str, bal: Option<&str>) -> QuotaReading {
    QuotaReading {
        provider: "codex".into(),
        account: "personal".into(),
        window: win.into(),
        used_percent: 0.0,
        resets_at: None,
        observed_at: at.into(),
        source: QuotaSource::ResponseHeaders,
        balance: bal.map(Into::into),
    }
}

#[test]
fn latest_and_export_contracts_are_offline_change_only_and_inclusive() {
    let root = setup();
    let db = root.path().join("data/catalog.db");
    let before = fs::read(&db).unwrap();
    let text = run(root.path(), &["quota"]);
    assert!(
        text.contains("ACCOUNT") && text.contains("SOURCE") && text.matches("shared").count() == 1
    );
    assert!(text.contains("100.0%") && text.contains("17.5%") && before == fs::read(&db).unwrap());

    let rows: Vec<Value> = run(root.path(), &["quota", "export"])
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(rows.len() == 3 && rows[2]["resets_at"].is_null());
    for row in &rows {
        assert!(
            row.as_object().unwrap().len() == 9
                && row["schema"] == "bubblepaw.quota.v1"
                && row["balance"].is_null()
        );
    }
    assert_eq!(
        run(
            root.path(),
            &["quota", "export", "--since", "2026-10-20T16:00:00+02:00"]
        )
        .lines()
        .count(),
        2
    );
    assert!(
        run(
            root.path(),
            &["quota", "export", "--since", "2026-10-21T00:00:00Z"]
        )
        .is_empty()
    );
    assert!(
        !crate::run_cli_raw(
            root.path(),
            &root.path().join("data"),
            &["quota", "export", "--since", "wrong"]
        )
        .status
        .success()
    );

    let r = credit("credits", "2026-10-21T00:00:00Z", Some("0012.500"));
    let now = chrono::DateTime::parse_from_rfc3339(&r.observed_at)
        .unwrap()
        .with_timezone(&chrono::Utc);
    let (mut tbl, mut exp) = (Vec::new(), Vec::new());
    bubblepaw_runner::quota_report::write_latest(std::slice::from_ref(&r), now, &mut tbl).unwrap();
    bubblepaw_runner::quota_report::write_jsonl(&[r], &mut exp).unwrap();
    let v: Value = serde_json::from_slice(&exp).unwrap();
    assert!(
        String::from_utf8(tbl)
            .unwrap()
            .contains("balance 0012.500 as of 2026-10-21T00:00:00Z")
    );
    assert!(v.as_object().unwrap().len() == 9 && v["balance"] == "0012.500");
}

#[test]
fn standalone_balance_uses_latest_piggybacked_or_last_stored_row() {
    let root = setup();
    let store = Store::open_data_dir(root.path().join("data")).unwrap();
    let host = bubblepaw_runner::quota::QuotaHost::new(
        store.clone(),
        std::time::Duration::from_secs(3600),
    )
    .unwrap();
    let mut credits = credit("credits", "2026-10-21T00:00:00Z", Some("100.00"));
    for i in 0..4 {
        credits.observed_at = format!("2026-10-21T00:00:{i:02}Z");
        credits.balance = Some(format!("{}.00", 100 - i));
        host.observe("codex", "personal", std::slice::from_ref(&credits))
            .unwrap();
    }
    let t1 = run(root.path(), &["quota"]);
    assert!(
        t1.contains("balance 100.00 as of 2026-10-21T00:00:00Z") && !t1.contains("balance 97.00")
    );

    let mut sec = credit("secondary", "2026-10-21T00:00:10Z", None);
    sec.used_percent = 25.0;
    credits.observed_at = sec.observed_at.clone();
    credits.balance = Some("90.00".into());
    host.observe("codex", "personal", &[sec, credits]).unwrap();
    drop((host, store));
    let t2 = run(root.path(), &["quota"]);
    assert!(
        t2.contains("balance 90.00 as of 2026-10-21T00:00:10Z") && !t2.contains("balance 100.00")
    );
    let rows: Vec<Value> = run(root.path(), &["quota", "export"])
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.len() == 5
            && rows[3]["balance"] == "100.00"
            && rows[4]["balance"] == "90.00"
            && rows[4]["window"] == "secondary"
    );
}
