//! Scripted memory-file acceptance; no model or external transport calls.
use crate::common::{DoneProvider, write_file};
#[allow(unused_imports)]
use crate::notice_fixture;
use bubblepaw_core::{Harness, HarnessConfig, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::memory_files::{MAX_MEMORY_BYTES, MemoryFiles};
use notice_fixture::Notices;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn mem(store: &Store, ws: &Path, user: Option<PathBuf>) -> MemoryFiles {
    MemoryFiles::new(store.clone(), ws.to_owned(), user, true)
}

async fn persist_notices(store: &Store, memory: &MemoryFiles, session: &str) -> Vec<String> {
    let notices = memory.take_changes(session);
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(Notices::new("memory_notices", notices.clone())))
        .unwrap();
    assert_eq!(
        Harness::new(
            store.clone(),
            Arc::new(DoneProvider),
            tools,
            HarnessConfig::default()
        )
        .prompt(session, "persist", RunOptions::default())
        .await
        .unwrap()
        .status,
        "completed"
    );
    notices
}

#[test]
fn framing_git_order_caps_and_dedup() {
    let root = tempfile::tempdir().unwrap();
    let (repo, user, empty) = (
        root.path().join("repo"),
        root.path().join("user"),
        root.path().join("empty"),
    );
    let ws = repo.join("one");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&empty).unwrap();
    write_file(repo.join(".git"), "gitdir: elsewhere");
    for (p, text) in [
        (root.path().join("AGENTS.md"), "outside git root"),
        (user.join("AGENTS.md"), "USER-FIRST"),
        (repo.join("AGENTS.md"), "ROOT-AGENTS"),
        (ws.join("AGENTS.md"), "LEAF-AGENTS @import.md"),
        (ws.join("CLAUDE.md"), "LEAF-AGENTS @import.md"),
        (ws.join("import.md"), "do not expand imports"),
    ] {
        write_file(p, text);
    }

    let store = Store::in_memory().unwrap();
    let s = store.create_session("order").unwrap().id;
    let prompt = mem(&store, &ws, Some(user))
        .system_prompt(&s, "base")
        .unwrap();
    assert!(prompt.contains("Repository memory files (frozen at session start):"));
    let pos: Vec<_> = ["USER-FIRST", "ROOT-AGENTS", "LEAF-AGENTS"]
        .iter()
        .map(|t| prompt.find(t).unwrap())
        .collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]) && prompt.matches("LEAF-AGENTS").count() == 1);
    assert!(
        prompt.contains("@import.md")
            && !prompt.contains("outside git root")
            && !prompt.contains("do not expand imports")
    );

    let s_empty = store.create_session("empty").unwrap().id;
    let off = MemoryFiles::new(store.clone(), ws, None, false);
    assert_eq!(
        mem(&store, &empty, None)
            .system_prompt(&s_empty, "base")
            .unwrap(),
        "base"
    );
    let before = store.storage_stats().unwrap().transaction_count;
    assert_eq!(off.system_prompt(&s_empty, "base").unwrap(), "base");
    assert_eq!(store.storage_stats().unwrap().transaction_count, before);

    let dup_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dup_dir.path().join(".git")).unwrap();
    let dws = dup_dir.path().join("nested");
    let large = "same oversized instructions\n".repeat(MAX_MEMORY_BYTES / 10);
    write_file(dup_dir.path().join("AGENTS.md"), &large);
    write_file(dws.join("AGENTS.md"), &large);
    let s2 = store.create_session("dup").unwrap().id;
    assert!(
        mem(&store, &dws, None)
            .system_prompt(&s2, "")
            .unwrap()
            .contains("truncated at 32 KiB")
    );
    let snap: serde_json::Value = serde_json::from_slice(
        &store
            .attachment(&s2, "bubblepaw-memory-files-v1")
            .unwrap()
            .unwrap()
            .1,
    )
    .unwrap();
    let files = snap["files"].as_array().unwrap();
    assert!(
        files.len() == 2
            && files[1]["duplicate_of"] == files[0]["path"]
            && files[1]["content"] == ""
    );
}

#[tokio::test]
async fn changes_add_remove_once_reopen_freeze_and_children() {
    let root = tempfile::tempdir().unwrap();
    let (ws, db) = (root.path().join("workspace"), root.path().join("chat.db"));
    let path = ws.join("AGENTS.md");
    write_file(&path, "ORIGINAL");
    let store = Store::open(&db).unwrap();
    let s = store.create_session("durable").unwrap().id;
    let inst = mem(&store, &ws, None);
    let frozen = inst.system_prompt(&s, "base").unwrap();
    let before = store.storage_stats().unwrap().transaction_count;
    inst.check(&s).unwrap();
    assert!(
        inst.system_prompt(&s, "base").unwrap() == frozen
            && inst.take_changes(&s).is_empty()
            && store.storage_stats().unwrap().transaction_count == before
    );

    write_file(&path, "EDITED-CONTENT");
    write_file(ws.join("CLAUDE.md"), "ADDED");
    inst.check(&s).unwrap();
    let notes = persist_notices(&store, &inst, &s).await;
    assert!(
        notes.iter().any(|n| n.contains("EDITED-CONTENT"))
            && notes.iter().any(|n| n.contains("ADDED"))
    );
    drop((inst, store));

    let store = Store::open(&db).unwrap();
    let inst = mem(&store, &ws, None);
    assert!(inst.system_prompt(&s, "base").unwrap() == frozen && inst.take_changes(&s).is_empty());
    std::fs::remove_file(&path).unwrap();
    inst.check(&s).unwrap();
    assert!(persist_notices(&store, &inst, &s).await[0].contains("\"content\":null"));

    let child_dir = root.path().join("child");
    write_file(child_dir.join("AGENTS.md"), "CHILD-CONTENT");
    let child = store
        .create_session_with_parent("child", Default::default(), Some(&s))
        .unwrap()
        .id;
    let cm = mem(&store, &child_dir, None);
    assert!(
        cm.system_prompt(&child, "child base")
            .unwrap()
            .contains("CHILD-CONTENT")
    );
    write_file(child_dir.join("AGENTS.md"), "NEW-CHILD");
    cm.check(&child).unwrap();
    assert!(cm.take_changes(&child).len() == 1 && inst.take_changes(&s).is_empty());
}
