use std::{sync::Arc, time::Duration};

use bubblepaw_remote::{
    Error, Result,
    device::{DeviceId, DeviceKey},
    frame::{ByteFrames, FrameIo, MAX_FRAME_LEN},
    store::{PairStore, PairedClient, PairedHost},
    trust::{DeviceListAuthorizer, PeerAuthorizer, PublicKey},
    tunnel::{self, Side, Tunnel},
};
use tokio::io::{DuplexStream, duplex};

type ByteTunnel = Tunnel<ByteFrames<DuplexStream>>;

fn entry(key: &DeviceKey) -> (DeviceId, PublicKey) {
    (key.id(), key.public_key())
}

async fn admit(
    alice: &DeviceKey,
    bob: &DeviceKey,
    alice_policy: &dyn PeerAuthorizer,
    bob_policy: &dyn PeerAuthorizer,
) -> (Result<ByteTunnel>, Result<ByteTunnel>) {
    let (left, right) = duplex(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            tunnel::connect(ByteFrames::new(left), alice, alice_policy),
            tunnel::accept(ByteFrames::new(right), bob, bob_policy),
        )
    })
    .await
    .expect("admission must complete on a single-byte carrier")
}

#[test]
fn device_list_authorizer_validates_clones_and_swaps_atomically() {
    let alice = DeviceKey::from_seed(&[31; 32]);
    let bob = DeviceKey::from_seed(&[32; 32]);
    let policy = DeviceListAuthorizer::new([entry(&alice)]).unwrap();
    let shared = policy.clone();
    assert!(
        policy
            .replace([entry(&alice), (bob.id(), alice.public_key())])
            .is_err()
    );
    assert!(policy.authorize(&alice.id(), &alice.public_key()));
    assert!(!policy.authorize(&bob.id(), &bob.public_key()));
    assert!(policy.replace([entry(&alice), entry(&alice)]).is_err());
    let invalid_public = [0; 32];
    assert!(
        policy
            .replace([(DeviceId::from_public_key(&invalid_public), invalid_public,)])
            .is_err()
    );
    assert!(policy.authorize(&alice.id(), &alice.public_key()));
    assert!(DeviceListAuthorizer::new([(bob.id(), alice.public_key())]).is_err());
    assert!(DeviceListAuthorizer::new([entry(&bob), entry(&bob)]).is_err());

    assert!(!shared.authorize(&alice.id(), &bob.public_key()));
    assert!(!shared.authorize(&bob.id(), &alice.public_key()));
    policy.replace([entry(&alice), entry(&bob)]).unwrap();
    assert!(shared.authorize(&alice.id(), &alice.public_key()));
    assert!(shared.authorize(&bob.id(), &bob.public_key()));
    shared.replace([]).unwrap();
    assert!(!policy.authorize(&alice.id(), &alice.public_key()));

    // Concurrent readers never observe an intermediate empty list during replacement.
    let key = DeviceKey::from_seed(&[35; 32]);
    let id = key.id();
    let public = key.public_key();
    let concurrent = Arc::new(DeviceListAuthorizer::new([entry(&key)]).unwrap());
    let writer = Arc::clone(&concurrent);
    let task = std::thread::spawn(move || {
        for _ in 0..64 {
            writer.replace([(id, public)]).unwrap();
        }
    });
    for _ in 0..1024 {
        assert!(concurrent.authorize(&id, &public));
    }
    task.join().unwrap();
}

#[tokio::test]
async fn json_stores_and_tunnels_authorize_exact_id_and_key_grants() {
    let directory = tempfile::tempdir().unwrap();
    let key = DeviceKey::from_seed(&[36; 32]);
    let other = DeviceKey::from_seed(&[37; 32]);
    let path = directory.path().join("clients.json");
    let mut clients = PairStore::<PairedClient>::open(&path).unwrap();
    clients
        .insert(PairedClient {
            public_key: key.public_key(),
            name: "Phone".into(),
            legacy_profile: None,
            paired_at: None,
            kind: bubblepaw_remote::store::DeviceKind::Other,
            last_seen: None,
            egress: false,
        })
        .unwrap();
    let mut loaded = PairStore::<PairedClient>::open(path).unwrap();
    assert!(loaded.authorize(&key.id(), &key.public_key()));
    assert!(!loaded.authorize(&key.id(), &other.public_key()));
    assert!(!loaded.authorize(&other.id(), &key.public_key()));
    assert!(loaded.revoke(&key.id()).unwrap());
    assert!(!loaded.authorize(&key.id(), &key.public_key()));

    let mut hosts = PairStore::<PairedHost>::open(directory.path().join("hosts.json")).unwrap();
    hosts
        .insert(PairedHost {
            id: key.id().to_string(),
            public_key: key.public_key(),
            name: "Host".into(),
            reach_address: "ws://example.test".into(),
            legacy_profile: None,
            paired_at: None,
            last_connected: None,
            egress: false,
        })
        .unwrap();
    assert!(hosts.authorize(&key.id(), &key.public_key()));
    assert!(!hosts.authorize(&key.id(), &other.public_key()));

    let alice = DeviceKey::from_seed(&[40; 32]);
    let bob = DeviceKey::from_seed(&[41; 32]);
    clients
        .insert(PairedClient {
            public_key: alice.public_key(),
            name: "Preconfigured".into(),
            legacy_profile: None,
            paired_at: None,
            kind: bubblepaw_remote::store::DeviceKind::Other,
            last_seen: None,
            egress: false,
        })
        .unwrap();
    let alice_trust = [bob.public_key()];
    let (left, right) = admit(&alice, &bob, &alice_trust, &clients).await;
    assert!(left.unwrap().authorization().is_some());
    assert!(right.unwrap().authorization().is_some());
}

#[tokio::test]
async fn tunnel_admission_uses_snapshot_grants_and_rejects_forged_identity() {
    let alice = DeviceKey::from_seed(&[38; 32]);
    let bob = DeviceKey::from_seed(&[39; 32]);
    let alice_policy = DeviceListAuthorizer::new([entry(&bob)]).unwrap();
    let bob_policy = DeviceListAuthorizer::new([entry(&alice)]).unwrap();
    let shared_bob_policy = bob_policy.clone();
    let (left, right) = admit(&alice, &bob, &alice_policy, &shared_bob_policy).await;
    let mut left = left.unwrap();
    let mut right = right.unwrap();
    let grant = right.authorization().unwrap();
    assert_eq!(grant.id, alice.id());
    assert_eq!(grant.public_key, alice.public_key());
    assert_eq!(left.authorization().unwrap().id, bob.id());
    assert_eq!(left.authorization().unwrap().public_key, bob.public_key());
    bob_policy.replace([]).unwrap();
    let (new_left, new_right) = admit(&alice, &bob, &alice_policy, &shared_bob_policy).await;
    assert!(matches!(new_left, Err(Error::UnpairedPeer)));
    assert!(matches!(new_right, Err(Error::UnpairedPeer)));
    assert!(right.authorization().is_some());
    let (sent, received) = tokio::join!(left.send(b"existing grant is a snapshot"), right.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), b"existing grant is a snapshot");

    // Forged identity payload during handshake is rejected before the authorizer runs.
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingPolicy(AtomicUsize);
    impl PeerAuthorizer for CountingPolicy {
        fn authorize(&self, _: &DeviceId, _: &PublicKey) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }
    }
    let forged = DeviceKey::from_seed(&[44; 32]);
    let policy = CountingPolicy(AtomicUsize::new(0));
    let (left_io, right_io) = duplex(1024);
    let malicious = async {
        let mut io = ByteFrames::new(left_io);
        let mut result = tunnel::exchange(&mut io, &alice, Side::Initiator, None)
            .await
            .unwrap();
        let mut buffer = vec![0; MAX_FRAME_LEN];
        let host_identity = io.recv_frame().await.unwrap();
        let length = result
            .transport
            .read_message(&host_identity, &mut buffer)
            .unwrap();
        assert_eq!(&buffer[..length], &bob.public_key());
        let length = result
            .transport
            .write_message(&forged.public_key(), &mut buffer)
            .unwrap();
        io.send_frame(&buffer[..length]).await.unwrap();
    };
    let (_, admitted) = tokio::join!(
        malicious,
        tunnel::accept(ByteFrames::new(right_io), &bob, &policy)
    );
    assert!(matches!(admitted, Err(Error::UnpairedPeer)));
    assert_eq!(policy.0.load(Ordering::SeqCst), 0);
}
