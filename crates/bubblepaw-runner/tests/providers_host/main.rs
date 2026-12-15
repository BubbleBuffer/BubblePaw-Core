//! Integration tests of one area (providers_host), one binary: each former test file is a module here.
#[path = "../support/chat_messages.rs"]
mod chat_messages;

mod net;
mod opencode_console;
mod provider_ext;
mod provider_host_notices;
mod provider_live;
mod provider_quota;
mod provider_retry;
mod usage;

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
