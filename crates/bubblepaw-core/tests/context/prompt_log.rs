//! The serving-side prompt-change log: one row per request, each distinct
//! frozen/cold tier once by hash, and both pruned with telemetry.
use anyhow::Result;
use bubblepaw_core::{
    ContextState, Message, ModelRequest, ReasoningEffort, Role, Store, StoreOptions, Usage,
    fingerprint,
};

fn request(system: &str, contents: &[&str]) -> ModelRequest {
    ModelRequest {
        model: "route/main".into(),
        system_prompt: system.into(),
        messages: contents
            .iter()
            .map(|content| Message {
                id: String::new(),
                session_id: "s".into(),
                role: Role::User,
                origin: None,
                content: bubblepaw_core::text_blocks(*content),
                tool_calls: Vec::new(),
                tool_call_id: None,
                provider_state: None,
                is_error: false,
                created_at: String::new(),
                ..Default::default()
            })
            .collect(),
        ..ModelRequest::default()
    }
}
fn usage(input: u64, cached: u64) -> Usage {
    Usage {
        input_tokens: input,
        cache_read_tokens: cached,
        ..Usage::default()
    }
}
fn tier_rows(dir: &std::path::Path) -> Result<i64> {
    let serving = rusqlite::Connection::open(dir.join("serving.db"))?;
    Ok(serving.query_row("SELECT COUNT(*) FROM prompt_tiers", [], |row| row.get(0))?)
}

#[test]
fn each_request_is_one_row_and_each_tier_is_stored_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let context = ContextState::default();
    context.attach_request_log(&store);
    let mut history = Vec::new();
    for (turn, content) in ["one", "two", "three", "four"].into_iter().enumerate() {
        history.push(content);
        let cold: &[usize] = if turn >= 2 { &[0] } else { &[] };
        let mut req = request("system", &history);
        if turn == 0 {
            req.reasoning_effort = Some(ReasoningEffort::High);
        }
        context.build(req, "s", "root", cold);
        context.finish_request(
            "s",
            "root",
            if turn == 0 { "anthropic" } else { "go" },
            if turn == 0 { "claude-x" } else { "route/main" },
            Some(&usage(100, if turn == 0 { 0 } else { 50 })),
            (turn == 0).then(|| vec!["system.0".into(), "messages.0.0".into()]),
        );
    }
    let rows = store.model_requests("s")?;
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter()
            .map(|r| r.classification.as_str())
            .collect::<Vec<_>>(),
        ["first", "append", "cold_change", "append"]
    );
    assert_eq!(rows[0].cache_write_tokens, Some(0));
    assert_eq!(rows[0].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(rows[0].cache_lifetime_ms, Some(300_000));
    assert_eq!(rows[1].cache_write_tokens, None);
    let frozen = store.prompt_tier(&rows[0].frozen.sha256)?.unwrap();
    assert_eq!(fingerprint(frozen.as_bytes()), rows[0].frozen.sha256);
    store.flush_serving()?;
    assert_eq!(tier_rows(dir.path())?, 3);
    Ok(())
}

#[test]
fn retention_deletes_rows_and_tiers_and_pending_row_flushes_on_supersede() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = StoreOptions {
        telemetry_retention_days: 0,
        ..StoreOptions::default()
    };
    let store = Store::open_with_options(dir.path(), options)?;
    let context = ContextState::default();
    context.attach_request_log(&store);
    context.build(request("system", &["one"]), "s", "root", &[]);
    assert!(store.model_requests("s")?.is_empty());
    context.build(request("system", &["one", "two"]), "s", "root", &[]);
    assert_eq!(store.model_requests("s")?.len(), 1);
    context.release_session("s");
    let rows = store.model_requests("s")?;
    assert_eq!(rows.len(), 2);
    let sha = rows[0].frozen.sha256.clone();
    assert!(store.prompt_tier(&sha)?.is_some());
    store.housekeeping()?;
    assert!(store.model_requests("s")?.is_empty());
    assert_eq!(store.prompt_tier(&sha)?, None);
    assert_eq!(tier_rows(dir.path())?, 0);
    Ok(())
}
