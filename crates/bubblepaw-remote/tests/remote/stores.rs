use bubblepaw_remote::{
    device::DeviceKey,
    store::{DeviceKind, PairStore, PairedClient, PairedHost},
};

#[test]
fn stores_validate_revoke_clear_and_keep_atomic_and_kind_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clients.json");
    let mut store = PairStore::<PairedClient>::open(&path).unwrap();
    let key = DeviceKey::from_seed(&[7; 32]);
    let old_key = DeviceKey::from_seed(&[52; 32]);
    store
        .insert(PairedClient {
            public_key: key.public_key(),
            name: "Phone".into(),
            legacy_profile: None,
            paired_at: Some(10),
            kind: DeviceKind::Phone,
            last_seen: None,
            egress: false,
        })
        .unwrap();
    assert!(
        store
            .update(&key.id(), |client| client.last_seen = Some(99))
            .unwrap()
    );
    assert!(
        !store
            .update(&old_key.id(), |client| client.last_seen = Some(1))
            .unwrap(),
        "an unknown device is not added"
    );
    let reloaded = PairStore::<PairedClient>::open(&path).unwrap();
    let client = reloaded.get(&key.id()).unwrap();
    assert_eq!(client.kind, DeviceKind::Phone);
    assert_eq!(client.last_seen, Some(99));

    store
        .insert(PairedClient {
            public_key: key.public_key(),
            name: "Renamed".into(),
            legacy_profile: None,
            paired_at: None,
            kind: DeviceKind::Other,
            last_seen: None,
            egress: false,
        })
        .unwrap();
    assert_eq!(store.devices().count(), 1);
    let original = std::fs::read(&path).unwrap();
    assert!(
        store
            .insert(PairedClient {
                public_key: [0; 32],
                name: "bad key".into(),
                legacy_profile: None,
                paired_at: None,
                kind: DeviceKind::Other,
                last_seen: None,
                egress: false,
            })
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let mut reopened = PairStore::<PairedClient>::open(&path).unwrap();
    assert_eq!(reopened.get(&key.id()).unwrap().name, "Renamed");
    assert_eq!(reopened.public_keys(), [key.public_key()]);
    assert!(reopened.revoke(&key.id()).unwrap());
    assert_eq!(
        PairStore::<PairedClient>::open(&path)
            .unwrap()
            .devices()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no temporary files left behind"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Legacy file written before kinds/last_seen existed defaults to Other / None.
    let legacy = serde_json::json!({"version":1,"devices":{old_key.id().to_string(): {
        "public_key": old_key.public_key(), "name": "Old", "profile": "read"
    }}});
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let legacy = PairStore::<PairedClient>::open(&path).unwrap();
    let client = legacy.get(&old_key.id()).unwrap();
    assert_eq!(client.kind, DeviceKind::Other);
    assert_eq!(client.last_seen, None);
    assert!(client.legacy_profile.is_some());

    // Clear removes all entries cleanly.
    let clear_path = dir.path().join("clear.json");
    let mut clear_store = PairStore::<PairedClient>::open(&clear_path).unwrap();
    for seed in [61u8, 62] {
        clear_store
            .insert(PairedClient {
                public_key: DeviceKey::from_seed(&[seed; 32]).public_key(),
                name: "Device".into(),
                legacy_profile: None,
                paired_at: None,
                kind: DeviceKind::Other,
                last_seen: None,
                egress: false,
            })
            .unwrap();
    }
    assert_eq!(clear_store.clear().unwrap(), 2);
    assert_eq!(clear_store.clear().unwrap(), 0);
    assert_eq!(
        PairStore::<PairedClient>::open(&clear_path)
            .unwrap()
            .devices()
            .count(),
        0
    );
}

#[test]
fn store_rejects_corrupt_data_and_preserves_memory_on_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    std::fs::write(&path, b"{").unwrap();
    assert!(PairStore::<PairedHost>::open(&path).is_err());
    let key = DeviceKey::from_seed(&[8; 32]);
    let host = PairedHost {
        id: key.id().to_string(),
        public_key: key.public_key(),
        name: "Desktop".into(),
        reach_address: "ws://relay.test/".into(),
        legacy_profile: None,
        paired_at: None,
        last_connected: None,
        egress: false,
    };
    let value = serde_json::json!({"version":1,"devices":{"0000-0000-0000-0000":host}});
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(PairStore::<PairedHost>::open(&path).is_err());

    let blocked = dir.path().join("directory-in-the-way");
    let mut store = PairStore::<PairedClient>::open(&blocked).unwrap();
    std::fs::create_dir(&blocked).unwrap();
    let bad_write_key = DeviceKey::from_seed(&[9; 32]);
    assert!(
        store
            .insert(PairedClient {
                public_key: bad_write_key.public_key(),
                name: "Phone".into(),
                legacy_profile: None,
                paired_at: None,
                kind: DeviceKind::Other,
                last_seen: None,
                egress: false,
            })
            .is_err()
    );
    assert_eq!(store.devices().count(), 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
