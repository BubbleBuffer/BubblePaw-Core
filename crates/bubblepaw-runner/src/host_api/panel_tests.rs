use super::*;
use anyhow::Result;
use bubblepaw_core::{CancellationToken, Role, ToolContext};

fn fixture() -> Result<(tempfile::TempDir, Store, String, HostCtx)> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let session = store
        .create_session_with_workspace("panel", root.path())?
        .id;
    let ctx = HostCtx::for_store(store.clone(), root.path());
    Ok((root, store, session, ctx))
}

fn tool_ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: "panel-test".into(),
        invocation_id: "panel-test".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}

async fn call(
    ctx: &HostCtx,
    session: &str,
    panel_id: &str,
    control: &str,
    value: Value,
) -> std::result::Result<Value, HostError> {
    dispatch(
        ctx,
        Profile::Full,
        "panel.act",
        json!({
            "session_id": session,
            "panel_id": panel_id,
            "control": control,
            "value": value
        }),
    )
    .await
}

#[tokio::test]
async fn panel_act_saves_controls_and_refuses_invalid_values() -> Result<()> {
    let (_root, store, session, ctx) = fixture()?;
    let surface = json!({
        "v": 1,
        "children": [
            {"type": "toggle", "id": "sync", "label": "Sync", "value": true},
            {"type": "choice", "id": "theme", "value": "light", "options":
                [{"value": "light", "label": "Light"}, {"value": "dark", "label": "Dark"}]},
            {"type": "field", "id": "name", "value": "old"},
            {"type": "checklist", "items": [{"id": "lint", "label": "Lint", "checked": false}]},
            {"type": "toggle", "id": "locked", "label": "Locked", "value": true, "enabled": false}
        ]
    });
    crate::panel::replace(
        &store,
        &tool_ctx(&session),
        json!({"id": "settings", "title": "Settings", "surface": surface}),
    )?;
    let saved = call(&ctx, &session, "settings", "sync", json!(false)).await?;
    assert_eq!(saved["surface"]["children"][0]["value"], false);
    let wrong = call(&ctx, &session, "settings", "sync", json!("no"))
        .await
        .unwrap_err();
    assert_eq!(wrong.http_status(), 400);
    assert!(wrong.message.contains("boolean"), "{}", wrong.message);
    let disabled = call(&ctx, &session, "settings", "locked", json!(false))
        .await
        .unwrap_err();
    assert!(
        disabled.message.contains("disabled"),
        "{}",
        disabled.message
    );
    let bad_choice = call(&ctx, &session, "settings", "theme", json!("blue"))
        .await
        .unwrap_err();
    assert!(
        bad_choice.message.contains("light"),
        "{}",
        bad_choice.message
    );
    let saved = call(&ctx, &session, "settings", "theme", json!("dark")).await?;
    assert_eq!(saved["surface"]["children"][1]["value"], "dark");
    let long = call(&ctx, &session, "settings", "name", json!("x".repeat(4097)))
        .await
        .unwrap_err();
    assert!(long.message.contains("4096"), "{}", long.message);
    let saved = call(&ctx, &session, "settings", "name", json!("Ada")).await?;
    assert_eq!(saved["surface"]["children"][2]["value"], "Ada");
    let saved = call(&ctx, &session, "settings", "lint", json!(true)).await?;
    assert_eq!(saved["surface"]["children"][3]["items"][0]["checked"], true);
    assert!(
        call(&ctx, &session, "missing", "sync", json!(true))
            .await
            .is_err()
    );
    assert!(
        call(&ctx, &session, "settings", "missing", json!(true))
            .await
            .is_err()
    );
    let stored = store.host_state(&session, "panel:settings")?.unwrap();
    assert_eq!(stored["surface"]["children"][0]["value"], false);
    assert_eq!(
        stored["surface"]["children"][3]["items"][0]["checked"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn panel_act_button_delivers_one_message_with_values() -> Result<()> {
    let (_root, store, session, ctx) = fixture()?;
    let surface = json!({
        "v": 1,
        "children": [
            {"type": "toggle", "id": "sync", "label": "Sync", "value": true},
            {"type": "choice", "id": "theme", "value": "dark", "options":
                [{"value": "light", "label": "Light"}, {"value": "dark", "label": "Dark"}]},
            {"type": "split",
                "main": [{"type": "grid", "children": [
                    {"type": "tile", "id": "slow", "title": "Slow tests", "tappable": true},
                    {"type": "tile", "id": "plain", "title": "Plain"}
                ]}],
                "side": [{"type": "field", "id": "name", "value": "Ada"}]},
            {"type": "checklist", "items": [{"id": "lint", "label": "Lint", "checked": true}]},
            {"type": "actions", "children": [
                {"type": "button", "id": "apply", "label": "Apply\nnow", "value": "yes"}
            ]},
            {"type": "list", "items": [
                {"id": "open", "title": "Open", "tappable": true},
                {"id": "still", "title": "Still"}
            ]}
        ]
    });
    crate::panel::replace(
        &store,
        &tool_ctx(&session),
        json!({"id": "settings", "title": "Settings\nNow", "surface": surface}),
    )?;
    let before = store.host_state(&session, "panel:settings")?;
    for (control, value) in [
        ("apply", json!("no")),
        ("still", Value::Null),
        ("plain", Value::Null),
    ] {
        assert!(
            call(&ctx, &session, "settings", control, value)
                .await
                .is_err()
        );
    }
    let result = call(&ctx, &session, "settings", "apply", json!("yes")).await?;
    assert_eq!(result, Value::Null);
    dispatch(
        &ctx,
        Profile::Full,
        "run.wait",
        json!({"session_id": session}),
    )
    .await?;
    let messages = store.messages(&session)?;
    let user: Vec<_> = messages
        .iter()
        .filter(|message| message.role == Role::User)
        .collect();
    assert_eq!(user.len(), 1);
    assert_eq!(
        user[0].text(),
        "Panel \"Settings Now\" (settings): pressed \"Apply now\" (apply).\nValues: {\"lint\":true,\"name\":\"Ada\",\"sync\":true,\"theme\":\"dark\"}"
    );
    for (control, title) in [("open", "Open"), ("slow", "Slow tests")] {
        call(&ctx, &session, "settings", control, Value::Null).await?;
        dispatch(
            &ctx,
            Profile::Full,
            "run.wait",
            json!({"session_id": session}),
        )
        .await?;
        let pressed = format!(
            "Panel \"Settings Now\" (settings): pressed \"{title}\" ({control}).\nValues: {{\"lint\":true,\"name\":\"Ada\",\"sync\":true,\"theme\":\"dark\"}}"
        );
        let sent = store.messages(&session)?;
        assert_eq!(
            sent.iter()
                .filter(|message| message.role == Role::User && message.text() == pressed)
                .count(),
            1,
            "{control}"
        );
    }
    assert_eq!(store.host_state(&session, "panel:settings")?, before);
    Ok(())
}
