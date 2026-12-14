//! Without `--data-dir`, every workspace uses one central store under the local data home.
use crate::common::{isolated_cmd, ok_stdout, result_record};
use bubblepaw_core::Store;
use serde_json::Value;
use std::path::Path;

fn run_ws(home: &Path, ws: &Path, args: &[&str]) -> String {
    let mut cmd = isolated_cmd(env!("CARGO_BIN_EXE_bubblepaw"), &home.join("home"), ws);
    cmd.env("LOCALAPPDATA", home.join("local"))
        .env("XDG_DATA_HOME", home.join("xdg"))
        .args(["--provider", "demo", "--json", "--workspace"])
        .arg(ws)
        .args(args);
    String::from_utf8(ok_stdout(cmd.output().unwrap())).unwrap()
}

fn session_of(home: &Path, ws: &Path, msg: &str) -> String {
    result_record(&run_ws(home, ws, &["run", msg]))["session_id"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn workspaces_without_data_dir_share_the_central_store_and_keep_their_workspaces() {
    let root = tempfile::tempdir().unwrap();
    let (first, second) = (root.path().join("first"), root.path().join("second"));
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let (first, second) = (
        first.canonicalize().unwrap(),
        second.canonicalize().unwrap(),
    );

    let (a, b) = (
        session_of(root.path(), &first, "hello from the first workspace"),
        session_of(root.path(), &second, "hello from the second workspace"),
    );
    assert_ne!(a, b);
    let base = root.path().join("local").join("BubblePaw-Core");
    let entries: Vec<_> = std::fs::read_dir(&base)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["store"]);
    let listed: Vec<Value> =
        serde_json::from_str(&run_ws(root.path(), &second, &["sessions"])).unwrap();
    let ids: Vec<_> = listed.iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(
        ids.contains(&a.as_str()) && ids.contains(&b.as_str()),
        "{ids:?}"
    );
    let store = Store::open_data_dir(base.join("store")).unwrap();
    assert_eq!(
        store.session_workspace(&a).unwrap().as_deref(),
        Some(first.as_path())
    );
    assert_eq!(
        store.session_workspace(&b).unwrap().as_deref(),
        Some(second.as_path())
    );
}
