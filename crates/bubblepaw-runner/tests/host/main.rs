//! Consolidated platform-sensitive integration test binary (`host`, `children`, `tools`, `remote`, `rewind`).

#[path = "../support/checkpoint_write.rs"]
mod checkpoint_write;
#[path = "../support/eventually.rs"]
mod eventually;
#[path = "../support/fixture_binary.rs"]
mod fixture_binary;
#[path = "../../../bubblepaw-core/tests/support/legacy_checkpoint.rs"]
mod legacy_checkpoint;
#[path = "../support/notice_fixture.rs"]
mod notice_fixture;
#[cfg(unix)]
#[path = "../support/proc_sockets.rs"]
mod proc_sockets;
#[path = "../tools/test_support.rs"]
mod test_support;
#[cfg(windows)]
#[path = "../support/windows_command.rs"]
mod windows_command;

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

#[path = "../tools/artifacts.rs"]
mod artifacts;
#[path = "../children/mod.rs"]
mod children;
#[path = "../tools/history_tools.rs"]
mod history_tools;
#[path = "../tools/images.rs"]
mod images;
#[path = "../tools/input_files.rs"]
mod input_files;
#[path = "../remote/mod.rs"]
mod remote;
#[path = "../rewind/rewind.rs"]
mod rewind;
#[path = "../rewind/runner.rs"]
mod runner;
#[path = "../scratchpad_retention.rs"]
mod scratchpad_retention;
#[path = "../tools/skills.rs"]
mod skills;
#[path = "../tools/mod.rs"]
mod tools;
