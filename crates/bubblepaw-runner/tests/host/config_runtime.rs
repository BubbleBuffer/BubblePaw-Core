//! Typed config reaches the host/session boundaries without any live provider.
#[allow(unused_imports)]
use crate::message_fixture;
use anyhow::{Result, ensure};
use bubblepaw_core::{Role, Store};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
};

#[path = "config_runtime/responses.rs"]
mod responses;

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bubblepaw"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BUBBLEPAW_") {
            command.env_remove(name);
        }
    }
    for name in ["OPENAI_API_KEY", "OPENCODE_API_KEY", "OPENROUTER_API_KEY"] {
        command.env_remove(name);
    }
    command
        .args(["--workspace"])
        .arg(root)
        .arg("--db")
        .arg(root.join("archive.sqlite"));
    command
}

#[tokio::test]
async fn messages_role_and_registry_route_through_cli() -> Result<()> {
    use axum::{Json, Router, routing::post};
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let app = Router::new().route("/v1/messages", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(body);
            Json(json!({"type":"message","role":"assistant","content":[{"type":"text","text":"messages fixture complete"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let root = tempfile::tempdir()?;
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[providers.opencode-messages]\nbase_url='{base}'\nkey_env='BUBBLEPAW_TEST_MESSAGES_KEY'\n[context]\nauto_summarize=false\n"
        ),
    )?;
    let role = "roles.summary=[\"opencode-messages/claude-haiku-5-5\"]";
    let output = command(root.path())
        .arg("--config")
        .arg(&config)
        .args(["--provider", "demo", "--set", role, "config"])
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: toml::Value = toml::from_str(&String::from_utf8(output.stdout)?)?;
    assert_eq!(
        printed["providers"]["opencode-messages"]["kind"].as_str(),
        Some("anthropic-messages")
    );
    assert_eq!(
        printed["roles"]["summary"]["models"][0].as_str(),
        Some("opencode-messages/claude-haiku-5-5")
    );
    assert!(!root.path().join("archive.sqlite").exists());

    let mut cli = command(root.path());
    cli.arg("--config")
        .arg(&config)
        .args([
            "--model",
            "opencode-messages/claude-haiku-5-5",
            "--set",
            role,
            "run",
            "hello",
        ])
        .env("BUBBLEPAW_TEST_MESSAGES_KEY", "local-fixture-key")
        .env("CODEX_HOME", root.path().join("absent-codex"));
    let output = tokio::process::Command::from(cli).output().await?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut configured = std::fs::read_to_string(&config)?;
    configured.push_str("\n[model]\nmain='opencode-messages/claude-haiku-5-5'\n");
    std::fs::write(&config, configured)?;
    let mut cli = command(root.path());
    cli.arg("--config")
        .arg(&config)
        .args(["run", "config model hello"])
        .env("BUBBLEPAW_TEST_MESSAGES_KEY", "local-fixture-key")
        .env("CODEX_HOME", root.path().join("absent-codex"));
    let second = tokio::process::Command::from(cli).output().await?;
    server.abort();
    ensure!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["model"], "claude-haiku-5-5");
    assert_eq!(requests[1]["output_config"]["effort"], "low");
    assert_eq!(requests[0]["model"], "claude-haiku-5-5");
    assert_eq!(requests[0]["thinking"]["type"], "adaptive");
    assert_eq!(requests[0]["output_config"]["effort"], "low");
    assert!(String::from_utf8_lossy(&output.stdout).contains("messages fixture complete"));
    Ok(())
}

#[tokio::test]
async fn configured_free_main_falls_through_403_without_replaying_task_and_persists_route()
-> Result<()> {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    let requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen = requests.clone();
    let app=Router::new().route("/v1/chat/completions", post(move |headers:HeaderMap,Json(body):Json<Value>| {
        let seen=seen.clone();
        async move {
            let model=body["model"].as_str().unwrap();
            seen.lock().unwrap().push((model.into(),headers["x-opencode-session"].to_str().unwrap().into()));
            if model.ends_with("-free") {
                (StatusCode::FORBIDDEN,Json(json!({"error":{"type":"FreeTierError"}})))
            } else {
                (StatusCode::OK,Json(json!({"choices":[{"message":{"content":"fallback fixture complete"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}})))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let root = tempfile::tempdir()?;
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[model]\nmain='opencode-free/deepseek-v4.1-flash-free'\nfallbacks=['opencode/deepseek-v4.1-flash']\n[providers.opencode-free]\nkind='chat-completions'\nbase_url='{base}'\nkey_env='BUBBLEPAW_TEST_ROUTE_KEY'\n[providers.opencode]\nkind='chat-completions'\nbase_url='{base}'\nkey_env='BUBBLEPAW_TEST_ROUTE_KEY'\n[context]\nauto_summarize=false\n"
        ),
    )?;
    let mut cli = command(root.path());
    cli.arg("--config")
        .arg(&config)
        .args(["run", "hello"])
        .env("BUBBLEPAW_TEST_ROUTE_KEY", "synthetic");
    let output = tokio::process::Command::from(cli).output().await?;
    server.abort();
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("fallback fixture complete"));
    let store = Store::open(root.path().join("archive.sqlite"))?;
    let session = store.list_sessions()?.remove(0);
    let history = store.messages(&session.id)?;
    assert_eq!(history.iter().filter(|m| m.role == Role::User).count(), 1);
    let answer = history.iter().find(|m| m.role == Role::Assistant).unwrap();
    assert_eq!(
        answer.provider_state.as_ref().unwrap()["_bubblepaw_selected_model"],
        "opencode/deepseek-v4.1-flash"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0],
        ("deepseek-v4.1-flash-free".into(), session.id.clone())
    );
    assert_eq!(requests[1], ("deepseek-v4.1-flash".into(), session.id));
    Ok(())
}
