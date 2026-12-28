//! What a browser has in place of the native pieces the remote client uses.
//!
//! On `wasm32` a client crate writes `extern crate bubblepaw_web as tokio;`
//! and keeps its code: [`spawn`], [`task`] and [`time`] have tokio's names and
//! run on the page's event loop; `sync`, `io` and the macros are tokio's own.
//! [`fs`] and [`clock`] do the same for `std::fs` and `std::time`, and
//! [`socket`] is the browser's WebSocket under tungstenite's message types.
//! On every other target this crate is empty.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]

pub mod fs;
pub mod socket;
pub mod task;

/// Clocks: `std::time::{Instant, SystemTime}` panic on this target.
pub mod clock {
    pub use wasmtimer::std::{Instant, SystemTime, UNIX_EPOCH};
}

/// Timers on `setTimeout`, with tokio's names.
pub mod time {
    pub use wasmtimer::std::Instant;
    pub use wasmtimer::tokio::*;
}

pub use task::spawn;
pub use tokio::{io, join, pin, select, sync};
