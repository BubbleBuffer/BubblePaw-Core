use super::*;
use bubblepaw_core::CancellationToken;

fn ctx(session: &str, run: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: run.into(),
        invocation_id: "panel-test".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}

fn surface(children: Value) -> Value {
    json!({"v": 1, "children": children})
}

#[test]
fn panel_refuses_invalid_inputs_with_clear_errors() -> Result<()> {
    let store = Store::in_memory()?;
    let sid = store.create_session("panel")?.id;
    let c = ctx(&sid, "run-1");
    let base = surface(json!([{"type": "text", "text": "Hi"}]));
    let mut deep = json!({"type": "text", "text": "x"});
    for _ in 0..8 {
        deep = json!({"type": "section", "title": "s", "children": [deep]});
    }
    let cases = [
        (
            "bad id",
            json!({"id": "Bad", "title": "T", "surface": base}),
            "id must match",
        ),
        (
            "long id",
            json!({"id": "a".repeat(41), "title": "T", "surface": base}),
            "id must match",
        ),
        (
            "empty title",
            json!({"id": "ok", "title": "", "surface": base}),
            "title must be 1 to 80",
        ),
        (
            "long title",
            json!({"id": "ok", "title": "x".repeat(81), "surface": base}),
            "title must be 1 to 80",
        ),
        (
            "surface not object",
            json!({"id": "ok", "title": "T", "surface": "no"}),
            "surface must be an object",
        ),
        (
            "surface wrong v",
            json!({"id": "ok", "title": "T", "surface": {"v": 2, "children": []}}),
            "surface.v must be 1",
        ),
        (
            "surface missing children",
            json!({"id": "ok", "title": "T", "surface": {"v": 1}}),
            "children array",
        ),
        (
            "unknown type",
            json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "nope"}]))}),
            "unknown panel node type",
        ),
        (
            "blank control id",
            json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "button", "id": " ", "label": "Go"}]))}),
            "nonempty",
        ),
        (
            "duplicate control id",
            json!({"id": "ok", "title": "T", "surface": surface(json!([
                {"type": "toggle", "id": "x", "value": true},
                {"type": "field", "id": "x", "value": ""}
            ]))}),
            "must be unique",
        ),
        (
            "duplicate checklist id",
            json!({"id": "ok", "title": "T", "surface": surface(json!([
                {"type": "toggle", "id": "x", "value": true},
                {"type": "checklist", "items": [{"id": "x", "label": "One"}]}
            ]))}),
            "must be unique",
        ),
        (
            "too deep",
            json!({"id": "ok", "title": "T", "surface": surface(json!([deep]))}),
            "maximum node depth",
        ),
        (
            "too many nodes",
            json!({"id": "ok", "title": "T", "surface": surface(json!(
                vec![json!({"type": "text", "text": "x"}); MAX_SURFACE_NODES + 1]
            ))}),
            "more than 500 nodes",
        ),
        (
            "too large",
            json!({"id": "ok", "title": "T", "surface": surface(json!([
                {"type": "text", "text": "x".repeat(50 * 1024)}
            ]))}),
            "48 KiB",
        ),
    ];
    for (name, input, expected) in cases {
        let error = replace(&store, &c, input).unwrap_err().to_string();
        assert!(error.contains(expected), "{name}: {error}");
        if name == "unknown type" {
            assert!(
                error.contains("section") && error.contains("status"),
                "{error}"
            );
        }
    }
    assert!(store.host_state_keys(&sid, HOST_STATE_PREFIX)?.is_empty());
    for index in 0..MAX_OPEN_PANELS {
        replace(
            &store,
            &c,
            json!({"id": format!("p{index}"), "title": "T", "surface": base}),
        )?;
    }
    let error = replace(
        &store,
        &c,
        json!({"id": "p8", "title": "T", "surface": base}),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("at most 8 open panels"), "{error}");
    Ok(())
}

#[test]
fn panel_shows_updates_keeps_shown_at_and_closes() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("panel")?.id;
    let def = PanelTool(store.clone()).definition();
    assert_eq!(def.name, "panel");
    assert!(def.read_only);
    assert_eq!(def.input_schema["type"], "object");
    assert!(def.description.chars().count() <= 1500);
    let first = replace(
        &store,
        &ctx(&session, "run-1"),
        json!({
            "id": "settings",
            "title": "Settings",
            "surface": surface(json!([{"type": "toggle", "id": "sync", "value": true}]))
        }),
    )?;
    assert_eq!(first["id"], "settings");
    assert_eq!(first["run_id"], "run-1");
    let shown_at = first["shown_at"].as_str().expect("shown_at string");
    assert!(chrono::DateTime::parse_from_rfc3339(shown_at).is_ok());
    assert_eq!(
        store.host_state(&session, "panel:settings")?,
        Some(first.clone())
    );
    let updated = replace(
        &store,
        &ctx(&session, "run-2"),
        json!({
            "id": "settings",
            "title": "Updated",
            "surface": surface(json!([{"type": "field", "id": "name", "value": "Ada"}]))
        }),
    )?;
    assert_eq!(updated["shown_at"], shown_at);
    assert_eq!(updated["title"], "Updated");
    assert_eq!(updated["run_id"], "run-2");
    assert_eq!(updated["surface"]["children"][0]["type"], "field");
    let closed = replace(
        &store,
        &ctx(&session, "run-2"),
        json!({"id": "settings", "title": "Settings", "surface": null}),
    )?;
    assert_eq!(closed, Value::Null);
    assert_eq!(
        store.host_state(&session, "panel:settings")?,
        Some(Value::Null)
    );
    Ok(())
}

#[test]
fn open_panel_survives_reopening_the_store() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (session, expected) = {
        let store = Store::open_data_dir(directory.path())?;
        let session = store.create_session("durable panel")?.id;
        replace(
            &store,
            &ctx(&session, "run"),
            json!({
                "id": "notes",
                "title": "Notes",
                "surface": surface(json!([{"type": "text", "text": "Saved"}]))
            }),
        )?;
        store.idle_checkpoint()?;
        let expected = store.host_state(&session, "panel:notes")?.unwrap();
        (session, expected)
    };
    let store = Store::open_data_dir(directory.path())?;
    assert_eq!(store.host_state(&session, "panel:notes")?, Some(expected));
    Ok(())
}
