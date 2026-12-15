//! Consolidated provider, context, and episode integration test binary.
#[path = "../support/chat_messages.rs"]
mod chat_messages;
#[path = "../support/episode_fixture.rs"]
mod episode_fixture;
#[path = "../support/http_server.rs"]
mod http_server;
#[path = "../support/worker_jobs.rs"]
mod worker_jobs;
#[path = "../common/hook.rs"]
mod hook;

#[cfg(feature = "net")]
mod net;
mod opencode_console;
mod provider_ext;
mod provider_host_notices;
mod provider_live;
mod provider_quota;
mod provider_retry;
mod usage;

#[path = "../providers_wire/decision_providers.rs"]
mod decision_providers;
#[path = "../providers_wire/provider_chat.rs"]
mod provider_chat;
#[path = "../providers_wire/provider_continuation.rs"]
mod provider_continuation;
#[path = "../providers_wire/provider_images.rs"]
mod provider_images;
#[path = "../providers_wire/provider_messages.rs"]
mod provider_messages;
#[path = "../providers_wire/provider_responses.rs"]
mod provider_responses;
#[path = "../providers_wire/reasoning_replay.rs"]
mod reasoning_replay;
#[path = "../providers_wire/reasoning_tool_loops.rs"]
mod reasoning_tool_loops;
#[path = "../providers_wire/tools_off_budget_wire.rs"]
mod tools_off_budget_wire;

#[path = "../context/context_growth.rs"]
mod context_growth;
#[path = "../context/discovery_snapshot.rs"]
mod discovery_snapshot;
#[path = "../context/manual_compaction.rs"]
mod manual_compaction;
#[path = "../context/reminder_window.rs"]
mod reminder_window;
#[path = "../context/spill.rs"]
mod spill;
#[path = "../context/storage_context.rs"]
mod storage_context;
#[path = "../context/summarization.rs"]
mod summarization;
#[path = "../context/wire_order.rs"]
mod wire_order;

#[path = "../episode/episode_background.rs"]
mod episode_background;
#[path = "../episode/episode_background_lifecycle.rs"]
mod episode_background_lifecycle;
#[path = "../episode/episode_forks.rs"]
mod episode_forks;
#[path = "../episode/episode_forks_extension.rs"]
mod episode_forks_extension;
#[path = "../episode/episode_forks_http.rs"]
mod episode_forks_http;
#[path = "../episode/episode_forks_tool_loop.rs"]
mod episode_forks_tool_loop;
#[path = "../episode/episode_forks_wire.rs"]
mod episode_forks_wire;
#[path = "../episode/episode_models.rs"]
mod episode_models;
#[path = "../episode/episode_summary_retry.rs"]
mod episode_summary_retry;
#[path = "../episode/episodes.rs"]
mod episodes;
#[path = "../episode/side_call_forks.rs"]
mod side_call_forks;
#[path = "../episode/untraced_fork.rs"]
mod untraced_fork;

#[path = "../provider_http_dump.rs"]
mod provider_http_dump;
#[path = "../provider_live_forks.rs"]
mod provider_live_forks;
#[path = "../quota_scheduling.rs"]
mod quota_scheduling;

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
