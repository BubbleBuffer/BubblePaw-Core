//! Local control transport for a running host.
//!
//! The host that holds the store lock listens on one endpoint that only the
//! current user can reach: a Unix socket inside the data directory, or a named
//! pipe under Windows. It then publishes `host.json` (pid, endpoint and protocol
//! version), so clients that start while it is still coming up can find it.
//!
//! The caller holds the store lock for as long as a [`HostEndpoint`] lives. This
//! module neither elects a host nor touches the lock, and it opens no network
//! listener.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
#[cfg(test)]
mod tests;

/// Control protocol version this build speaks. `host.json` records the host's
/// version, and a client refuses a host that reports a different one.
// 2: invocation references; 3: `attach.session`; 4: its optional `profile` (older clients send it; ignored, older hosts serve `full`); 5: message `content` is a list of blocks; 8: `thinking_delta` events and thinking blocks; 9: messages carry `incomplete`.
pub const HOST_PROTOCOL_VERSION: u32 = 9;

/// Metadata file the host publishes in the data directory.
pub const HOST_METADATA_FILE: &str = "host.json";

/// Delay between connection attempts while a host is still publishing.
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// A bidirectional byte stream to a host or from a client. Split it with
/// `tokio::io::split`.
pub trait HostStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> HostStream for T {}

/// One attached client connection.
pub type Connection = Box<dyn HostStream>;

/// Contents of `host.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMetadata {
    pub pid: u32,
    pub endpoint: String,
    pub protocol_version: u32,
}

/// The listening side of the control transport.
///
/// Dropping it removes this host's `host.json` (only when that file still names
/// this host) and removes its endpoint.
pub struct HostEndpoint {
    data_dir: PathBuf,
    metadata: HostMetadata,
    listener: platform::Listener,
}

impl HostEndpoint {
    /// Listen for the current user only, then publish `host.json` in `data_dir`.
    ///
    /// The caller must already hold the store lock and keep the returned value
    /// alive for as long as clients should be able to attach.
    pub async fn bind(data_dir: &Path) -> Result<Self> {
        let data_dir = std::path::absolute(data_dir)
            .with_context(|| format!("resolve data dir {}", data_dir.display()))?;
        let (listener, endpoint) = platform::bind(&data_dir)?;
        let metadata = HostMetadata {
            pid: std::process::id(),
            endpoint,
            protocol_version: HOST_PROTOCOL_VERSION,
        };
        // If publishing fails, `listener` drops on the way out and removes its endpoint.
        publish_metadata(&data_dir, &metadata)?;
        Ok(Self {
            data_dir,
            metadata,
            listener,
        })
    }

    /// The metadata this host published.
    pub fn metadata(&self) -> &HostMetadata {
        &self.metadata
    }

    /// Wait for the next client that the current user may attach.
    pub async fn accept(&mut self) -> Result<Connection> {
        self.listener.accept().await
    }
}

impl Drop for HostEndpoint {
    fn drop(&mut self) {
        // Remove the metadata only while it still names this host.
        if matches!(read_host_metadata(&self.data_dir), Ok(Some(found)) if found == self.metadata) {
            let _ = fs::remove_file(self.data_dir.join(HOST_METADATA_FILE));
        }
    }
}

/// Read `host.json` from `data_dir`. Returns `Ok(None)` when no host has
/// published, and an error when the file exists but cannot be parsed.
pub fn read_host_metadata(data_dir: &Path) -> Result<Option<HostMetadata>> {
    let path = data_dir.join(HOST_METADATA_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {}", path.display()))
        .map(Some)
}

/// Connect to the host that publishes in `data_dir`.
///
/// Retries for up to `timeout` while `host.json` is absent or its endpoint is
/// not listening yet, which covers a host that is still starting. A host that
/// reports a different protocol version is refused at once.
pub async fn connect(data_dir: &Path, timeout: Duration) -> Result<Connection> {
    let deadline = Instant::now() + timeout;
    // The pid and error of the most recent attempt, for the timeout message.
    let mut last_seen: Option<(u32, String)> = None;
    loop {
        if let Some(meta) = read_host_metadata(data_dir)? {
            if meta.protocol_version != HOST_PROTOCOL_VERSION {
                bail!(
                    "host pid {} speaks protocol version {}, but this client speaks {}",
                    meta.pid,
                    meta.protocol_version,
                    HOST_PROTOCOL_VERSION
                );
            }
            match platform::connect(&meta.endpoint).await {
                Ok(conn) => return Ok(conn),
                Err(err) if platform::is_retryable(&err) => {
                    last_seen = Some((meta.pid, err.to_string()));
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("connect to host pid {} at {}", meta.pid, meta.endpoint)
                    });
                }
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(CONNECT_POLL_INTERVAL).await;
    }
    match last_seen {
        Some((pid, err)) => bail!(
            "host pid {pid} from host.json did not accept connections within {timeout:?} ({err}); \
             it may have exited without cleaning up"
        ),
        None => bail!(
            "no host.json appeared in {} within {timeout:?}",
            data_dir.display()
        ),
    }
}

/// Write `host.json` atomically: stage it beside the target, then rename over it.
fn publish_metadata(data_dir: &Path, metadata: &HostMetadata) -> Result<()> {
    let target = data_dir.join(HOST_METADATA_FILE);
    let staging = data_dir.join(format!("{HOST_METADATA_FILE}.{}.tmp", metadata.pid));
    let json = serde_json::to_vec_pretty(metadata)?;
    let written = write_then_rename(&staging, &target, &json);
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    written.with_context(|| format!("publish {}", target.display()))
}

fn write_then_rename(staging: &Path, target: &Path, json: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(staging);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staging)?;
    file.write_all(json)?;
    file.sync_all()?;
    drop(file);
    fs::rename(staging, target)
}
