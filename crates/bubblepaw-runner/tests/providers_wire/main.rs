//! Integration tests of one area (`providers_wire`), one binary.

#[path = "../support/chat_messages.rs"]
mod chat_messages;
#[path = "../support/http_server.rs"]
mod http_server;
#[path = "../support/worker_jobs.rs"]
mod worker_jobs;

mod decision_providers;
mod provider_chat;
mod provider_continuation;
mod provider_images;
mod provider_messages;
mod provider_responses;
mod reasoning_replay;
mod reasoning_tool_loops;
mod tools_off_budget_wire;
