use std::fs;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// An endpoint that nothing listens on, in the form this platform uses.
fn missing_endpoint(dir: &Path) -> String {
    if cfg!(windows) {
        r"\\.\pipe\bubblepaw-test-missing".to_owned()
    } else {
        dir.join("missing.sock").to_str().unwrap().to_owned()
    }
}

fn write_metadata(dir: &Path, metadata: &HostMetadata) {
    fs::write(
        dir.join(HOST_METADATA_FILE),
        serde_json::to_vec(metadata).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn bind_publishes_metadata_and_connect_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = HostEndpoint::bind(dir.path()).await.unwrap();
    let published = read_host_metadata(dir.path()).unwrap().unwrap();
    assert_eq!(published, *host.metadata());
    assert_eq!(published.pid, std::process::id());
    assert_eq!(published.protocol_version, HOST_PROTOCOL_VERSION);

    let server = tokio::spawn(async move {
        let conn = host.accept().await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(conn);
        let mut buf = [0u8; 5];
        reader.read_exact(&mut buf).await.unwrap();
        writer.write_all(&buf).await.unwrap();
        writer.flush().await.unwrap();
        host
    });

    let client = connect(dir.path(), Duration::from_secs(5)).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(client);
    writer.write_all(b"hello").await.unwrap();
    let mut reply = [0u8; 5];
    reader.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"hello");

    let host = server.await.unwrap();
    #[cfg(unix)]
    let socket = dir.path().join("host.sock");
    assert!(read_host_metadata(dir.path()).unwrap().is_some());
    drop(host);
    assert!(read_host_metadata(dir.path()).unwrap().is_none());
    #[cfg(unix)]
    assert!(!socket.exists(), "drop must remove the socket file");
}

#[tokio::test]
async fn cancelling_accept_preserves_the_pending_listener() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = HostEndpoint::bind(dir.path()).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), host.accept())
            .await
            .is_err()
    );
    let mut client = connect(dir.path(), Duration::from_secs(5)).await.unwrap();
    client.write_all(b"ok").await.unwrap();
    let mut server = tokio::time::timeout(Duration::from_secs(5), host.accept())
        .await
        .unwrap()
        .unwrap();
    let mut received = [0; 2];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"ok");
}

#[tokio::test]
async fn connect_waits_for_a_host_that_is_still_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = std::pin::pin!(connect(dir.path(), Duration::from_secs(5)));
    // Poll once: the first attempt finds no host and the client retries.
    assert!(futures_util::poll!(&mut client).is_pending());
    let host = HostEndpoint::bind(dir.path()).await.unwrap();
    client.await.unwrap();
    drop(host);
}

#[tokio::test]
async fn connect_without_metadata_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let err = connect(dir.path(), Duration::from_millis(100))
        .await
        .err()
        .expect("no host is running");
    assert!(err.to_string().contains("no host.json"), "{err}");
}

#[tokio::test]
async fn stale_metadata_error_names_the_pid() {
    let dir = tempfile::tempdir().unwrap();
    write_metadata(
        dir.path(),
        &HostMetadata {
            pid: 424242,
            endpoint: missing_endpoint(dir.path()),
            protocol_version: HOST_PROTOCOL_VERSION,
        },
    );
    let err = connect(dir.path(), Duration::from_millis(100))
        .await
        .err()
        .expect("the endpoint is gone");
    assert!(err.to_string().contains("pid 424242"), "{err}");
}

#[tokio::test]
async fn protocol_version_mismatch_names_the_pid() {
    let dir = tempfile::tempdir().unwrap();
    write_metadata(
        dir.path(),
        &HostMetadata {
            pid: 515151,
            endpoint: missing_endpoint(dir.path()),
            protocol_version: HOST_PROTOCOL_VERSION + 98,
        },
    );
    let err = connect(dir.path(), Duration::from_secs(5))
        .await
        .err()
        .expect("version differs");
    let text = err.to_string();
    assert!(text.contains("pid 515151"), "{text}");
    assert!(
        text.contains(&(HOST_PROTOCOL_VERSION + 98).to_string()),
        "{text}"
    );
}

#[tokio::test]
async fn corrupt_metadata_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(HOST_METADATA_FILE), b"{ not json").unwrap();
    assert!(read_host_metadata(dir.path()).is_err());
    let err = connect(dir.path(), Duration::from_millis(100))
        .await
        .err()
        .expect("metadata cannot be parsed");
    assert!(err.to_string().contains("host.json"), "{err}");
}

#[tokio::test]
async fn drop_keeps_metadata_that_names_another_host() {
    let dir = tempfile::tempdir().unwrap();
    let host = HostEndpoint::bind(dir.path()).await.unwrap();
    let other = HostMetadata {
        pid: 777,
        endpoint: missing_endpoint(dir.path()),
        protocol_version: HOST_PROTOCOL_VERSION,
    };
    write_metadata(dir.path(), &other);
    drop(host);
    assert_eq!(read_host_metadata(dir.path()).unwrap(), Some(other));
}

#[cfg(unix)]
#[tokio::test]
async fn socket_and_directory_are_user_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();

    let host = HostEndpoint::bind(&data).await.unwrap();
    let dir_mode = fs::metadata(&data).unwrap().permissions().mode() & 0o777;
    let socket_mode = fs::metadata(data.join("host.sock"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(socket_mode, 0o600);
    drop(host);
}

#[cfg(unix)]
#[tokio::test]
async fn stale_socket_is_replaced_but_a_regular_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("host.sock");
    // Dropping a std listener leaves its socket file behind, like a crashed host.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let host = HostEndpoint::bind(dir.path()).await.unwrap();
    drop(host);
    assert!(!socket.exists());

    fs::write(&socket, b"not a socket").unwrap();
    let err = HostEndpoint::bind(dir.path())
        .await
        .err()
        .expect("regular file must not be replaced");
    assert!(err.to_string().contains("not a socket"), "{err}");
    assert_eq!(fs::read(&socket).unwrap(), b"not a socket");
}

#[cfg(unix)]
#[tokio::test]
async fn failed_publish_removes_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    // A directory where host.json belongs makes the final rename fail.
    fs::create_dir(dir.path().join(HOST_METADATA_FILE)).unwrap();
    assert!(HostEndpoint::bind(dir.path()).await.is_err());
    assert!(!dir.path().join("host.sock").exists());
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        leftovers,
        vec![std::ffi::OsString::from(HOST_METADATA_FILE)]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn overlong_socket_path_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let mut long = dir.path().to_path_buf();
    for _ in 0..4 {
        long.push("a".repeat(40));
    }
    fs::create_dir_all(&long).unwrap();
    assert!(HostEndpoint::bind(&long).await.is_err());
}

#[cfg(unix)]
#[test]
fn peer_from_another_uid_is_refused() {
    let uid = platform::effective_uid();
    assert!(platform::check_peer_uid(uid, uid).is_ok());
    let err = platform::check_peer_uid(uid.wrapping_add(1), uid).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
}
