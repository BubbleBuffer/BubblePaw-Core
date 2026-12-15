use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::net::{UnixListener, UnixStream};

use super::Connection;

/// Socket file inside the data directory.
const SOCKET_FILE: &str = "host.sock";

pub(super) struct Listener {
    inner: UnixListener,
    path: PathBuf,
    uid: u32,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Listener {
    pub(super) async fn accept(&mut self) -> Result<Connection> {
        loop {
            let (stream, _) = self.inner.accept().await.context("accept client")?;
            match stream.peer_cred() {
                Ok(cred) if cred.uid() == self.uid => return Ok(Box::new(stream)),
                Ok(cred) => {
                    tracing::warn!(
                        peer_uid = cred.uid(),
                        "dropped control connection from another user"
                    );
                }
                Err(err) => {
                    tracing::warn!(%err, "dropped control connection without peer credentials");
                }
            }
        }
    }
}

/// Create the private socket in `data_dir` and return it with its endpoint path.
pub(super) fn bind(data_dir: &Path) -> Result<(Listener, String)> {
    let uid = effective_uid();
    prepare_dir(data_dir, uid)?;
    let path = data_dir.join(SOCKET_FILE);
    let endpoint = path
        .to_str()
        .with_context(|| format!("socket path {} is not UTF-8", path.display()))?
        .to_owned();
    clear_stale_socket(&path)?;
    let inner =
        UnixListener::bind(&path).with_context(|| format!("listen on {}", path.display()))?;
    // From here on the listener's drop removes the socket if setup fails.
    let listener = Listener {
        inner,
        path: path.clone(),
        uid,
    };
    fs::set_permissions(&path, Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", path.display()))?;
    Ok((listener, endpoint))
}

pub(super) async fn connect(endpoint: &str) -> io::Result<Connection> {
    let stream = UnixStream::connect(endpoint).await?;
    check_peer_uid(stream.peer_cred()?.uid(), effective_uid())?;
    Ok(Box::new(stream))
}

/// Absent socket (or a socket left by a host that died) is retried.
pub(super) fn is_retryable(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// Refuse a peer whose effective user is not the current user.
pub(super) fn check_peer_uid(peer: u32, expected: u32) -> io::Result<()> {
    if peer == expected {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("endpoint belongs to uid {peer}, not the current user ({expected})"),
    ))
}

pub(super) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Make `data_dir` a private directory owned by the current user. It is the
/// socket's parent, so this is what keeps other users away from the socket.
fn prepare_dir(data_dir: &Path, uid: u32) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("create data dir {}", data_dir.display()))?;
    // symlink_metadata does not follow links, so a symlinked data dir is refused.
    let meta = fs::symlink_metadata(data_dir)
        .with_context(|| format!("stat data dir {}", data_dir.display()))?;
    if !meta.is_dir() {
        bail!("data dir {} is not a plain directory", data_dir.display());
    }
    if meta.uid() != uid {
        bail!(
            "data dir {} belongs to uid {}, not the current user ({uid})",
            data_dir.display(),
            meta.uid()
        );
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(data_dir, Permissions::from_mode(0o700))
            .with_context(|| format!("restrict data dir {}", data_dir.display()))?;
    }
    Ok(())
}

/// Remove a socket file left by a host that exited without cleaning up. The
/// store lock makes this safe; anything else at that path is refused.
fn clear_stale_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(path).with_context(|| format!("remove stale socket {}", path.display()))
        }
        Ok(_) => bail!(
            "{} exists and is not a socket; refusing to replace it",
            path.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("stat {}", path.display())),
    }
}
