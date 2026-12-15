//! OpenCode Console device login and Go subscription meters.
//!
//! The Go API key is rejected on console routes; a Console device-login token
//! is accepted. That token belongs to BubblePaw (unlike Claude credentials), so
//! BubblePaw refreshes it and writes the rotated token back atomically. Tokens
//! live only in a user-only file under the data directory: never in SQLite,
//! never in logs, outcomes or command output. The console routes are
//! undocumented; shapes were verified live on 2026-10-21.
mod client;
mod credentials;
mod meter;
mod poller;

pub use client::{CONSOLE_URL, ConsoleClient, Sleeper, tokio_sleeper, user_agent};
pub use credentials::{
    ConsoleCredential, credential_path, delete_credential, read_credential, write_credential,
};
pub use meter::parse_go_status;
pub use poller::OpenCodeUsagePoller;

const MAX_BODY: usize = 1_000_000;
