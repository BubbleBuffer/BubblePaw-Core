//! Encrypted transport primitives for hosts and paired devices.
#![forbid(unsafe_code)]

// In a browser: the same names on the page's event loop.
#[cfg(target_arch = "wasm32")]
extern crate bubblepaw_web as tokio;

pub mod device;
pub mod direct;
pub mod frame;
pub mod pairing;
pub mod relay;
mod socket;
pub mod store;
pub mod trust;
pub mod tunnel;

pub use error::{Error, Result};
mod error;
