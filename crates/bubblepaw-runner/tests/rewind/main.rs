//! Integration tests of one area (rewind), one binary: each former test file is a module here.

#[path = "../support/fixture_binary.rs"]
mod fixture_binary;
#[cfg(windows)]
#[path = "../support/windows_command.rs"]
mod windows_command;

mod rewind;
mod rewind_control_state;
mod rewind_transport;
mod runner;
