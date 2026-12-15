use std::time::Duration;

use bubblepaw_remote::{
    Error,
    device::{DeviceKey, noise_public_key},
    frame::{ByteFrames, FrameIo, MAX_FRAME_LEN, WebSocketFrames, websocket_config},
    tunnel::{self, MAX_CHUNK_PAYLOAD, MAX_MESSAGE_LEN, Side, Tunnel},
};
use tokio::{
    io::{AsyncWriteExt, DuplexStream, duplex},
    net::{TcpListener, TcpStream},
};

async fn paired_bytes() -> (
    Tunnel<ByteFrames<DuplexStream>>,
    Tunnel<ByteFrames<DuplexStream>>,
) {
    let alice = DeviceKey::generate().unwrap();
    let bob = DeviceKey::generate().unwrap();
    let (left, right) = duplex(1024);
    let alice_trust = [bob.public_key()];
    let bob_trust = [alice.public_key()];
    let (left, right) = tokio::join!(
        tunnel::connect(ByteFrames::new(left), &alice, &alice_trust),
        tunnel::accept(ByteFrames::new(right), &bob, &bob_trust),
    );
    let left = left.expect("paired initiator");
    let right = right.expect("paired responder");
    assert_eq!(
        left.peer_static(),
        &noise_public_key(&bob.public_key()).unwrap()
    );
    assert_eq!(
        right.peer_static(),
        &noise_public_key(&alice.public_key()).unwrap()
    );
    assert_eq!(left.handshake_hash(), right.handshake_hash());
    (left, right)
}

#[tokio::test]
async fn duplex_round_trip_enforces_message_limits_and_mutual_trust() {
    let (mut alice, mut bob) = paired_bytes().await;
    for length in [
        0,
        1,
        MAX_CHUNK_PAYLOAD,
        MAX_CHUNK_PAYLOAD + 1,
        200_000,
        MAX_MESSAGE_LEN,
    ] {
        let payload: Vec<_> = (0..length).map(|index| (index % 251) as u8).collect();
        let (sent, received) = tokio::join!(alice.send(&payload), bob.recv());
        sent.unwrap();
        assert_eq!(received.unwrap(), payload);
        if length != MAX_MESSAGE_LEN {
            let (sent, received) = tokio::join!(bob.send(b"response"), alice.recv());
            sent.unwrap();
            assert_eq!(received.unwrap(), b"response");
        }
    }
    assert!(matches!(
        alice.send(&vec![0; MAX_MESSAGE_LEN + 1]).await,
        Err(Error::OversizedFrame)
    ));
    let (sent, received) = tokio::join!(alice.send(b"still usable"), bob.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), b"still usable");

    for reject_initiator in [false, true] {
        let alice = DeviceKey::generate().unwrap();
        let bob = DeviceKey::generate().unwrap();
        let (left, right) = duplex(1024);
        let alice_trust = if reject_initiator {
            vec![]
        } else {
            vec![bob.public_key()]
        };
        let bob_trust = if reject_initiator {
            vec![alice.public_key()]
        } else {
            vec![]
        };
        let (left, right) = tokio::join!(
            tunnel::connect(ByteFrames::new(left), &alice, &alice_trust),
            tunnel::accept(ByteFrames::new(right), &bob, &bob_trust),
        );
        assert!(matches!(left, Err(Error::UnpairedPeer)));
        assert!(matches!(right, Err(Error::UnpairedPeer)));
    }
}

#[tokio::test]
async fn raw_psk_handshake_matches_or_rejects_codes_without_admission() {
    let alice = DeviceKey::generate().unwrap();
    let bob = DeviceKey::generate().unwrap();
    let (left, right) = duplex(1024);
    let mut left = ByteFrames::new(left);
    let mut right = ByteFrames::new(right);
    let psk = [7; 32];
    let (initiator, responder) = tokio::join!(
        tunnel::exchange(&mut left, &alice, Side::Initiator, Some(&psk)),
        tunnel::exchange(&mut right, &bob, Side::Responder, Some(&psk)),
    );
    let initiator = initiator.unwrap();
    let responder = responder.unwrap();
    assert_eq!(initiator.handshake_hash, responder.handshake_hash);
    let mut left = Tunnel::from_handshake(left, initiator);
    let mut right = Tunnel::from_handshake(right, responder);
    assert!(left.authorization().is_none());
    assert!(right.authorization().is_none());
    let (sent, received) = tokio::join!(left.send(b"pairing confirmed"), right.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), b"pairing confirmed");

    let (left, right) = duplex(1024);
    let mut left = ByteFrames::new(left);
    let mut right = ByteFrames::new(right);
    let (initiator, responder) = tokio::join!(
        tunnel::exchange(&mut left, &alice, Side::Initiator, Some(&[1; 32])),
        tunnel::exchange(&mut right, &bob, Side::Responder, Some(&[2; 32])),
    );
    // XXpsk3 initiators finish before the responder validates the final PSK.
    assert!(initiator.is_ok());
    assert!(matches!(responder, Err(Error::Noise(_))));
}

#[tokio::test]
async fn tunnel_rejects_oversized_tampered_replayed_invalid_and_poisoned_frames() {
    let (mut left, right) = duplex(32);
    left.write_u32((MAX_FRAME_LEN + 1) as u32).await.unwrap();
    let mut receiver = ByteFrames::new(right);
    assert!(matches!(
        receiver.recv_frame().await,
        Err(Error::OversizedFrame)
    ));
    let mut sender = ByteFrames::new(left);
    assert!(matches!(
        sender.send_frame(&vec![0; MAX_FRAME_LEN + 1]).await,
        Err(Error::OversizedFrame)
    ));

    let (_alice, mut bob) = paired_bytes().await;
    let result = tokio::time::timeout(Duration::from_millis(10), bob.recv()).await;
    assert!(result.is_err());
    assert!(matches!(bob.recv().await, Err(Error::Protocol(_))));
    assert!(matches!(
        bob.send(b"cannot reuse").await,
        Err(Error::Protocol(_))
    ));

    let alice = DeviceKey::generate().unwrap();
    let bob = DeviceKey::generate().unwrap();
    for mode in ["invalid_marker", "replay", "tamper"] {
        let (left, right) = duplex(1024);
        let mut left = ByteFrames::new(left);
        let mut right = ByteFrames::new(right);
        let (initiator, responder) = tokio::join!(
            tunnel::exchange(&mut left, &alice, Side::Initiator, None),
            tunnel::exchange(&mut right, &bob, Side::Responder, None),
        );
        let mut sender = initiator.unwrap().transport;
        let mut receiver = Tunnel::from_handshake(right, responder.unwrap());
        let mut ciphertext = vec![0; MAX_FRAME_LEN];
        match mode {
            "invalid_marker" => {
                let length = sender.write_message(&[2, 42], &mut ciphertext).unwrap();
                left.send_frame(&ciphertext[..length]).await.unwrap();
                assert!(matches!(receiver.recv().await, Err(Error::Protocol(_))));
            }
            "replay" => {
                let length = sender.write_message(&[0, 42], &mut ciphertext).unwrap();
                left.send_frame(&ciphertext[..length]).await.unwrap();
                assert_eq!(receiver.recv().await.unwrap(), [42]);
                left.send_frame(&ciphertext[..length]).await.unwrap();
                assert!(matches!(receiver.recv().await, Err(Error::Noise(_))));
            }
            _ => {
                let length = sender.write_message(&[0, 42], &mut ciphertext).unwrap();
                ciphertext[0] ^= 1;
                left.send_frame(&ciphertext[..length]).await.unwrap();
                assert!(matches!(receiver.recv().await, Err(Error::Noise(_))));
            }
        }
        assert!(matches!(receiver.recv().await, Err(Error::Protocol(_))));
    }

    // Assembled message exceeding MAX_MESSAGE_LEN is rejected cleanly.
    let (left, right) = duplex(1024);
    let mut left = ByteFrames::new(left);
    let mut right = ByteFrames::new(right);
    let (initiator, responder) = tokio::join!(
        tunnel::exchange(&mut left, &alice, Side::Initiator, None),
        tunnel::exchange(&mut right, &bob, Side::Responder, None),
    );
    let mut sender = initiator.unwrap().transport;
    let receiver = async move {
        Tunnel::from_handshake(right, responder.unwrap())
            .recv()
            .await
    };
    let malicious_sender = async move {
        let mut plaintext = vec![1; MAX_CHUNK_PAYLOAD + 1];
        plaintext[0] = 1;
        let mut ciphertext = vec![0; MAX_FRAME_LEN];
        for _ in 0..=(MAX_MESSAGE_LEN / MAX_CHUNK_PAYLOAD) {
            let length = sender.write_message(&plaintext, &mut ciphertext).unwrap();
            if left.send_frame(&ciphertext[..length]).await.is_err() {
                break;
            }
        }
    };
    let (_, received) = tokio::join!(malicious_sender, receiver);
    assert!(matches!(received, Err(Error::OversizedFrame)));
}

#[tokio::test]
async fn websocket_tunnel_round_trips_tcp_and_rejects_non_binary_frames() {
    use futures_util::SinkExt;
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Message, protocol::Role},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let alice = DeviceKey::generate().unwrap();
    let bob = DeviceKey::generate().unwrap();
    let payload = vec![93; 200_000];
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let socket = tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
            .await
            .unwrap();
        let mut tunnel = tunnel::accept(WebSocketFrames::new(socket), &bob, &[alice.public_key()])
            .await
            .unwrap();
        let received = tunnel.recv().await.unwrap();
        assert_eq!(received, payload);
        tunnel.send(&received).await.unwrap();
    };
    let client = async {
        let stream = TcpStream::connect(address).await.unwrap();
        let (socket, _) = tokio_tungstenite::client_async_with_config(
            format!("ws://{address}/tunnel"),
            stream,
            Some(websocket_config()),
        )
        .await
        .unwrap();
        let mut tunnel = tunnel::connect(WebSocketFrames::new(socket), &alice, &[bob.public_key()])
            .await
            .unwrap();
        tunnel.send(&payload).await.unwrap();
        assert_eq!(tunnel.recv().await.unwrap(), payload);
    };
    tokio::join!(server, client);

    let (left, right) = duplex(1024);
    let mut left =
        WebSocketStream::from_raw_socket(left, Role::Client, Some(websocket_config())).await;
    let right =
        WebSocketStream::from_raw_socket(right, Role::Server, Some(websocket_config())).await;
    left.send(Message::Text("plaintext is not a Noise frame".into()))
        .await
        .unwrap();
    assert!(matches!(
        WebSocketFrames::new(right).recv_frame().await,
        Err(Error::Protocol(_))
    ));
    let (_, right) = duplex(1024);
    let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
    assert!(matches!(
        WebSocketFrames::new(right).recv_frame().await,
        Err(Error::Protocol(_))
    ));
}
