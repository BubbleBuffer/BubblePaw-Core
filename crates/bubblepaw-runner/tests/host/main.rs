//! Integration tests of one area (host), one binary: each former test file is a module here.

#[path = "../support/episode_fixture.rs"]
mod episode_fixture;
#[path = "../support/fixture_binary.rs"]
mod fixture_binary;
#[path = "../support/notice_fixture.rs"]
mod notice_fixture;
#[cfg(unix)]
#[path = "../support/proc_sockets.rs"]
mod proc_sockets;

mod cold_tier;
mod common;
mod host_api_guard;
mod host_attach;
mod host_attach_mcp;
mod live_config;
mod memory_files;
mod runtime_note;
mod stdio_host_parity;
mod tracing;
mod trust_api;
