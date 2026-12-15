use super::*;
use bubblepaw_core::{RequestKind, RequestUsage, Usage};
use serde_json::Value;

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

fn usage(input: u64, cache_read: u64, output: u64, reasoning: Option<u64>) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_creation_tokens: 0,
        reasoning_tokens: reasoning,
    }
}

fn row(
    id: &str,
    created_at: &str,
    session: &str,
    provider: &str,
    model: &str,
    usage: Usage,
) -> RequestUsage {
    let mut row = RequestUsage::new(provider, model);
    row.request_id = id.into();
    row.created_at = created_at.into();
    row.session_id = session.into();
    row.usage = usage;
    row
}

fn sample() -> Vec<RequestUsage> {
    let mut b = row(
        "b",
        "2026-10-21T00:00:00.000000001Z",
        "session-b",
        "claude",
        "claude-haiku-5-5",
        usage(20, 10, 5, Some(1)),
    );
    b.kind = RequestKind::Decider;
    b.run_id = Some("run-b".into());
    b.failed = true;
    let d = row(
        "d",
        "2026-10-21T01:00:00+01:00",
        "session-b",
        "demo",
        "demo/unknown",
        usage(7, 0, 1, None),
    );
    let mut a = row(
        "a",
        "2026-10-20T23:59:59.999999999+00:00",
        "session-a",
        "opencode",
        "opencode/deepseek-v4.1-flash",
        usage(1000, 400, 100, None),
    );
    a.run_id = Some("run-a".into());
    let c = row(
        "c",
        "2026-10-21T00:00:00Z",
        "session-b",
        "demo",
        "demo/unknown",
        usage(7, 0, 1, None),
    );
    vec![b, d, a, c]
}

fn ids_in_order(rows: &[RequestUsage]) -> Vec<String> {
    in_order(rows)
        .iter()
        .map(|row| row.request_id.clone())
        .collect()
}

fn assert_schema(line: &str) -> Value {
    let value: Value = serde_json::from_str(line).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = KEYS;
    expected.sort_unstable();
    assert_eq!(keys, expected, "{line}");
    assert_eq!(value["schema"], SCHEMA, "{line}");
    for key in [
        "request_id",
        "timestamp",
        "session_id",
        "provider",
        "account",
        "model",
        "kind",
    ] {
        assert!(value[key].is_string(), "{key}: {line}");
    }
    for key in [
        "input_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "output_tokens",
    ] {
        assert!(value[key].is_u64(), "{key}: {line}");
    }
    assert!(value["failed"].is_boolean() && value["timestamp"].as_str().unwrap().ends_with('Z'));
    assert!(instant(value["timestamp"].as_str().unwrap()).is_some());
    assert!(value["run_id"].is_null() || value["run_id"].is_string());
    assert!(value["reasoning_tokens"].is_null() || value["reasoning_tokens"].is_u64());
    assert!(value["cost_usd"].is_null() || value["cost_usd"].is_f64());
    assert!(value["price_date"].is_null() || value["price_date"].is_string());
    value
}

fn export(rows: &[RequestUsage]) -> String {
    let mut out = Vec::new();
    write_jsonl(rows, PriceTable::shared(), &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn export_jsonl_schema_order_account_and_since_filter() {
    let text = export(&sample());
    assert!(text.ends_with('\n'));
    let lines: Vec<&str> = text.lines().collect();
    let ids: Vec<String> = lines
        .iter()
        .map(|l| assert_schema(l)["request_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["a", "c", "d", "b"]);
    assert!(lines[0].starts_with(r#"{"schema":"bubblepaw.usage.v1","request_id":"a","timestamp":"2026-10-20T23:59:59.999999999Z","session_id":"session-a","run_id":"run-a","provider":"opencode","account":"opencode","model":"opencode/deepseek-v4.1-flash","kind":"main","input_tokens":1000,"cache_read_tokens":400,"cache_creation_tokens":0,"output_tokens":100,"reasoning_tokens":null,"failed":false,"cost_usd":"#));
    assert!(lines[0].ends_with(r#","price_date":"2026-10-19"}"#));
    let (c, b) = (assert_schema(lines[1]), assert_schema(lines[3]));
    assert!(
        c["run_id"].is_null()
            && c["reasoning_tokens"].is_null()
            && c["cost_usd"].is_null()
            && c["price_date"].is_null()
    );
    assert!(
        b["kind"] == "decider"
            && b["reasoning_tokens"] == 1
            && b["failed"] == true
            && b["price_date"] == "2026-10-19"
            && b["cost_usd"].as_f64().unwrap() > 0.0
    );

    let mut rows = sample();
    rows.iter_mut()
        .for_each(|r| r.account = "shared-subscription".into());
    for line in export(&rows).lines() {
        let v = assert_schema(line);
        assert_eq!(v["account"], "shared-subscription");
        assert!(line.contains(&format!(
            "\"provider\":{},\"account\":\"shared-subscription\",\"model\":",
            v["provider"]
        )));
    }
    assert_eq!(
        utc_timestamp("2026-10-21T01:00:00+01:00"),
        "2026-10-21T00:00:00.000000000Z"
    );
    assert_eq!(
        utc_timestamp("2026-10-20T23:59:59.999999999+00:00"),
        "2026-10-20T23:59:59.999999999Z"
    );
    assert_eq!(
        since_rfc3339("2026-10-21T14:00:00+02:00").unwrap(),
        "2026-10-21T12:00:00.000000000Z"
    );
    assert!(since_rfc3339("2026-10-21").is_err());
    for (bound, exp) in [
        ("2026-10-21T00:00:00Z", vec!["c", "d", "b"]),
        ("2026-10-21T01:00:00+01:00", vec!["c", "d", "b"]),
        ("2026-10-21T00:00:00.000000001Z", vec!["b"]),
        ("2026-10-21T00:00:00.000000002Z", vec![]),
        ("2026-10-20T23:59:59.999999999Z", vec!["a", "c", "d", "b"]),
    ] {
        let s = since_rfc3339(bound).unwrap();
        assert_eq!(ids_in_order(&select(sample(), None, Some(s.as_str()))), exp);
    }
    assert_eq!(
        ids_in_order(&select(sample(), Some("session-b"), None)),
        ["c", "d", "b"]
    );
    assert!(select(sample(), Some("session"), None).is_empty());
}

#[test]
fn report_totals_pricing_and_empty_data_dir() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(dir.path(), None, None).unwrap().is_empty());
    assert!(
        load(
            &dir.path().join("missing"),
            None,
            Some("2026-10-21T00:00:00Z")
        )
        .unwrap()
        .is_empty()
    );

    let value = serde_json::to_value(report(
        &sample(),
        PriceTable::shared(),
        Some("2026-10-20T00:00:00Z"),
        None,
    ))
    .unwrap();
    assert_eq!(
        (&value["since"], &value["price_date"]),
        (
            &serde_json::json!("2026-10-20T00:00:00Z"),
            &serde_json::json!("2026-10-19")
        )
    );
    assert_eq!(
        (
            &value["totals"]["requests"],
            &value["totals"]["failed_requests"],
            &value["totals"]["unpriced_requests"]
        ),
        (
            &serde_json::json!(4),
            &serde_json::json!(1),
            &serde_json::json!(2)
        )
    );
    assert_eq!(
        (
            &value["totals"]["input_tokens"],
            &value["totals"]["cache_read_tokens"],
            &value["totals"]["output_tokens"],
            &value["totals"]["reasoning_tokens"]
        ),
        (
            &serde_json::json!(1034),
            &serde_json::json!(410),
            &serde_json::json!(107),
            &serde_json::json!(1)
        )
    );
    assert_eq!(value["totals"]["cost_usd"], Value::Null);
    let keys = |g: &str| {
        value[g]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["key"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(keys("by_session"), ["session-a", "session-b"]);
    assert_eq!(
        keys("by_model"),
        [
            "claude-haiku-5-5",
            "demo/unknown",
            "opencode/deepseek-v4.1-flash"
        ]
    );
    assert_eq!(keys("by_day"), ["2026-10-20", "2026-10-21"]);
    assert_eq!(value["by_day"][1]["requests"], 3);

    let rows = select(sample(), Some("session-a"), None);
    let priced =
        serde_json::to_value(report(&rows, PriceTable::shared(), None, Some("session-a"))).unwrap();
    let expected = (600.0 * 0.15 + 400.0 * 0.003 + 100.0 * 0.6) / 1e6;
    assert!((priced["totals"]["cost_usd"].as_f64().unwrap() - expected).abs() < 1e-12);
    assert_eq!(priced["totals"]["unpriced_requests"], 0);
}
