//! Offline acceptance of names, isolated runs and archive-only retention.
use crate::common::{isolated_cmd, ok_stdout, stdio_bin};
use bubblepaw_core::{ContextStrategy, Store};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Output};

const BASE: [&str; 5] = [
    "--set",
    "agent.execution_mode='js'",
    "--provider",
    "demo",
    "--no-auto-summarize",
];

fn run_cli(r: &Path, data: &Path, cfg: &Path, args: &[&str]) -> Output {
    isolated_cmd(env!("CARGO_BIN_EXE_bubblepaw"), &r.join("home"), r)
        .args(BASE)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--workspace",
            r.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .args(args)
        .output()
        .unwrap()
}

#[tokio::test]
async fn names_and_ephemeral_runs_preserve_store_and_remove_spills() {
    let root = tempfile::tempdir().unwrap();
    let (r, data, script, cfg) = (
        root.path(),
        root.path().join("data"),
        root.path().join("run.js"),
        root.path().join("cfg.toml"),
    );
    fs::write(&cfg, "").unwrap();
    fs::write(&script, "return 'searchable';").unwrap();
    ok_stdout(run_cli(
        r,
        &data,
        &cfg,
        &["script", script.to_str().unwrap(), "--name", "Named"],
    ));
    let session = Store::open_data_dir(&data)
        .unwrap()
        .list_sessions()
        .unwrap()
        .remove(0)
        .id;

    let mut host = stdio_bin(r, &data, &BASE, &[]);
    assert_eq!(
        host.ok(
            "session.rename",
            json!({"session_id":session,"title":"API name"})
        )
        .await["title"],
        "API name"
    );
    assert_eq!(
        host.ok(
            "run.start",
            json!({"session_id":session,"text":"/rename Final name"})
        )
        .await["title"],
        "Final name"
    );
    assert!(
        host.call("session.rename", json!({"session_id":session,"title":"  "}))
            .await
            .get("error")
            .is_some()
    );
    host.stop().await;

    let hits: Value = serde_json::from_slice(&ok_stdout(run_cli(
        r,
        &data,
        &cfg,
        &["search", "searchable"],
    )))
    .unwrap();
    let store = Store::open_data_dir(&data).unwrap();
    assert!(
        hits[0]["title"] == "Final name" && store.session(&session).unwrap().title == "Final name"
    );
    let before_rev = store.revision();
    drop(store);

    fs::write(&script, "return 'x'.repeat(100000);").unwrap();
    let stdout = String::from_utf8(ok_stdout(run_cli(
        r,
        &data,
        &cfg,
        &["script", script.to_str().unwrap(), "--no-session"],
    )))
    .unwrap();
    let store = Store::open_data_dir(&data).unwrap();
    let p = stdout
        .split('"')
        .find(|s| s.contains("bubblepaw-ephemeral-"))
        .unwrap();
    assert!(
        !Path::new(p).exists()
            && store.revision() == before_rev
            && store.list_sessions().unwrap().len() == 1
    );
}

#[test]
fn startup_retention_and_archive_rebuild_preserve_non_expired_trees() {
    let root = tempfile::tempdir().unwrap();
    let (r, data, cfg) = (
        root.path(),
        root.path().join("data"),
        root.path().join("cfg.toml"),
    );
    let store = Store::open_data_dir(&data).unwrap();
    let expired = store.create_session("expired").unwrap().id;
    let child = store
        .create_session_with_parent("descendant", ContextStrategy::Lcm, Some(&expired))
        .unwrap()
        .id;
    let (active, recent, unknown) = (
        store.create_session("old active").unwrap().id,
        store.create_session("recent archive").unwrap().id,
        store.create_session("legacy archive").unwrap().id,
    );
    store
        .store_attachment(&expired, "file-checkpoint/fixture", "{}", b"preimage")
        .unwrap();
    let spills = bubblepaw_runner::spill::SpillStore::new(&data).unwrap();
    spills.attach(&store);
    for id in [&expired, &child] {
        spills.save(id, "spill").unwrap();
    }
    for id in [&expired, &recent, &unknown] {
        assert!(store.archive_chat(id).unwrap());
    }
    let cutoff = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
    store.catalog_rebuild().unwrap();
    assert!(
        store
            .archived_roots_before(&cutoff)
            .unwrap()
            .contains(&recent)
    );
    drop(store);

    fs::write(&cfg, "[storage]\narchive_after_days=0\n").unwrap();
    let cat = rusqlite::Connection::open(data.join("catalog.db")).unwrap();
    cat.execute(
        "UPDATE metadata SET value='2000-01-01T00:00:00Z' WHERE key=?1",
        [format!("archived_at:{expired}")],
    )
    .unwrap();
    cat.execute(
        "DELETE FROM metadata WHERE key=?1",
        [format!("archived_at:{unknown}")],
    )
    .unwrap();
    rusqlite::Connection::open(data.join("chats").join(format!("{active}.db"))).unwrap()
        .execute("UPDATE sessions SET data=json_set(data,'$.created_at','2000-01-01T00:00:00Z','$.updated_at','2000-01-01T00:00:00Z') WHERE id=?1", [&active]).unwrap();

    let out = run_cli(
        r,
        &data,
        &cfg,
        &["--set", "storage.archived_retention_days=7", "sessions"],
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("deleted chat {expired}")));
    let ids: Vec<String> = serde_json::from_slice::<Vec<Value>>(&ok_stdout(out))
        .unwrap()
        .into_iter()
        .map(|s| s["id"].as_str().unwrap().into())
        .collect();
    for id in [&expired, &child] {
        assert!(!ids.contains(id) && !data.join("spill").join(id).exists());
    }
    for id in [&active, &recent, &unknown] {
        assert!(ids.contains(id));
    }
    let ex: bool = cat
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key=?1)",
            [format!("archived_at:{expired}")],
            |r| r.get(0),
        )
        .unwrap();
    drop(cat);
    assert!(
        !ex && !data
            .join("chats")
            .join(format!("{expired}.db.zst"))
            .exists()
    );

    let store = Store::open_data_dir(&data).unwrap();
    store.session(&recent).unwrap();
    assert!(
        !store
            .archived_roots_before(&cutoff)
            .unwrap()
            .contains(&recent)
    );
}
