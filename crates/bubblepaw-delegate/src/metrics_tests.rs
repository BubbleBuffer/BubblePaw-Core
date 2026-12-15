use super::*;
use bubblepaw_core::{EventKind, HarnessEvent, ObservationScope, ToolCall, ToolResult};
use serde_json::json;

fn event(kind: EventKind) -> HarnessEvent {
    HarnessEvent {
        sequence: 0,
        durable: false,
        origin: None,
        session_id: "s".into(),
        run_id: "r".into(),
        created_at: String::new(),
        kind,
    }
}
fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
}
fn started(observed: &mut Observed, t: i64, id: &str, name: &str, arguments: Value) {
    observed.push(
        at(t),
        &event(EventKind::ToolStarted {
            call: ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            },
        }),
    );
}
fn finished(observed: &mut Observed, t: i64, id: &str, content: Value, is_error: bool) {
    observed.push(
        at(t),
        &event(EventKind::ToolFinished {
            call_id: id.into(),
            name: String::new(),
            result: ToolResult {
                content: bubblepaw_core::text_blocks(content.to_string()),
                is_error,
                ..ToolResult::text("")
            },
        }),
    );
}
fn record(
    t: i64,
    kind: &str,
    request: Option<&str>,
    call: Option<&str>,
    metrics: Value,
) -> ObservationRecord {
    ObservationRecord {
        created_at: at(t).to_rfc3339(),
        kind: kind.into(),
        scope: ObservationScope {
            session_id: "s".into(),
            run_id: "r".into(),
            model_request_id: request.map(str::to_owned),
            call_id: call.map(str::to_owned),
            ..Default::default()
        },
        metrics,
        payload: None,
        payload_truncated: false,
    }
}

#[test]
fn process_signals_and_call_rows_come_from_recorded_facts() {
    let mut observed = Observed::default();
    started(&mut observed, 1, "js1", "js", json!({"code":"a"}));
    started(
        &mut observed,
        1,
        "e1",
        "exec",
        json!({"command":"cargo test"}),
    );
    finished(
        &mut observed,
        2,
        "e1",
        json!({"status":"exited","exitCode":101}),
        false,
    );
    started(
        &mut observed,
        3,
        "e2",
        "exec",
        json!({"command":"cargo  test"}),
    );
    finished(
        &mut observed,
        4,
        "e2",
        json!({"status":"running","handle":"h1"}),
        false,
    );
    started(&mut observed, 5, "w1", "wait", json!({"handle":"h1"}));
    finished(
        &mut observed,
        9,
        "w1",
        json!({"handle":"h1","status":"exited","exitCode":0}),
        false,
    );
    started(&mut observed, 10, "r1", "read", json!({"path":"a.rs"}));
    started(&mut observed, 11, "r2", "read", json!({"path":"a.rs"}));
    started(&mut observed, 12, "w2", "wait", json!({"handle":"h1"}));
    let execs = observed.execs();
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[0].0.exit_code, Some(101));
    assert_eq!(execs[1].0.exit_code, Some(0));
    assert_eq!(execs[1].1, Some(at(9)));

    let usage = |input: u64, read: u64, output: u64| json!({"input_tokens":input,"cache_read_tokens":read,"output_tokens":output});
    let records = vec![
        record(
            0,
            "model_started",
            Some("m1"),
            None,
            json!({"model":"opencode/deepseek-v4.1-flash","wire_bytes":4096}),
        ),
        record(
            1,
            "model_finished",
            Some("m1"),
            None,
            json!({"elapsed_ms":1000,"first_text_ms":200,"usage":usage(100, 50, 400),"cache_group":{"provider":"opencode-go","model":"deepseek-v4.1-flash","kind":"main"},"expected_cacheable_tokens":64,"measured_cache_read_tokens":50,"unexplained_miss_tokens":14,"prefix_break":"undeclared"}),
        ),
        // An undeclared main-loop break: counted; the declared one below is not.
        record(
            1,
            "cache_bust",
            Some("m1"),
            None,
            json!({"provider":"opencode-go","model":"deepseek-v4.1-flash","declared":false,"reason":"undeclared","expected_cacheable_tokens":64,"expected_uncached_tokens":36}),
        ),
        record(
            1,
            "tool_started",
            None,
            Some("js1"),
            json!({"tool":"js","nested":false}),
        ),
        record(
            1,
            "tool_started",
            None,
            Some("e1"),
            json!({"tool":"exec","nested":true}),
        ),
        record(
            2,
            "tool_finished",
            None,
            Some("e1"),
            json!({"elapsed_ms":900,"is_error":false}),
        ),
        record(
            9,
            "tool_finished",
            None,
            Some("js1"),
            json!({"elapsed_ms":8000,"is_error":true}),
        ),
        record(
            9,
            "tool_failed",
            None,
            Some("x"),
            json!({"elapsed_ms":1,"error_category":"dispatch_error"}),
        ),
        record(
            9,
            "model_started",
            Some("m2"),
            None,
            json!({"model":"opencode/deepseek-v4.1-flash"}),
        ),
        record(
            10,
            "model_failed",
            Some("m2"),
            None,
            json!({"elapsed_ms":300,"error_category":"provider_error"}),
        ),
        record(
            11,
            "model_started",
            Some("m3"),
            None,
            json!({"model":"opencode/deepseek-v4.1-flash"}),
        ),
        record(
            12,
            "model_finished",
            Some("m3"),
            None,
            json!({"elapsed_ms":500,"usage":usage(300, 250, 100),"fallback_from":"a/b","fallback_reasons":["rate_limited"],"cache_group":{"provider":"opencode-go","model":"deepseek-v4.1-flash","kind":"main"},"expected_cacheable_tokens":null,"measured_cache_read_tokens":250,"unexplained_miss_tokens":null,"prefix_break":"lcm_apply"}),
        ),
        record(
            12,
            "cache_bust",
            Some("m3"),
            None,
            json!({"provider":"opencode-go","model":"deepseek-v4.1-flash","declared":true,"reason":"lcm_apply","expected_cacheable_tokens":null,"expected_uncached_tokens":null}),
        ),
    ];
    let report = FinalReport {
        status: "done".into(),
        summary: String::new(),
        checks_claimed: vec![],
        open_questions: vec![],
    };
    let tokens = TokenClasses {
        uncached_input: 100,
        cache_read: 300,
        cache_write: 0,
        output: 500,
        reasoning: None,
    };
    let checks = ["cargo test".to_owned()];
    let collected = collect(Input {
        started_at: at(0),
        messages: &[],
        observed: &observed,
        records: &records,
        dropped_records: 0,
        checks: &[],
        assignment_checks: &checks,
        report: Some(&report),
        diff: Some(&DiffStat {
            files: vec!["a.rs".into()],
            added: 3,
            removed: 1,
        }),
        model: "opencode/deepseek-v4.1-flash",
        model_phase: Duration::from_secs(12),
        attempt_tokens: &tokens,
        new_episodes: Some(0),
        unknown_effects: 0,
    });
    let m = &collected.attempt;
    assert_eq!(collected.calls.len(), 3);
    let first = &collected.calls[0];
    assert_eq!((first.ttft_ms, first.generation_ms), (Some(200), Some(800)));
    assert_eq!(first.tokens_per_s, Some(500.0));
    assert_eq!(collected.calls[1].outcome, "error");
    assert_eq!(collected.calls[1].tokens, None);
    assert_eq!(collected.calls[2].outcome, "fallback");
    assert!(
        collected.calls[2]
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("rate_limited")
    );
    assert_eq!(m.call_count, 3);
    assert_eq!(m.model_ms, Some(1800));
    assert_eq!(
        m.tool_ms,
        Some(8001),
        "nested exec time is inside the js cell"
    );
    assert_eq!(m.tool_calls_by_name["exec"], 1);
    assert_eq!((m.tool_errors, m.malformed_calls), (2, 1));
    assert_eq!(
        m.repeated_calls, 1,
        "the second identical read; waits are excluded"
    );
    assert!(!m.done_without_check);
    assert_eq!(m.ms_to_first_pass, Some(9000));
    assert_eq!(m.tokens_to_first_pass, None, "a failed call has no usage");
    assert_eq!(m.cache_hit_ratio, Some(0.75));
    assert_eq!(m.median_tps, Some(500.0));
    assert_eq!(m.reliability.provider_errors, 1);
    assert_eq!(m.reliability.fallbacks, Some(1));
    assert_eq!(m.reliability.retries, None);
    assert_eq!(
        (m.files_changed, m.lines_added, m.lines_removed),
        (Some(1), Some(3), Some(1))
    );
    assert!(!m.reliability.no_final_report);
    // Cache fields: the route comes from the cache group, wire size from model_started.
    assert_eq!(
        first.provider_route.as_deref(),
        Some("opencode-go/deepseek-v4.1-flash")
    );
    assert_eq!(first.expected_cacheable_tokens, Some(64));
    assert_eq!(first.unexplained_miss_tokens, Some(14));
    assert_eq!(first.prefix_break.as_deref(), Some("undeclared"));
    assert_eq!(first.wire_bytes, Some(4096));
    assert_eq!(
        collected.calls[1].provider_route, None,
        "no cache group, no route origin"
    );
    assert_eq!(collected.calls[1].wire_bytes, None);
    assert_eq!(
        collected.calls[2].unexplained_miss_tokens, None,
        "a null stays null"
    );
    assert_eq!(
        collected.calls[2].prefix_break.as_deref(),
        Some("lcm_apply")
    );
    // One undeclared bust; the declared one is not counted. Nulls are skipped in the sum.
    assert_eq!(m.undeclared_busts, 1);
    assert_eq!(m.unexplained_miss_tokens, Some(14));

    // Done with no check command run, and no report at all.
    let mut quiet = Observed::default();
    started(&mut quiet, 1, "r", "read", json!({"path":"x"}));
    let base = |observed, report| Input {
        started_at: at(0),
        messages: &[],
        observed,
        records: &[],
        dropped_records: 0,
        checks: &[],
        assignment_checks: &checks,
        report,
        diff: None,
        model: "m/x",
        model_phase: Duration::ZERO,
        attempt_tokens: &tokens,
        new_episodes: None,
        unknown_effects: 2,
    };
    let done = collect(base(&quiet, Some(&report))).attempt;
    assert!(done.done_without_check);
    assert_eq!(done.reliability.unknown_effects, 2);
    assert_eq!(done.model_ms, None);
    let silent = collect(base(&quiet, None)).attempt;
    assert!(silent.reliability.no_final_report && !silent.done_without_check);
}
