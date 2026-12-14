//! Typed config reaches the host/session boundaries without any live provider.
use crate::common::{HttpServer, clean_std_command, ok_stdout};
#[allow(unused_imports)]
use crate::message_fixture;
use anyhow::Result;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bubblepaw_core::{Role, Store};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn messages_responses_roles_and_free_fallback_route_through_cli() -> Result<()> {
    let m_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let r_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let f_reqs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let (ms, rs, fs) = (m_reqs.clone(), r_reqs.clone(), f_reqs.clone());
    let app = Router::new()
        .route("/v1/messages", post(move |Json(b): Json<Value>| { ms.lock().unwrap().push(b); async { Json(json!({"type":"message","role":"assistant","content":[{"type":"text","text":"messages ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}})) } }))
        .route("/v1/responses", post(move |Json(b): Json<Value>| {
            rs.lock().unwrap().push(b);
            let c = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"m1","role":"assistant","content":[{"type":"output_text","text":"responses ok"}]}],"usage":{"input_tokens":1,"output_tokens":2}}});
            async move { ([("content-type", "text/event-stream")], format!("data: {c}\n\n")) }
        }))
        .route("/v1/chat/completions", post(move |h: HeaderMap, Json(b): Json<Value>| {
            let fs = fs.clone();
            async move {
                let model = b["model"].as_str().unwrap();
                fs.lock().unwrap().push((model.into(), h["x-opencode-session"].to_str().unwrap().into()));
                if model.ends_with("-free") { (StatusCode::FORBIDDEN, Json(json!({"error":{"type":"FreeTierError"}}))) } else { (StatusCode::OK, Json(json!({"choices":[{"message":{"content":"fallback ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}}))) }
            }
        }));
    let srv = HttpServer::spawn(app).await;
    let base = format!("{}/v1", srv.base);
    let root = tempfile::tempdir()?;
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[model]\nmain='opencode-free/deepseek-v4.1-flash-free'\nfallbacks=['opencode/deepseek-v4.1-flash']\n[providers.opencode-messages]\nbase_url='{base}'\nkey_env='BP_TEST_KEY'\n[providers.local]\nkind='responses'\nbase_url='{base}'\nkey_env='BP_TEST_KEY'\nreasoning={{reasoning_effort='low'}}\n[providers.opencode-free]\nkind='chat-completions'\nbase_url='{base}'\nkey_env='BP_TEST_KEY'\n[providers.opencode]\nkind='chat-completions'\nbase_url='{base}'\nkey_env='BP_TEST_KEY'\n[context]\nauto_summarize=false\n"
        ),
    )?;

    let role = "roles.summary=[\"opencode-messages/claude-haiku-5-5\"]";
    let (ws, db, cfg) = (
        root.path().to_str().unwrap(),
        root.path().join("archive.sqlite"),
        config.to_str().unwrap(),
    );
    let run = |args: &[&str]| {
        let mut cmd = clean_std_command(env!("CARGO_BIN_EXE_bubblepaw"));
        cmd.args([
            "--workspace",
            ws,
            "--db",
            db.to_str().unwrap(),
            "--config",
            cfg,
        ])
        .args(args)
        .env("BP_TEST_KEY", "local-fixture-key")
        .env("CODEX_HOME", root.path().join("absent-codex"));
        async move {
            Result::<String>::Ok(String::from_utf8(ok_stdout(
                tokio::process::Command::from(cmd).output().await?,
            ))?)
        }
    };

    let printed: toml::Value =
        toml::from_str(&run(&["--provider", "demo", "--set", role, "config"]).await?)?;
    assert!(
        printed["providers"]["opencode-messages"]["kind"].as_str() == Some("anthropic-messages")
            && !db.exists()
            && printed["roles"]["summary"]["models"][0].as_str()
                == Some("opencode-messages/claude-haiku-5-5")
    );

    let m_out = run(&[
        "--model",
        "opencode-messages/claude-haiku-5-5",
        "--set",
        role,
        "run",
        "hello",
    ])
    .await?;
    let m0 = m_reqs.lock().unwrap()[0].clone();
    assert!(
        m_out.contains("messages ok")
            && m0["model"] == "claude-haiku-5-5"
            && m0["thinking"]["type"] == "adaptive"
            && m0["output_config"]["effort"] == "low"
    );

    let r_out = run(&["--model", "local/fixture", "run", "hello"]).await?;
    let r_req = r_reqs.lock().unwrap()[0].clone();
    let tools = r_req["tools"].as_array().unwrap();
    assert!(
        r_req["model"] == "fixture"
            && r_req["reasoning"]["effort"] == "low"
            && r_out.contains("responses ok")
    );
    assert!(
        [
            "read",
            "write",
            "edit",
            "search",
            "exec",
            "tool_search",
            "call_tool"
        ]
        .iter()
        .all(|n| tools.iter().any(|t| t["name"] == *n))
            && tools.iter().all(|t| t["name"] != "js")
    );

    let jout = run(&["--json", "run", "hello"]).await?;
    assert!(jout.contains("fallback ok"));
    let sid = crate::common::result_record(&jout)["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let store = Store::open(db)?;
    let history = store.messages(&sid)?;
    assert_eq!(history.iter().filter(|m| m.role == Role::User).count(), 1);
    assert_eq!(
        history
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .provider_state
            .as_ref()
            .unwrap()["_bubblepaw_selected_model"],
        "opencode/deepseek-v4.1-flash"
    );
    assert_eq!(
        *f_reqs.lock().unwrap(),
        vec![
            ("deepseek-v4.1-flash-free".into(), sid.clone()),
            ("deepseek-v4.1-flash".into(), sid)
        ]
    );
    Ok(())
}
