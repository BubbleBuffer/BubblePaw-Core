//! Remote access through an in-process relay and through the host's own
//! WebSocket endpoint (`ws://127.0.0.1`, as a Cloudflare Tunnel would publish
//! it): pairing, a paired device using the host through
//! `Client::connect_remote` and revocation. The host is the CLI
//! host's own context on the scripted demo provider.
use anyhow::{Context, Result};
use bubblepaw_remote::relay::{Relay, RelayConfig};
use bubblepaw_sdk::remote::{
    self, DeviceKeyPaths, DeviceKind, HostPresence, Limits, PairedDevice, ProcessKind,
    RemoteAddress, RemoteConnect, RemoteError, RemotePair, RemoteReach, RemoteServeOptions,
    RemoteServer, SavedHost, list_hosts,
};
use bubblepaw_sdk::{Client, ClientError, ConfigOptions, HostConfig};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const CONFIG: &str = "\
[model]
provider='demo'
main='demo/first'
[providers.demo]
kind='scripted'
models=[{id='first'}]
[context]
auto_summarize=false
[agents]
auto_wake=false
";

struct Fixture {
    root: tempfile::TempDir,
    _relay: Option<Relay>,
    address: RemoteAddress,
    host: Client,
    server: RemoteServer,
}

async fn fixture() -> Result<Fixture> {
    let relay = Relay::bind("127.0.0.1:0".parse()?, RelayConfig::default()).await?;
    let url = format!("ws://{}", relay.local_addr());
    fixture_with(RemoteReach::Relay(url), Some(relay)).await
}

/// A host serving its own endpoint on a free loopback port.
async fn direct_fixture() -> Result<Fixture> {
    let reach = RemoteReach::Local {
        port: 0,
        address: None,
    };
    fixture_with(reach, None).await
}

async fn fixture_with(reach: RemoteReach, relay: Option<Relay>) -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("config.toml"), CONFIG)?;
    let config = HostConfig::load(ConfigOptions {
        workspace: Some(root.path().to_owned()),
        data_dir: Some(root.path().join("data")),
        config_file: Some(root.path().join("config.toml")),
        home: Some(root.path().join("home")),
        env: Some(Vec::new()),
        overrides: Vec::new(),
    })?;
    let host = Client::embedded_configured(config).await?;
    let options =
        RemoteServeOptions::in_data_dir(&root.path().join("data"), reach, "Test host".into());
    let server = host.serve_remote(options)?;
    server.wait_online(Duration::from_secs(10)).await?;
    let address = server.address().context("an online host has an address")?;
    Ok(Fixture {
        root,
        _relay: relay,
        address,
        host,
        server,
    })
}

impl Fixture {
    fn device_dir(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(name)
    }

    fn pair_options(&self, device: &Path, code: String) -> RemotePair {
        RemotePair {
            address: self.address.clone(),
            host_id: self.server.host_id(),
            code,
            key_file: device.join("device.bpkey"),
            hosts: device.join("hosts.json"),
            device_name: "Test phone".into(),
            device_kind: DeviceKind::Phone,
            limits: Limits::default(),
        }
    }

    fn connect_options(&self, device: &Path) -> RemoteConnect {
        RemoteConnect {
            address: self.address.clone(),
            host_id: self.server.host_id(),
            key_file: device.join("device.bpkey"),
            hosts: device.join("hosts.json"),
            limits: Limits::default(),
        }
    }

    /// Pair the device in `name`, as a person confirming the same check number
    /// on both sides would.
    async fn pair(&self, name: &str) -> Result<(RemoteConnect, PairedDevice)> {
        let device = self.device_dir(name);
        let mut offer = self.server.pair().await?;
        let payload = offer.qr_payload().clone();
        assert_eq!(payload.host, self.server.host_id());
        assert_eq!(payload.address(), self.address);
        let pairing = remote::pair(self.pair_options(&device, offer.code().to_owned()));
        let (pending, request) = tokio::join!(pairing, offer.next());
        let pending = pending?;
        let request = request.expect("a pairing request");
        assert_eq!(pending.comparison(), request.comparison());
        assert_eq!(pending.comparison().len(), 6);
        assert_eq!(pending.host_name(), "Test host");
        assert_eq!(request.device_name(), "Test phone");
        let (paired, stored) = tokio::join!(pending.finish(), request.approve(None));
        let paired = paired?;
        let stored = stored?;
        assert_eq!(paired.id, self.server.host_id());
        Ok((self.connect_options(&device), stored))
    }
}

/// A wrong code with the right shape, so the host checks it.
fn wrong(code: &str) -> String {
    let first = if code.starts_with('0') { '1' } else { '0' };
    format!("{first}{}", &code[1..])
}

#[path = "remote/provider_keys.rs"]
mod provider_keys;

#[tokio::test]
async fn paired_relay_and_direct_devices_run_turns_probe_and_record_metadata() -> Result<()> {
    lists_sessions_and_runs_a_turn(fixture().await?).await?;

    let direct = direct_fixture().await?;
    let RemoteAddress::Direct(url) = &direct.address else {
        panic!("a local endpoint has a direct address");
    };
    assert!(url.starts_with("ws://127.0.0.1:"), "{url}");
    assert!(direct.server.local_port().is_some());
    lists_sessions_and_runs_a_turn(direct).await
}

#[path = "remote/settings.rs"]
mod settings;

async fn lists_sessions_and_runs_a_turn(fixture: Fixture) -> Result<()> {
    let (connect, device) = fixture.pair("phone").await?;
    assert_eq!(device.kind, DeviceKind::Phone);
    assert_eq!(device.last_seen, None);
    assert!(device.paired_at.is_some());
    let hosts_file = connect.hosts.clone();
    let key_file = connect.key_file.clone();
    let host: SavedHost = list_hosts(&hosts_file)?.remove(0);
    assert_eq!(host.address, fixture.address);
    assert_eq!(host.id, fixture.server.host_id());
    assert_eq!(host.label, "Test host");
    assert!(host.paired_at.is_some());
    let wait = Duration::from_secs(2);
    assert_eq!(
        remote::probe_host(&host, &key_file, Limits::default(), wait).await?,
        HostPresence::Online
    );

    let client = Client::connect_remote(connect).await?;
    let mut notifications = client.subscribe();
    let session = client
        .call("session.open", json!({"title":"remote"}))
        .await
        .with_context(|| "session.open")?;
    let id = session["id"].as_str().unwrap().to_owned();
    client
        .call("run.start", json!({"session_id":id,"text":"Hello"}))
        .await
        .with_context(|| "run.start")?;
    let run = client
        .call("run.wait", json!({"session_id":id}))
        .await
        .with_context(|| "run.wait")?;
    assert_eq!(run["status"], "completed", "{run}");
    let event = tokio::time::timeout(Duration::from_secs(10), notifications.recv())
        .await?
        .expect("an event notification");
    assert_eq!(event["method"], "event", "{event}");
    let list = client.call("session.list", json!({})).await?;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|session| session["id"] == id),
        "{list}"
    );
    // The host sees the same session through its own client.
    let local = fixture.host.call("session.list", json!({})).await?;
    assert_eq!(local, list);

    let mut seen = fixture.server.devices()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].kind, DeviceKind::Phone);
    assert!(seen[0].last_seen.is_some(), "a connect records last_seen");
    seen[0].last_seen = None;
    assert_eq!(seen, vec![device]);
    let saved = list_hosts(&hosts_file)?;
    assert_eq!(saved.len(), 1);
    assert!(saved[0].last_connected.is_some());

    client.close().await?;
    fixture.server.shutdown().await;
    // A relay needs a moment to notice the host left, so poll.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let now = remote::probe_host(&host, &key_file, Limits::default(), wait).await?;
        if now == HostPresence::Offline {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still online");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(remote::forget_host(&hosts_file, &host.id)?);
    assert!(!remote::forget_host(&hosts_file, &host.id)?);
    assert!(list_hosts(&hosts_file)?.is_empty());
    fixture.host.close().await?;
    Ok(())
}

#[tokio::test]
async fn pairing_auth_and_live_revocation() -> Result<()> {
    let fixture = fixture().await?;
    let device = fixture.device_dir("tablet");
    let offer = fixture.server.pair().await?;
    let attempt = remote::pair(fixture.pair_options(&device, wrong(offer.code()))).await;
    assert_eq!(attempt.err(), Some(RemoteError::WrongCode));
    assert!(fixture.server.devices()?.is_empty());
    drop(offer);

    let (tablet_connect, paired_tablet) = fixture.pair("tablet").await?;
    assert_eq!(fixture.server.devices()?, vec![paired_tablet.clone()]);
    let (owner_connect, paired_owner) = fixture.pair("owner").await?;
    assert_eq!(fixture.server.devices()?.len(), 2);
    let tablet = Client::connect_remote(tablet_connect.clone()).await?;
    let owner = Client::connect_remote(owner_connect).await?;
    let set = json!({"key":"agents.wake_debounce_ms","value":77});
    tablet.call("session.list", json!({})).await?;
    tablet.call("config.set", set.clone()).await?;
    owner.call("config.set", set).await?;
    let value = owner
        .call("config.get", json!({"key":"agents.wake_debounce_ms"}))
        .await?;
    assert!(value.to_string().contains("77"), "{value}");
    owner
        .call(
            "config.set",
            json!({"key":"agents.wake_debounce_ms","value":null}),
        )
        .await?;

    assert!(fixture.server.revoke(&paired_tablet.id).await?);
    let left = fixture.server.devices()?;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, paired_owner.id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tablet.call("session.list", json!({})).await {
            Err(ClientError::Disconnected) => break,
            Ok(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            other => panic!("expected the revoked tunnel to close, got {other:?}"),
        }
    }
    match Client::connect_remote(tablet_connect).await {
        Err(RemoteError::Refused) => {}
        Err(other) => panic!("expected a refusal, got {other}"),
        Ok(_) => panic!("a revoked device connected"),
    }
    owner.close().await?;
    fixture.server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}

#[tokio::test]
async fn old_stored_read_device_loads_and_calls_a_method_that_needed_full() -> Result<()> {
    let fixture = direct_fixture().await?;
    let (connect, _) = fixture.pair("phone").await?;
    let clients = fixture.root.path().join("data/remote/clients.json");
    let mut document: serde_json::Value = serde_json::from_slice(&std::fs::read(&clients)?)?;
    for device in document["devices"]
        .as_object_mut()
        .context("stored devices")?
        .values_mut()
    {
        device["profile"] = json!("read");
    }
    std::fs::write(&clients, serde_json::to_vec(&document)?)?;
    let client = Client::connect_remote(connect).await?;
    let result = client
        .call(
            "config.set",
            json!({"key":"agents.wake_debounce_ms","value":77}),
        )
        .await?;
    assert_eq!(result["applied"], "live");
    client.close().await?;
    fixture.server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}

#[tokio::test]
async fn serve_lock_and_device_key_export_import_regenerate() -> Result<()> {
    let fixture = fixture().await?;
    let (connect, paired) = fixture.pair("phone").await?;
    let data = fixture.root.path().join("data");
    let paths = remote::RemotePaths::in_data_dir(&data);
    let key = DeviceKeyPaths::from(&paths);

    // Active serve status names the process, holds the lock and blocks key rotation.
    let status = remote::serve_status(&paths);
    assert!(status.shared);
    assert_eq!(status.pid, Some(std::process::id()));
    assert_eq!(status.process, Some(ProcessKind::Embedded));
    assert_eq!(status.host_id, Some(fixture.server.host_id()));
    let again = RemoteServeOptions::in_data_dir(
        &data,
        RemoteReach::Local {
            port: 0,
            address: None,
        },
        "Second".into(),
    );
    let error = fixture.host.serve_remote(again).err();
    assert!(error.is_some(), "a second serve must be refused");
    assert!(
        error
            .unwrap()
            .to_string()
            .contains("is serving this data directory")
    );
    assert!(remote::regenerate_device_key(&key).is_err());

    let before = remote::device_key_info(&key.key_file)?;
    assert_eq!(before.id, fixture.server.host_id());
    assert_eq!(before.fingerprint.len(), 64);
    let file = fixture.root.path().join("exported.bpkey");
    remote::export_device_key(&key.key_file, &file, "correct horse")?;
    assert!(remote::export_device_key(&key.key_file, &file, "correct horse").is_err());
    assert!(remote::export_device_key(&key.key_file, &file.with_extension("x"), "").is_err());
    fixture.server.shutdown().await;
    assert!(!remote::serve_status(&paths).shared);

    // Wrong passphrase changes nothing; right passphrase keeps ID and pairings.
    assert!(remote::import_device_key(&key, &file, Some("wrong")).is_err());
    assert!(remote::import_device_key(&key, &file, None).is_err());
    let same = remote::import_device_key(&key, &file, Some("correct horse"))?;
    assert_eq!(same.id, before.id);
    assert_eq!((same.cleared_devices, same.cleared_hosts), (0, 0));
    assert_eq!(remote::list_devices(&key.clients)?.len(), 1);

    // Regenerating changes the ID, clears pairings and rejects the old device.
    let change = remote::regenerate_device_key(&key)?;
    assert_eq!(change.old_id.as_deref(), Some(before.id.as_str()));
    assert_ne!(change.id, before.id);
    assert_eq!(change.cleared_devices, 1);
    assert!(remote::list_devices(&key.clients)?.is_empty());
    assert_eq!(remote::device_key_info(&key.key_file)?.id, change.id);

    let options = RemoteServeOptions::in_data_dir(
        &data,
        RemoteReach::Relay(match &fixture.address {
            RemoteAddress::Relay(url) => url.clone(),
            other => panic!("expected a relay address, got {other:?}"),
        }),
        "Test host".into(),
    );
    let server = fixture.host.serve_remote(options)?;
    server.wait_online(Duration::from_secs(10)).await?;
    assert_eq!(server.host_id(), change.id);
    assert_ne!(server.host_id(), paired.id);
    match Client::connect_remote(connect).await {
        Err(_) => {}
        Ok(_) => panic!("a device paired with the old key connected"),
    }
    server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}

#[tokio::test]
async fn egress_grant_is_separate_and_reachable() -> Result<()> {
    let fixture = fixture().await?;
    let device = fixture.device_dir("forwarder-user");
    let mut offer = fixture.server.pair_with_egress(true).await?;
    let pairing = remote::pair(fixture.pair_options(&device, offer.code().to_owned()));
    let (pending, request) = tokio::join!(pairing, offer.next());
    let (pending, request) = (pending?, request.expect("a pairing request"));
    let (paired, stored) = tokio::join!(pending.finish(), request.approve(None));
    let (paired, stored) = (paired?, stored?);
    assert!(stored.egress && paired.egress);
    let saved: Vec<SavedHost> = list_hosts(&device.join("hosts.json"))?;
    assert!(saved[0].egress);
    // The route a provider's `via` makes is buildable from the SDK.
    let paths = remote::RemotePaths::in_data_dir(&device);
    let route = remote::egress::EgressRoute::for_provider(
        &paths,
        &fixture.server.host_id(),
        "https://api.example.com/v1",
    )?;
    assert_eq!(route.declared, vec!["api.example.com".to_owned()]);
    assert!(remote::egress::check_host("127.0.0.1").is_err());
    // A device paired without the flag has no grant.
    let (_, plain) = fixture.pair("plain").await?;
    assert!(!plain.egress);
    fixture.server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}
