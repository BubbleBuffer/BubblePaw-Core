//! Effect lookup must preserve unrelated cold storage.
use super::*;

fn call() -> ToolCall {
    ToolCall {
        id: id(),
        name: "external-effect".into(),
        arguments: serde_json::json!({}),
    }
}
fn state(store: &Store, invocation: &str) -> Result<String> {
    store.read(|conn| {
        Ok(conn.query_row(
            "SELECT state FROM effects WHERE id=?1",
            [invocation],
            |row| row.get(0),
        )?)
    })
}

#[test]
fn effect_lookups_preserve_archived_chats() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let root = store.create_session("active root")?;
    let child = store.create_session_with_parent(
        "active child",
        ContextStrategy::default(),
        Some(&root.id),
    )?;
    let completed = store.dispatch_nested(&child.id, "run", &call())?;
    let uncertain = store.dispatch_nested(&child.id, "run", &call())?;

    let archived = store.create_session("unrelated archive")?;
    let arch_path = store.chat_path(&archived.id)?.unwrap();
    assert!(store.archive_chat(&archived.id)?);
    let arch_bytes = std::fs::read(cold::archive_path(&arch_path))?;
    store
        .0
        .layout
        .as_ref()
        .unwrap()
        .catalog
        .lock()
        .unwrap()
        .execute(
            "UPDATE sessions SET last_activity='9999-01-01T00:00:00Z' WHERE id=?1",
            [&archived.id],
        )?;

    assert!(store.effect_completed("missing-completion").is_err());
    assert!(store.effect_unknown("missing-unknown").is_err());
    store.effect_completed(&completed)?;
    store.effect_unknown(&uncertain)?;
    assert!(!arch_path.exists() && std::fs::read(cold::archive_path(&arch_path))? == arch_bytes);
    assert!(store.active_session_metadata(&archived.id)?.is_none());
    let owner = store.scoped(&child.id)?.unwrap();
    assert_eq!(
        (
            state(&owner, &completed)?.as_str(),
            state(&owner, &uncertain)?.as_str()
        ),
        ("completed", "unknown")
    );
    Ok(())
}
