use bubblepaw_remote::{
    device::DeviceKey,
    frame::FrameIo,
    relay::{self, Limits, Relay, RelayConfig},
    tunnel,
};
use futures_util::{SinkExt, StreamExt};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;

fn key(seed: u8) -> DeviceKey {
    DeviceKey::from_seed(&[seed; 32])
}

async fn start(config: RelayConfig) -> Relay {
    Relay::bind("127.0.0.1:0".parse().unwrap(), config)
        .await
        .unwrap()
}

#[tokio::test]
async fn two_clients_exchange_independent_encrypted_messages_through_one_registration() {
    let observed = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let capture = observed.clone();
    let relay = start(RelayConfig {
        ciphertext_observer: Some(Arc::new(move |bytes| {
            capture.lock().unwrap().push(bytes.to_vec())
        })),
        ..Default::default()
    })
    .await;
    let url = format!("ws://{}", relay.local_addr());
    let host_key = key(1);
    let host_id = host_key.id();
    let limits = Limits::default();
    let mut host = relay::register(&url, &host_key, limits.clone())
        .await
        .unwrap();
    let first_marker = b"PRIVATE CLIENT ONE MESSAGE";
    let second_marker = b"PRIVATE CLIENT TWO MESSAGE";
    let first = first_marker.repeat(6000);
    let second = second_marker.repeat(11);
    let clients = async {
        let one = async {
            let client_key = key(2);
            let io = relay::connect(&url, &client_key, &host_id, limits.clone())
                .await
                .unwrap();
            let mut encrypted = tunnel::connect(io, &client_key, &[host_key.public_key()])
                .await
                .unwrap();
            encrypted.send(&first).await.unwrap();
            assert_eq!(encrypted.recv().await.unwrap(), first);
        };
        let two = async {
            let client_key = key(3);
            let io = relay::connect(&url, &client_key, &host_id, limits.clone())
                .await
                .unwrap();
            let mut encrypted = tunnel::connect(io, &client_key, &[host_key.public_key()])
                .await
                .unwrap();
            encrypted.send(&second).await.unwrap();
            assert_eq!(encrypted.recv().await.unwrap(), second);
        };
        tokio::join!(one, two);
    };
    let server = async {
        let first = host.accept().await.unwrap();
        let second = host.accept().await.unwrap();
        assert_ne!(first.session_id(), second.session_id());
        let echo = |io| async {
            let trusted = [key(2).public_key(), key(3).public_key()];
            let mut encrypted = tunnel::accept(io, &host_key, &trusted).await.unwrap();
            let bytes = encrypted.recv().await.unwrap();
            encrypted.send(&bytes).await.unwrap();
            // Keep the transport alive until its queued response has reached the client.
            encrypted
        };
        tokio::join!(echo(first), echo(second))
    };
    let (_, transports) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(clients, server)
    })
    .await
    .unwrap();
    drop(transports);
    {
        let captured = observed.lock().unwrap();
        assert!(captured.len() >= 16);
        for bytes in captured.iter() {
            assert!(
                !bytes
                    .windows(first_marker.len())
                    .any(|window| window == first_marker)
            );
            assert!(
                !bytes
                    .windows(second_marker.len())
                    .any(|window| window == second_marker)
            );
        }
    }
    drop(host);
    relay.shutdown().await;
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn socket(url: &str) -> (Socket, Vec<u8>) {
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let challenge = socket.next().await.unwrap().unwrap().into_data().to_vec();
    assert_eq!(challenge[0], 1);
    (socket, challenge[1..].to_vec())
}

async fn auth(socket: &mut Socket, challenge: &[u8], key: &DeviceKey, role: u8, target: &str) {
    let mut signed = b"bubblepaw-relay-v1\0".to_vec();
    signed.extend_from_slice(challenge);
    signed.push(role);
    signed.extend_from_slice(target.as_bytes());
    let mut frame = vec![role];
    frame.extend_from_slice(&key.public_key());
    frame.extend_from_slice(&key.sign(&signed));
    frame.extend_from_slice(target.as_bytes());
    socket.send(Message::Binary(frame.into())).await.unwrap();
}

async fn opcode(socket: &mut Socket) -> u8 {
    let frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    frame.into_data()[0]
}

#[tokio::test]
async fn relay_enforces_pending_per_ip_caps_and_rejects_replayed_challenges() {
    let limits = Limits {
        pending_per_host: 1,
        connections_per_ip: 2,
        ..Default::default()
    };
    let relay = start(RelayConfig {
        limits,
        ..Default::default()
    })
    .await;
    let url = format!("ws://{}", relay.local_addr());
    let host_key = key(4);
    let target = host_key.id().to_string();
    let (mut host, challenge) = socket(&url).await;
    auth(&mut host, &challenge, &host_key, 2, "").await;
    assert_eq!(opcode(&mut host).await, 4);
    let (mut first, challenge) = socket(&url).await;
    auth(&mut first, &challenge, &key(5), 3, &target).await;
    assert_eq!(opcode(&mut host).await, 5);
    // Per-IP cap is 2 (host + first are connected), so a 3rd connection fails before WS upgrade.
    assert!(tokio_tungstenite::connect_async(&url).await.is_err());

    // After first disconnects, the per-IP and pending slots both clear; bump per-IP check too.
    first.close(None).await.unwrap();
    assert_eq!(opcode(&mut host).await, 8);
    let (mut next, challenge) = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok((mut s, _)) = tokio_tungstenite::connect_async(&url).await {
                let c = s.next().await.unwrap().unwrap().into_data().to_vec();
                assert_eq!(c[0], 1);
                break (s, c[1..].to_vec());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Replaying a stale challenge from another connection is rejected.
    {
        // Test challenge replay on a fresh relay so we don't hit the 2-per-IP cap.
        let replay_relay = start(RelayConfig::default()).await;
        let rurl = format!("ws://{}", replay_relay.local_addr());
        let (_first_conn, old_challenge) = socket(&rurl).await;
        let (mut second_conn, fresh_challenge) = socket(&rurl).await;
        assert_ne!(old_challenge, fresh_challenge);
        auth(&mut second_conn, &old_challenge, &key(8), 2, "").await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), second_conn.next())
                .await
                .unwrap()
                .is_none_or(|result| result.is_err() || matches!(result, Ok(Message::Close(_))))
        );
        replay_relay.shutdown().await;
    }

    auth(&mut next, &challenge, &key(7), 3, &target).await;
    assert_eq!(opcode(&mut host).await, 5);
    // Test pending limit directly when connections_per_ip is permissive.
    relay.shutdown().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), next.next())
            .await
            .unwrap()
            .is_none_or(|result| result.is_err() || matches!(result, Ok(Message::Close(_))))
    );

    // Explicit pending_per_host = 1 rejection check.
    let pending_relay = start(RelayConfig {
        limits: Limits {
            pending_per_host: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let purl = format!("ws://{}", pending_relay.local_addr());
    let (mut phost, ch) = socket(&purl).await;
    auth(&mut phost, &ch, &key(14), 2, "").await;
    assert_eq!(opcode(&mut phost).await, 4);
    let (mut pfirst, ch) = socket(&purl).await;
    auth(&mut pfirst, &ch, &key(15), 3, &key(14).id().to_string()).await;
    assert_eq!(opcode(&mut phost).await, 5);
    let (mut rejected, ch) = socket(&purl).await;
    auth(&mut rejected, &ch, &key(16), 3, &key(14).id().to_string()).await;
    assert_eq!(opcode(&mut rejected).await, 10);
    pfirst.close(None).await.unwrap();
    assert_eq!(opcode(&mut phost).await, 8);
    pending_relay.shutdown().await;
}

#[tokio::test]
async fn stale_data_after_client_disconnect_preserves_another_live_tunnel() {
    let relay = start(RelayConfig::default()).await;
    let url = format!("ws://{}", relay.local_addr());
    let host_key = key(31);
    let departed_key = key(32);
    let live_key = key(33);
    let target = host_key.id();
    let mut host = relay::register(&url, &host_key, Limits::default())
        .await
        .unwrap();
    let (departed_host, departed_client) = tokio::join!(
        host.accept(),
        relay::connect(&url, &departed_key, &target, Limits::default())
    );
    let mut departed_host = departed_host.unwrap();
    let departed_client = departed_client.unwrap();
    let (live_host, live_client) = tokio::join!(
        host.accept(),
        relay::connect(&url, &live_key, &target, Limits::default())
    );
    let host_trusted = [live_key.public_key()];
    let client_trusted = [host_key.public_key()];
    let (live_host, live_client) = tokio::join!(
        tunnel::accept(live_host.unwrap(), &host_key, &host_trusted),
        tunnel::connect(live_client.unwrap(), &live_key, &client_trusted)
    );
    let mut live_host = live_host.unwrap();
    let mut live_client = live_client.unwrap();
    drop(departed_client);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), departed_host.recv_frame())
            .await
            .unwrap()
            .is_err()
    );
    departed_host
        .send_frame(b"stale encrypted record")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        let client = async {
            live_client.send(b"still connected").await.unwrap();
            assert_eq!(live_client.recv().await.unwrap(), b"still connected");
        };
        let server = async {
            let message = live_host.recv().await.unwrap();
            live_host.send(&message).await.unwrap();
        };
        tokio::join!(client, server);
    })
    .await
    .unwrap();
    drop(live_host);
    drop(live_client);
    drop(departed_host);
    drop(host);
    relay.shutdown().await;
}

#[tokio::test]
async fn idle_and_oversized_frames_and_connections_are_rejected() {
    let limits = Limits {
        idle_timeout: Duration::from_millis(150),
        ..Default::default()
    };
    let relay = start(RelayConfig {
        limits: limits.clone(),
        ..Default::default()
    })
    .await;
    let url = format!("ws://{}", relay.local_addr());
    let (mut idle, _) = socket(&url).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), idle.next())
            .await
            .unwrap()
            .is_none_or(|result| result.is_err() || matches!(result, Ok(Message::Close(_))))
    );
    let (mut oversized, challenge) = socket(&url).await;
    auth(&mut oversized, &challenge, &key(9), 2, "").await;
    assert_eq!(opcode(&mut oversized).await, 4);
    let mut frame = vec![7];
    frame.extend_from_slice(&1_u64.to_be_bytes());
    frame.resize(9 + limits.max_frame_bytes + 1, 42);
    oversized.send(Message::Binary(frame.into())).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), oversized.next())
            .await
            .unwrap()
            .is_none_or(|result| result.is_err() || matches!(result, Ok(Message::Close(_))))
    );
    relay.shutdown().await;

    let session_relay = start(RelayConfig::default()).await;
    let surl = format!("ws://{}", session_relay.local_addr());
    let host_key = key(10);
    let mut host = relay::register(&surl, &host_key, Limits::default())
        .await
        .unwrap();
    let client_key = key(11);
    let host_id = host_key.id();
    let (accepted, connected) = tokio::join!(
        host.accept(),
        relay::connect(&surl, &client_key, &host_id, Limits::default())
    );
    let mut accepted = accepted.unwrap();
    let connected = connected.unwrap();
    assert!(matches!(
        accepted.send_frame(&vec![0; 65_536]).await,
        Err(bubblepaw_remote::Error::OversizedFrame)
    ));
    drop(connected);
    drop(accepted);
    drop(host);
    session_relay.shutdown().await;
}

#[tokio::test]
async fn a_presence_probe_reports_online_and_offline_without_a_session() {
    let relay = start(RelayConfig::default()).await;
    let url = format!("ws://{}", relay.local_addr());
    let host_key = key(41);
    let asker = key(42);
    let limits = Limits::default();
    assert!(
        !relay::probe(&url, &asker, &host_key.id(), limits.clone())
            .await
            .unwrap(),
        "nothing registered yet"
    );
    let mut host = relay::register(&url, &host_key, limits.clone())
        .await
        .unwrap();
    assert!(
        relay::probe(&url, &asker, &host_key.id(), limits.clone())
            .await
            .unwrap()
    );
    assert!(
        !relay::probe(&url, &asker, &key(43).id(), limits.clone())
            .await
            .unwrap(),
        "another ID is offline"
    );
    // The probe opened no session on the host.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), host.accept())
            .await
            .is_err()
    );
    drop(host);
    let mut online = true;
    for _ in 0..50 {
        online = relay::probe(&url, &asker, &host_key.id(), limits.clone())
            .await
            .unwrap();
        if !online {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!online, "a dropped registration goes offline");
}
