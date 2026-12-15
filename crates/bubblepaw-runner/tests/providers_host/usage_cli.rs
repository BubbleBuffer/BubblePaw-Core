//! `bubblepaw usage` and `usage export` run offline against a fixture data directory.
use bubblepaw_core::{RequestUsage, Store, Usage};
use serde_json::Value;
use std::{fs, path::PathBuf};

const KEYS: [&str; 17] = [
    "schema",
    "request_id",
    "timestamp",
    "session_id",
    "run_id",
    "provider",
    "account",
    "model",
    "kind",
    "input_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "output_tokens",
    "reasoning_tokens",
    "failed",
    "cost_usd",
    "price_date",
];

fn mk(id: &str, s: &str, at: &str, m: &str, inp: u64, cr: u64, out: u64) -> RequestUsage {
    let mut r = RequestUsage::new("opencode", m);
    r.request_id = id.into();
    r.created_at = at.into();
    r.session_id = s.into();
    r.run_id = Some(format!("run-{s}"));
    r.usage = Usage {
        input_tokens: inp,
        output_tokens: out,
        cache_read_tokens: cr,
        ..Default::default()
    };
    r
}
fn fixture() -> (tempfile::TempDir, PathBuf, String) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    fs::write(
        root.path().join("config.toml"),
        "[providers.codex]\nauth_file = 'missing.json'\n",
    )
    .unwrap();
    let store = Store::open_data_dir(&data).unwrap();
    let (s1, s2) = (
        store.create_session("first").unwrap().id,
        store.create_session("second").unwrap().id,
    );
    store
        .queue_request_usage(mk(
            "r-deepseek",
            &s1,
            "2026-10-20T10:00:00Z",
            "opencode/deepseek-v4.1-flash",
            1000,
            400,
            100,
        ))
        .unwrap();
    store.flush_request_usage(&s1).unwrap();
    let mut r1 = mk(
        "r-haiku",
        &s2,
        "2026-10-21T12:00:00Z",
        "claude-haiku-5-5",
        50,
        0,
        5,
    );
    r1.failed = true;
    r1.account = "shared-subscription".into();
    store.queue_request_usage(r1).unwrap();
    store
        .queue_request_usage(mk(
            "r-unknown",
            &s2,
            "2026-10-22T00:00:00Z",
            "demo/unknown",
            7,
            0,
            1,
        ))
        .unwrap();
    store.flush_request_usage(&s2).unwrap();
    (root, data, s1)
}
fn ids(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["request_id"]
                .as_str()
                .unwrap()
                .into()
        })
        .collect()
}
fn assert_schema(line: &str) -> Value {
    let v: Value = serde_json::from_str(line).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut exp = KEYS;
    exp.sort_unstable();
    assert!(keys == exp && v["schema"] == "bubblepaw.usage.v1", "{line}");
    for k in [
        "request_id",
        "timestamp",
        "session_id",
        "provider",
        "account",
        "model",
        "kind",
    ] {
        assert!(v[k].is_string());
    }
    for k in [
        "input_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "output_tokens",
    ] {
        assert!(v[k].is_u64());
    }
    assert!(v["failed"].is_boolean() && v["timestamp"].as_str().unwrap().ends_with('Z'));
    v
}

#[test]
fn export_and_report_respect_schema_since_and_grouping() {
    let (root, data, first) = fixture();
    let cli = |args: &[&str]| crate::run_cli(root.path(), &data, args);
    let text = cli(&["usage", "export"]);
    assert!(text.ends_with('\n') && ids(&text) == ["r-deepseek", "r-haiku", "r-unknown"]);
    let lines: Vec<&str> = text.lines().collect();
    let head = format!(
        r#"{{"schema":"bubblepaw.usage.v1","request_id":"r-deepseek","timestamp":"2026-10-20T10:00:00.000000000Z","session_id":"{first}","run_id":"run-{first}","provider":"opencode","account":"opencode","model":"opencode/deepseek-v4.1-flash","kind":"main","input_tokens":1000"#
    );
    assert!(lines[0].starts_with(&head) && lines[0].ends_with(r#","price_date":"2026-10-19"}"#));
    let p = assert_schema(lines[1]);
    assert!(
        p["failed"] == true
            && p["account"] == "shared-subscription"
            && p["cost_usd"].as_f64().unwrap() > 0.0
    );
    let unk = assert_schema(lines[2]);
    assert!(
        unk["cost_usd"].is_null() && lines[2].ends_with(r#","cost_usd":null,"price_date":null}"#)
    );

    assert_eq!(
        ids(&cli(&[
            "usage",
            "export",
            "--since",
            "2026-10-21T14:00:00+02:00"
        ])),
        ["r-haiku", "r-unknown"]
    );
    assert_eq!(
        ids(&cli(&[
            "usage",
            "export",
            "--since",
            "2026-10-21T12:00:00.000000001Z"
        ])),
        ["r-unknown"]
    );
    assert_eq!(
        cli(&["usage", "export", "--since", "2030-01-01T00:00:00Z"]),
        ""
    );
    let fresh = root.path().join("fresh");
    assert_eq!(
        crate::run_cli(root.path(), &fresh, &["usage", "export"]),
        ""
    );
    let empty: Value =
        serde_json::from_str(&crate::run_cli(root.path(), &fresh, &["usage"])).unwrap();
    assert!(empty["totals"]["requests"] == 0 && empty["by_day"].as_array().unwrap().is_empty());
    let bad = crate::run_cli_raw(
        root.path(),
        &data,
        &["usage", "export", "--since", "2026-10-21"],
    );
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("RFC 3339"));

    let rep: Value = serde_json::from_str(&cli(&["usage"])).unwrap();
    let t = &rep["totals"];
    assert!(
        t["requests"] == 3
            && t["failed_requests"] == 1
            && t["input_tokens"] == 1057
            && t["unpriced_requests"] == 1
            && t["cost_usd"].is_null()
    );
    assert!(
        rep["by_day"].as_array().unwrap().len() == 3
            && rep["by_provider"][0]["key"] == "opencode"
            && rep["by_session"].as_array().unwrap().len() == 2
    );
    let sess: Value = serde_json::from_str(&cli(&["usage", "--session", &first])).unwrap();
    assert!(
        sess["session"] == first
            && sess["totals"]["requests"] == 1
            && sess["by_model"][0]["key"] == "opencode/deepseek-v4.1-flash"
    );
}
