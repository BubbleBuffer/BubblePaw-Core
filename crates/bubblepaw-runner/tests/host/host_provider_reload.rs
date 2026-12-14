//! Real host processes and loopback providers only. Credentials are synthetic.
use crate::common::{HttpServer, stdio_bin};
use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

async fn mock_chat(
    block: bool,
    auth_exp: &'static str,
) -> (
    HttpServer,
    Arc<Mutex<Vec<Value>>>,
    Arc<Mutex<Vec<bool>>>,
    Arc<Notify>,
    Arc<Notify>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let auth = Arc::new(Mutex::new(Vec::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (s, a, e, r) = (seen.clone(), auth.clone(), entered.clone(), release.clone());
    let app = Router::new().route("/chat/completions", post(move |h: HeaderMap, Json(body): Json<Value>| {
        let (s, a, e, r) = (s.clone(), a.clone(), e.clone(), r.clone());
        async move {
            a.lock().unwrap().push(h.get("authorization").and_then(|v| v.to_str().ok()) == Some(auth_exp));
            s.lock().unwrap().push(body);
            e.notify_one();
            let msg = if block {
                r.notified().await;
                json!({"role":"assistant","content":null,"reasoning_content":"old-origin-private-reasoning","tool_calls":[{"id":"round-tool","type":"function","function":{"name":"js","arguments":"{\"code\":\"return 1;\"}"}}]})
            } else { json!({"role":"assistant","content":"# Episode\nRetain original decisions."}) };
            Json(json!({"choices":[{"message":msg,"finish_reason":if block {"tool_calls"} else {"stop"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
        }
    }));
    (HttpServer::spawn(app).await, seen, auth, entered, release)
}

fn cfg(main: &str, p: &str, base: &str, m: &str) -> String {
    format!(
        "[agent]\nexecution_mode='js'\n[agents]\nauto_wake=false\n[model]\nmain='{main}'\n[roles]\nsummary='{main}'\n[providers.{p}]\nkind='chat-completions'\nbase_url='{base}'\nkey_env='BP_RELOAD_FIXTURE_KEY'\nmodels=[{{id='{m}'}}]\n"
    )
}

#[tokio::test]
async fn stdio_reload_changes_next_round_rejects_removed_pin_and_compacts() {
    let (old_srv, old_seen, old_auth, old_entered, old_release) =
        mock_chat(true, "Bearer synthetic-local-fixture").await;
    let (new_srv, new_seen, new_auth, _, _) =
        mock_chat(false, "Bearer synthetic-alternate-fixture").await;
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("config.toml");
    std::fs::write(&file, cfg("old/first", "old", &old_srv.base, "first")).unwrap();
    let args = [
        "--config",
        file.to_str().unwrap(),
        "--no-auto-summarize",
        "--read-only",
    ];
    let env = [
        ("BP_RELOAD_FIXTURE_KEY", "synthetic-local-fixture"),
        ("BP_RELOAD_FIXTURE_ALT_TOKEN", "synthetic-alternate-fixture"),
    ];
    let mut host = stdio_bin(root.path(), &root.path().join("state"), &args, &env);
    let session = host.open(json!({})).await;

    host.ok(
        "run.start",
        json!({"session_id": session, "text": "two rounds"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), old_entered.notified())
        .await
        .unwrap();
    std::fs::write(
        &file,
        cfg("new/second", "new", &new_srv.base, "second")
            .replace("BP_RELOAD_FIXTURE_KEY", "BP_RELOAD_FIXTURE_ALT_TOKEN"),
    )
    .unwrap();
    assert_eq!(
        host.ok("config.reload", json!({})).await["active_main"],
        "new/second"
    );
    old_release.notify_one();
    assert_eq!(
        host.wait_run(&session).await["runs"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["status"],
        "completed"
    );
    assert_eq!(old_seen.lock().unwrap()[0]["model"], "first");
    {
        let reqs = new_seen.lock().unwrap();
        assert!(
            reqs.len() == 1
                && reqs[0]["model"] == "second"
                && reqs[0]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|m| m.get("reasoning_content").is_none())
        );
    }

    std::fs::write(&file, "[model]\nmain='new/second'\n[providers.new]\nkind='chat-completions'\nbase_url='http://example.com'\nkey_env='BP_RELOAD_FIXTURE_KEY'\n").unwrap();
    let rej = host.ok("config.reload", json!({})).await;
    assert!(rej["applied"] == false && rej["errors"][0].as_str().unwrap().contains("https"));

    host.ok(
        "run.start",
        json!({"session_id": session, "text": "removed pin", "options": {"model": "old/first"}}),
    )
    .await;
    let failed = host.wait_run(&session).await;
    let last = failed["runs"].as_array().unwrap().last().unwrap();
    assert!(
        last["status"] == "failed"
            && last["error"].as_str().unwrap().contains("old")
            && new_seen.lock().unwrap().len() == 1
    );

    let before_msgs = host
        .ok("session.state", json!({"session_id": session}))
        .await["messages"]
        .clone();
    let res = host
        .ok(
            "session.compact",
            json!({"session_id": session, "focus": "Keep exact identifiers"}),
        )
        .await;
    {
        let seen = new_seen.lock().unwrap();
        assert!(
            res["notice"]
                .as_str()
                .unwrap()
                .contains("Context summarized")
                && seen.len() == 2
        );
        let msgs = seen[1]["messages"].as_array().unwrap();
        assert!(
            msgs[0]["role"] == "system"
                && !msgs[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("Keep exact identifiers")
        );
        assert!(msgs.iter().skip(1).any(|m| {
            m["role"] == "user"
                && m["content"].as_str().is_some_and(|c| {
                    c.starts_with("<harness>\nEPISODE MEMORY BRANCH")
                        && c.contains("Keep exact identifiers")
                })
        }));
    }
    assert_eq!(
        host.ok("session.state", json!({"session_id": session}))
            .await["messages"],
        before_msgs
    );
    assert!(
        host.ok(
            "run.start",
            json!({"session_id": session, "text": "/compact preserve"})
        )
        .await["notice"]
            .as_str()
            .unwrap()
            .contains("Nothing to compact")
    );
    assert!(
        old_auth.lock().unwrap().iter().all(|a| *a) && new_auth.lock().unwrap().iter().all(|a| *a)
    );
    host.stop().await;
}
