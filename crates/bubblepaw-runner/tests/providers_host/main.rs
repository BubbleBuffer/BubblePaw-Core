//! Integration tests of one area (providers_host), one binary: each former test file is a module here.
#[path = "../support/chat_messages.rs"]
mod chat_messages;

mod aux_usage;
mod llama_config;
mod net;
mod opencode_console;
mod provider_accounts;
mod provider_ext;
mod provider_host_notices;
mod provider_live;
mod provider_quota;
mod provider_reminders;
mod provider_retry;
mod quota_cli;
mod quota_rejection_evidence;
mod quota_retry_nesting;
mod usage;
mod usage_cli;

pub(crate) async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() }),
    )
}

pub(crate) fn user_req(model: &str, text: &str) -> bubblepaw_core::ModelRequest {
    let msg = bubblepaw_core::Message {
        id: "u".into(),
        session_id: "s".into(),
        role: bubblepaw_core::Role::User,
        content: bubblepaw_core::text_blocks(text),
        created_at: "2026-10-20T12:00:00Z".into(),
        ..Default::default()
    };
    bubblepaw_core::ModelRequest {
        model: model.into(),
        messages: vec![msg],
        ..Default::default()
    }
}

pub(crate) fn write_codex_auth(path: &std::path::Path) {
    let body = serde_json::json!({"tokens":{"access_token":"synthetic","account_id":"synthetic"}});
    std::fs::write(path, body.to_string()).unwrap();
}

pub(crate) fn run_cli(root: &std::path::Path, data: &std::path::Path, args: &[&str]) -> String {
    let out = run_cli_raw(root, data, args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub(crate) fn run_cli_raw(
    root: &std::path::Path,
    data: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_bubblepaw"));
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("BUBBLEPAW_") {
            cmd.env_remove(k);
        }
    }
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .env("HOME", root.join("home"))
        .env("CODEX_HOME", root.join("codex"))
        .arg("--config")
        .arg(root.join("config.toml"))
        .arg("--workspace")
        .arg(root)
        .arg("--data-dir")
        .arg(data)
        .args(args)
        .output()
        .unwrap()
}
