use super::*;

fn columns(connection: &Connection, table: &str) -> Result<Vec<String>> {
    Ok(connection
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

#[test]
fn ledger_stores_the_cache_columns() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("delegations.db");
    let mut ledger = Ledger::open(&path)?;
    let attempts = columns(&ledger.connection, "delegation_attempts")?;
    let calls = columns(&ledger.connection, "delegation_calls")?;
    assert!(attempts.iter().any(|c| c == "undeclared_busts"));
    assert!(attempts.iter().any(|c| c == "unexplained_miss_tokens"));
    for column in [
        "expected_cacheable",
        "unexplained_miss",
        "prefix_break",
        "wire_bytes",
    ] {
        assert!(calls.iter().any(|c| c == column), "missing {column}");
    }

    let attempt = AttemptRecord {
        id: "a1".into(),
        delegation_id: "d1".into(),
        parent_id: None,
        started_at: "2026-10-19T00:00:00Z".into(),
        ended_at: "2026-10-19T00:00:01Z".into(),
        assignment_hash: "h".into(),
        category: "test".into(),
        tags: vec![],
        workspace: "w".into(),
        repo: None,
        assignment_tokens: 1,
        check_count: 1,
        route_class: None,
        model: "m".into(),
        route_reason: "r".into(),
        period: "p".into(),
        rework_index: 0,
        session_id: "s".into(),
        run_status: "done".into(),
        report_status: Some("done".into()),
        final_status: "accepted".into(),
        accepted: true,
        checks: json!([]),
        false_greens: 0,
        tokens: TokenClasses {
            uncached_input: 100,
            cache_read: 300,
            cache_write: 0,
            output: 500,
            reasoning: None,
        },
        cost_usd: None,
        price_table: "t".into(),
        wall_ms: 1,
        check_ms: 0,
        metrics: AttemptMetrics {
            undeclared_busts: 2,
            unexplained_miss_tokens: Some(14),
            ..Default::default()
        },
        calls: vec![CallRow {
            seq: 0,
            model: "m".into(),
            provider_route: Some("p/m".into()),
            account: None,
            fallback_reason: None,
            tokens: None,
            ttft_ms: None,
            generation_ms: None,
            tokens_per_s: None,
            outcome: "ok".into(),
            expected_cacheable_tokens: Some(64),
            unexplained_miss_tokens: Some(14),
            prefix_break: Some("undeclared".into()),
            wire_bytes: Some(4096),
            at: None,
        }],
    };
    ledger.record(&attempt)?;

    let (busts, unexplained): (i64, Option<i64>) = ledger.connection.query_row(
        "SELECT undeclared_busts, unexplained_miss_tokens FROM delegation_attempts WHERE id = ?1",
        ["a1"],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((busts, unexplained), (2, Some(14)));
    let call: (Option<i64>, Option<i64>, Option<String>, Option<i64>) =
        ledger.connection.query_row(
            "SELECT expected_cacheable, unexplained_miss, prefix_break, wire_bytes FROM delegation_calls WHERE attempt_id = ?1",
            ["a1"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    assert_eq!(
        call,
        (
            Some(64),
            Some(14),
            Some("undeclared".to_owned()),
            Some(4096)
        )
    );
    drop(ledger);

    // Reopening the ledger keeps the stored row.
    let reopened = Ledger::open(&path)?;
    assert!(reopened.attempt_exists("a1")?);
    Ok(())
}

fn version(path: &Path) -> Result<i64> {
    Ok(Connection::open(path)?.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

#[test]
fn ledger_other_versions_fail_with_a_typed_error_and_stay_untouched() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("delegations.db");
    drop(Ledger::open(&path)?);
    assert_eq!(version(&path)?, VERSION);
    for other in [VERSION - 1, VERSION + 1] {
        Connection::open(&path)?.execute_batch(&format!("PRAGMA user_version={other};"))?;
        let error = Ledger::open(&path).err().expect("version mismatch fails");
        let typed = error
            .downcast_ref::<StoreSchemaError>()
            .expect("typed schema error");
        assert_eq!(
            (typed.store, typed.found, typed.expected),
            ("delegation ledger", other, VERSION)
        );
        assert_eq!(version(&path)?, other, "a refused open changes nothing");
    }
    Ok(())
}
