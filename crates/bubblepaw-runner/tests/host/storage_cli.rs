//! Offline storage commands exercise the real binary without provider credentials.
use crate::common::{isolated_cmd, ok_stdout};
use bubblepaw_core::{ContextStrategy, Message, Role, Store, fingerprint, text_blocks};
use serde_json::Value;
use std::{fs, path::Path};

fn msg(session: &str, role: Role, text: &str) -> Message {
    Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session.into(),
        role,
        content: text_blocks(text),
        created_at: "2026-10-12T12:00:00Z".into(),
        ..Default::default()
    }
}
fn hashes(data: &Path, ids: &[&str]) -> Vec<Option<String>> {
    std::iter::once(data.join("catalog.db"))
        .chain(
            ids.iter()
                .map(|id| data.join("chats").join(format!("{id}.db"))),
        )
        .map(|p| fs::read(p).ok().map(|b| fingerprint(&b)))
        .collect()
}

#[test]
fn export_catalog_rebuild_serving_wipe_archive_search_and_tree_delete() {
    let root = tempfile::tempdir().unwrap();
    let (r, data, cfg) = (
        root.path(),
        root.path().join("data"),
        root.path().join("config.toml"),
    );
    fs::write(
        &cfg,
        "[providers.codex]\nauth_file = 'missing-credentials.json'\n",
    )
    .unwrap();
    let (cs, rs, ds) = (
        cfg.to_str().unwrap(),
        r.to_str().unwrap(),
        data.to_str().unwrap(),
    );
    let base = ["--config", cs, "--workspace", rs, "--data-dir", ds];
    let cli = |args: &[&str]| {
        isolated_cmd(env!("CARGO_BIN_EXE_bubblepaw"), &r.join("home"), r)
            .args(base)
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| ok_stdout(cli(args));
    let j = |args: &[&str]| serde_json::from_slice::<Value>(&ok(args)).unwrap();

    let store = Store::open_data_dir(&data).unwrap();
    let parent = store.create_session("root chat").unwrap().id;
    let child = store
        .create_session_with_parent("child", ContextStrategy::Lcm, Some(&parent))
        .unwrap()
        .id;
    let payload = "large blob output with newline\n".repeat(400);
    let meta =
        r#"{"filename":"synthetic.bin","size":6000,"media_type":"application/octet-stream"}"#;
    let hash = store
        .store_attachment(&parent, "synthetic-binary", meta, &[0, 1, 255].repeat(2000))
        .unwrap();
    store
        .append_batch(&[
            msg(&parent, Role::User, "one\ntwo"),
            msg(&parent, Role::Tool, &payload),
            msg(&child, Role::Assistant, "child reply"),
        ])
        .unwrap();
    drop(store);

    let before = hashes(&data, &[&parent, &child]);
    let text = String::from_utf8(ok(&["export", &parent])).unwrap();
    let recs: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let att = recs[0]["attachments"].as_array().unwrap();
    assert!(
        recs.len() == 2
            && recs.iter().any(|r| r["message"]["content"] == payload)
            && recs.iter().all(|r| r["session_id"] == parent)
    );
    assert!(recs.iter().any(|r| {
        r["child_session_ids"]
            .as_array()
            .is_some_and(|ids| ids.contains(&Value::String(child.clone())))
    }));
    assert!(
        att.len() == 1
            && att[0]["id"] == "synthetic-binary"
            && att[0]["blob_hash"] == hash
            && att[0]["data"] == "AAH/".repeat(2000)
    );
    assert!(before == hashes(&data, &[&parent, &child]) && !r.join("home/codex").exists());

    let cv = j(&["export", &child]);
    assert!(
        cv["session_id"] == child
            && cv["parent_session_id"] == parent
            && cv["message"]["content"] == "child reply"
    );
    let out = r.join("history.jsonl");
    let out_s = out.to_str().unwrap();
    ok(&["export", &parent, "--out", out_s]);
    assert!(
        fs::read(&out).unwrap() == text.as_bytes()
            && !cli(&["export", &parent, "--out", out_s]).status.success()
    );

    let (chat, archived) = (
        data.join("chats").join(format!("{parent}.db")),
        data.join("chats").join(format!("{parent}.db.zst")),
    );
    let orig = ok(&["history", &parent]);
    fs::remove_file(data.join("catalog.db")).unwrap();
    assert_eq!(j(&["catalog", "rebuild"])["sessions"], 2);
    ok(&["serving", "wipe"]);
    assert_eq!(ok(&["history", &parent]), orig);

    let search = || j(&["search", "blob", "--chat", &parent]);
    let hits = search();
    ok(&["archive", &parent]);
    assert!(
        hits.as_array().unwrap().len() == 1
            && archived.exists()
            && !chat.exists()
            && ok(&["export", &parent]) == text.as_bytes()
    );
    ok(&["unarchive", &parent]);
    assert!(chat.exists() && !archived.exists() && hits == search());

    ok(&["delete", &parent]);
    assert!(
        !chat.exists()
            && j(&["sessions"]).as_array().unwrap().is_empty()
            && search().as_array().unwrap().is_empty()
    );
}
