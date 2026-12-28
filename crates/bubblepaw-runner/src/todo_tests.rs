use super::*;
use crate::provider::ScriptedProvider;
use crate::todo_change::Change;
use bubblepaw_core::{CancellationToken, EventKind, Harness, HarnessConfig};

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: "todo-test".into(),
        invocation_id: "todo-test".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}

fn item(id: u32, status: TodoStatus, from: Option<usize>, to: Option<usize>) -> TodoItem {
    let mut item = TodoItem::new(id, format!("t{id}"), status);
    item.from = from;
    item.to = to;
    item
}

#[test]
fn finishing_without_a_start_or_in_the_start_call_inherits_the_previous_mark() -> Result<()> {
    let marked = || {
        vec![
            item(1, TodoStatus::Done, Some(0), Some(1)),
            item(2, TodoStatus::Pending, None, None),
        ]
    };
    for (mut items, input, message, id, expected) in [
        // Finished without a start after an earlier mark.
        (marked(), json!({"finish":[2]}), 5, 2, (Some(1), Some(5))),
        // Started and finished in one call after an earlier mark.
        (
            marked(),
            json!({"start":[2],"finish":[2]}),
            5,
            2,
            (Some(1), Some(5)),
        ),
        // Added as done after an earlier mark.
        (
            marked(),
            json!({"add":[{"text":"c","status":"done"}]}),
            5,
            3,
            (Some(1), Some(5)),
        ),
        // Really started earlier: its own start stays.
        (
            vec![item(1, TodoStatus::InProgress, Some(3), None)],
            json!({"finish":[1]}),
            5,
            1,
            (Some(3), Some(5)),
        ),
        // Reopened and finished again: the original start stays.
        (
            vec![item(1, TodoStatus::Done, Some(0), Some(1))],
            json!({"start":[1],"finish":[1]}),
            5,
            1,
            (Some(0), Some(5)),
        ),
        // Very first mark of the list: unchanged.
        (
            vec![],
            json!({"add":[{"text":"a","status":"done"}]}),
            0,
            1,
            (None, Some(0)),
        ),
        (
            vec![],
            json!({"add":[{"text":"a","start":true}],"finish":[1]}),
            0,
            1,
            (Some(0), Some(0)),
        ),
    ] {
        let change = Change::parse(input.as_object().unwrap().clone())?;
        change.apply(&mut items, Some(message))?;
        let item = items.iter().find(|item| item.id == id).unwrap();
        assert_eq!((item.from, item.to), expected, "{input}");
    }
    Ok(())
}

/// A model call: the registry's argument check, then the tool.
fn invoke(store: &Store, session: &str, input: Value) -> Result<String> {
    let mut registry = ToolRegistry::new();
    register(&mut registry, store.clone())?;
    registry.validate("todo", &input)?;
    call(store, &ctx(session), input)
}

#[test]
fn a_call_changes_single_tasks_in_a_fixed_order_or_nothing() -> Result<()> {
    let store = Store::in_memory()?;
    let sid = store.create_session("todo")?.id;
    let long = "x".repeat(MAX_TEXT_BYTES + 1);
    for (input, expected) in [
        (
            json!({"add":[{"text":"a","start":true},"b",{"text":"c","note":"n"}]}),
            "#1 [in_progress] a\n#2 [pending] b\n#3 [pending] c\n  note: n\n0 done, 1 in progress, 2 pending",
        ),
        // Single values without their arrays; the next pending task is named unless it is listed.
        (
            json!({"finish":1,"edit":{"id":3,"note":""}}),
            "#1 [done] a\n#3 [pending] c\n1 done, 0 in progress, 2 pending\nNext: #2 [pending] b",
        ),
        // Finishing twice is no error; a pending task finishes without a start.
        (
            json!({"finish":[1,2]}),
            "#1 [done] a\n#2 [done] b\n2 done, 0 in progress, 1 pending\nNext: #3 [pending] c",
        ),
        // Reopen.
        (
            json!({"start":[1]}),
            "#1 [in_progress] a\n1 done, 1 in progress, 1 pending\nNext: #3 [pending] c",
        ),
        // Later fields see what earlier ones did: 4 is added, edited, started, finished.
        (
            json!({"drop":[2],"finish":[4],"start":[4],"edit":[{"id":4,"text":"D"}],"add":{"text":"d"}}),
            "#2 [dropped] b\n#4 [done] D\n1 done, 1 in progress, 1 pending\nNext: #3 [pending] c",
        ),
        (
            json!({}),
            "#1 [in_progress] a\n#3 [pending] c\n#4 [done] D\n1 done, 1 in progress, 1 pending",
        ),
    ] {
        assert_eq!(invoke(&store, &sid, input.clone())?, expected, "{input}");
    }

    let before = list(&store, &sid)?;
    for (input, reason) in [
        (json!({"add":["e"],"finish":[9]}), "1, 3, 4, 5"),
        (json!({"drop":[2]}), "1, 3, 4"),
        (json!({"add":["e", long.clone()]}), "400 bytes"),
        (json!({"edit":[{"id":1,"note":long}]}), "400 bytes"),
        (json!({"add":vec!["e"; MAX_TODO_ITEMS]}), "drop: 4"),
        (json!({"add":["e"],"items":[]}), "items"),
        (json!({"clear":true}), "clear"),
    ] {
        let error = format!("{:#}", invoke(&store, &sid, input.clone()).unwrap_err());
        assert!(error.contains(reason), "{input}: {error}");
        assert_eq!(list(&store, &sid)?, before, "{input}");
    }

    assert_eq!(
        invoke(&store, &sid, json!({"add":["new"],"reset":true}))?,
        "#1 [pending] new\n0 done, 0 in progress, 1 pending"
    );
    let text = |history| after_compaction(store.clone())(&sid, history);
    assert!(text(true)?.unwrap().contains("history_read"));
    assert!(!text(false)?.unwrap().contains("history_read"));
    invoke(&store, &sid, json!({"reset":true}))?;
    assert!(list(&store, &sid)?.is_empty() && text(true)?.is_none());

    assert_eq!(
        invoke(
            &store,
            &sid,
            json!({"add":[
                {"text":"p","status":"pending"},
                {"text":"i","status":"in_progress"},
                {"text":"d","status":"done"},
                {"text":"c","status":"completed"}
            ]})
        )?,
        "#1 [pending] p\n#2 [in_progress] i\n#3 [done] d\n#4 [done] c\n2 done, 1 in progress, 1 pending"
    );
    assert_eq!(
        invoke(
            &store,
            &sid,
            json!({"add":[
                {"text":"sp","status":"pending","start":true},
                {"text":"sd","status":"done","start":true}
            ]})
        )?,
        "#5 [in_progress] sp\n#6 [done] sd\n3 done, 2 in progress, 1 pending\nNext: #1 [pending] p"
    );
    let before = list(&store, &sid)?;
    let error = format!(
        "{:#}",
        invoke(
            &store,
            &sid,
            json!({"add":[{"text":"x","status":"blocked"}]})
        )
        .unwrap_err()
    );
    assert!(
        error.contains("pending") && error.contains("in_progress") && error.contains("done"),
        "{error}"
    );
    assert_eq!(list(&store, &sid)?, before);
    Ok(())
}

#[test]
fn whole_list_calls_and_lists_stored_without_numbers_keep_working() -> Result<()> {
    let store = Store::in_memory()?;
    let harness = Harness::new(
        store.clone(),
        Arc::new(ScriptedProvider::new("done")),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let sid = store.create_session("todo")?.id;
    let long = "x".repeat(MAX_LIST_TEXT_BYTES);
    let stored = json!([{"text":"one","status":"done"},{"text":long,"status":"pending"}]);
    store.update_host_state_snapshot(&sid, "old", "todo", |_| Ok(stored.clone()))?;
    invoke(&store, &sid, json!({"start":[2]}))?;
    let items = list(&store, &sid)?;
    assert_eq!((items[0].id, items[1].id), (1, 2));
    assert_eq!(items[1].status, TodoStatus::InProgress);

    assert_eq!(
        invoke(&store, &sid, json!({"items": stored.clone()}))?,
        stored.to_string()
    );
    // JavaScript callers may pass the bare array.
    let next = json!([{"text":"two","status":"in_progress"}]);
    assert_eq!(call(&store, &ctx(&sid), next.clone())?, next.to_string());
    let saved = json!([{"id":1,"text":"two","status":"in_progress"}]);
    let events = harness.events_after(0, Some(&sid), 100)?;
    assert!(
        matches!(&events.last().unwrap().kind, EventKind::HostStateChanged { key, value } if key == "todo" && value == &saved)
    );
    let too_many = vec![json!({"text":"item","status":"pending"}); MAX_TODO_ITEMS + 1];
    assert!(invoke(&store, &sid, json!({ "items": too_many })).is_err());
    assert_eq!(serde_json::to_value(list(&store, &sid)?)?, saved);
    Ok(())
}

#[test]
fn every_change_is_one_durable_transaction_without_messages() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let session = {
        let store = Store::open_data_dir(directory.path())?;
        let session = store.create_session("durable todo")?.id;
        store.idle_checkpoint()?;
        let before = store.storage_stats()?;
        for i in 0..100 {
            let input = json!({"reset":true,"add":[format!("item {i}")]});
            call(&store, &ctx(&session), input)?;
        }
        let after = store.storage_stats()?;
        assert_eq!(
            after.chat_transaction_count - before.chat_transaction_count,
            100
        );
        assert!(store.messages(&session)?.is_empty());
        let conn = rusqlite::Connection::open(
            directory.path().join("chats").join(format!("{session}.db")),
        )?;
        let rows: i64 = conn.query_row(
            "SELECT count(*) FROM host_state WHERE session_id=?1",
            [&session],
            |r| r.get(0),
        )?;
        let counts: (i64, i64) = conn.query_row("SELECT count(*), count(DISTINCT a.blob_hash) FROM attachments a JOIN blobs b ON b.hash=a.blob_hash WHERE a.session_id=?1 AND a.id LIKE 'host-state-v1/%'", [&session], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert!(rows == 1 && counts == (100, 100));
        store.idle_checkpoint()?;
        session
    };
    let store = Store::open_data_dir(directory.path())?;
    assert_eq!(list(&store, &session)?[0].text, "item 99");
    store.delete_session(&session)?;
    Ok(())
}
