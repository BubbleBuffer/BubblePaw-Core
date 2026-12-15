use super::*;
use bubblepaw_core::{ContextStrategy, Store};

#[tokio::test]
async fn child_cancel_checks_direct_parent_workspace_and_stops_running_subtree() {
    let root = fixture();
    let foreign = tempfile::tempdir().unwrap();
    let foreign_child = {
        let store = Store::open_data_dir(root.path().join("data")).unwrap();
        let parent = store
            .create_session_with_workspace("foreign", foreign.path())
            .unwrap();
        store
            .create_session_with_parent("foreign child", ContextStrategy::Lcm, Some(&parent.id))
            .unwrap()
            .id
    };
    let extensions = root.path().join("extensions.json");
    let fake_ext = fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw-fake-extension"),
        "bubblepaw-fake-extension",
    );
    std::fs::write(
        &extensions,
        serde_json::to_vec(
            &json!([{"id": "fake", "command": fake_ext, "args": [], "cwd": root.path()}]),
        )
        .unwrap(),
    )
    .unwrap();
    let mut host = start_host(
        root.path(),
        &[
            "--model",
            "fake/code-model",
            "--set",
            "agent.execution_mode='js'",
            "--extensions",
            extensions.to_str().unwrap(),
        ],
    );

    let parent = host.open(json!({"title":"parent"})).await;
    let child = host.open(json!({"parent_session_id": parent})).await;
    let grandchild = host.open(json!({"parent_session_id": child})).await;
    for params in [
        json!({"parent": parent, "child": grandchild}),
        json!({"parent": parent, "child": foreign_child}),
    ] {
        assert!(
            host.call("child.cancel", params)
                .await
                .get("error")
                .is_some()
        );
    }
    assert_eq!(
        host.ok(
            "child.cancel",
            json!({"parent": child, "child": grandchild})
        )
        .await["status"],
        "cancelled"
    );

    let live_parent = host.open(json!({"title":"running subtree"})).await;
    let inner = "js await tools.agent({profile:'read-only',task:'hang'}); await wait({ms:600000});";
    let root_script = format!(
        "text(await tools.agent({{profile:'read-only',task:{}}}));",
        serde_json::to_string(inner).unwrap()
    );
    let parent_run = host
        .ok(
            "run.start",
            json!({"session_id": live_parent, "text": "Start", "script": root_script}),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let running = |st: &Value| {
        st["runs"]
            .as_array()
            .unwrap()
            .last()
            .is_some_and(|r| r["status"] == "running")
    };
    let (cid, gid) = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let list = host.ok("session.list", json!({})).await;
            let arr = list.as_array().unwrap();
            if let Some(c) = arr.iter().find(|s| s["parent_session_id"] == live_parent)
                && let Some(g) = arr.iter().find(|s| s["parent_session_id"] == c["id"])
            {
                let (c_id, g_id) = (
                    c["id"].as_str().unwrap().to_owned(),
                    g["id"].as_str().unwrap().to_owned(),
                );
                let ps = host
                    .ok("session.state", json!({"session_id": live_parent}))
                    .await;
                let cs = host.ok("session.state", json!({"session_id": c_id})).await;
                let gs = host.ok("session.state", json!({"session_id": g_id})).await;
                if ps["runs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["id"] == parent_run && r["status"] == "completed")
                    && running(&cs)
                    && running(&gs)
                {
                    break (c_id, g_id);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(
        host.ok("child.cancel", json!({"parent": live_parent, "child": cid}))
            .await["status"],
        "cancelled"
    );
    for (s, max_pending) in [(&cid, 1usize), (&gid, 0usize)] {
        let state = host.ok("session.state", json!({"session_id": s})).await;
        let last = state["runs"].as_array().unwrap().last().unwrap();
        let effects = state["pending_effects"].as_array().unwrap();
        assert!(
            last["status"] == "cancelled"
                && effects.len() <= max_pending
                && effects
                    .iter()
                    .all(|e| e["state"] == "unknown" && e["run_id"] == last["id"])
        );
    }
    let next = host
        .ok(
            "run.start",
            json!({"session_id": live_parent, "text": "probe"}),
        )
        .await;
    host.state_until(&live_parent, |s| {
        s["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == next["id"] && r["status"] == "completed")
    })
    .await;
    host.stop().await;
}
