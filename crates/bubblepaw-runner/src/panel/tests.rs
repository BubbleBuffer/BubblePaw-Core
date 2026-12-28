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
            "children: a list of nodes is missing",
        ),
        (
            "unknown type",
            json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "nope"}]))}),
            "children[0].type: unknown node type \"nope\"",
        ),
        (
            "blank control id",
            json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "button", "id": " ", "label": "Go"}]))}),
            "children[0].id: a control id must be nonempty",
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
            "duplicate id of a checklist item and a tile",
            json!({"id": "ok", "title": "T", "surface": surface(json!([
                {"type": "checklist", "items": [{"id": "x", "label": "One"}]},
                {"type": "split", "main": [], "side": [
                    {"type": "tile", "id": "x", "title": "One", "tappable": true}
                ]}
            ]))}),
            "children[1].side[0].id: control id \"x\" is already used by children[0].items[0]",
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
    assert!(def.description.chars().count() <= 2300);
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

/// The app replaces a part like these by a short line, so the agent hears why.
#[test]
fn errors_name_the_field_and_what_it_needs() {
    let button = json!({"type": "button", "id": "a", "label": "A"});
    let cases = [
        (
            json!({"type": "grid", "children": [{"type": "stat", "label": "Builds"}]}),
            "children[0].children[0].value: text or a number is missing",
        ),
        (
            json!({"type": "section", "title": "S", "children": [{"text": "Hi"}]}),
            "children[0].children[0].type: a node type is missing",
        ),
        (
            json!({"type": "toggle", "id": "a", "value": "on"}),
            "children[0].value: expected true or false, got text",
        ),
        (
            json!({"type": "facts", "items": [{"label": "A", "value": 1}, {"label": "B"}]}),
            "children[0].items[1].value: text or a number is missing",
        ),
        (
            json!({"type": "actions", "children": [button, {"type": "text", "text": "x"}]}),
            "children[0].children[1]: expected a button node, got a text node",
        ),
        (
            json!({"type": "button", "id": "a", "label": "A", "confirm": {"title": "Sure?"}}),
            "children[0].confirm.confirmLabel: text is missing",
        ),
        (
            json!({"type": "table", "columns": [{"label": "A"}], "rows": [["1"], ["1", "2"]]}),
            "children[0].rows[1]: expected 1 cells, one per column, got 2",
        ),
    ];
    for (node, expected) in cases {
        let error = validate_surface(&surface(json!([node])))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with(expected), "{error}");
    }
}

/// The app's own examples: `tests/surface_examples/README.md` says from where.
#[test]
fn shared_examples_are_judged_as_the_app_judges_them() -> Result<()> {
    let read = |folder: &str| -> Result<Vec<(String, Value)>> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/surface_examples");
        std::fs::read_dir(root.join(folder))?
            .map(|entry| {
                let path = entry?.path();
                let json = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
                Ok((path.display().to_string(), json))
            })
            .collect()
    };
    let (valid, wrong) = (read("valid")?, read("wrong")?);
    assert!(!valid.is_empty() && !wrong.is_empty());
    for (name, example) in valid {
        validate_surface(&example).with_context(|| name)?;
    }
    for (name, example) in wrong {
        for node in example["children"].as_array().context("children")? {
            let error = validate_surface(&surface(json!([node])))
                .expect_err(&format!("{name}: {node}"))
                .to_string();
            assert!(error.starts_with("children[0]."), "{name}: {error}");
        }
    }
    Ok(())
}

#[test]
fn the_example_in_the_tool_description_is_a_valid_panel() -> Result<()> {
    let description = PanelTool(Store::in_memory()?).definition().description;
    let (_, example) = description.split_once("Example: ").context("example")?;
    let example = serde_json::Deserializer::from_str(example)
        .into_iter::<Value>()
        .next()
        .context("example")??;
    validate_surface(&example)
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
