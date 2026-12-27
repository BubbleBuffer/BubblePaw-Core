//! A device that says it is a browser: what the host gives it, and what it is
//! told by a host that cannot read the word.
use super::*;
use bubblepaw_remote::device::DeviceKey;
use bubblepaw_remote::frame::FrameIo;
use bubblepaw_remote::pairing::{PairingCode, accept};
use bubblepaw_sdk::remote::PairingGrant;

#[tokio::test]
async fn the_host_gives_a_browser_less_and_never_more() -> Result<()> {
    let fixture = fixture().await?;
    let grant = |profile, browser| PairingGrant {
        browser,
        egress: true,
        ..PairingGrant::new(profile)
    };
    let cases = [
        // Ordinary rights in the offer are not a choice for a browser.
        (
            DeviceKind::Browser,
            PairingGrant {
                egress: true,
                ..PairingGrant::new(Profile::Full)
            },
            Profile::Read,
            false,
        ),
        // The person at the host chose more for a browser.
        (
            DeviceKind::Browser,
            grant(Profile::Full, Profile::Edit),
            Profile::Edit,
            false,
        ),
        // Saying "browser" never gives more than the offer.
        (
            DeviceKind::Browser,
            grant(Profile::Read, Profile::Full),
            Profile::Read,
            false,
        ),
        // Every other kind gets the offer, as before.
        (
            DeviceKind::Phone,
            grant(Profile::Full, Profile::Read),
            Profile::Full,
            true,
        ),
        (
            DeviceKind::Other,
            grant(Profile::Edit, Profile::Read),
            Profile::Edit,
            true,
        ),
    ];
    for (index, (kind, grant, profile, egress)) in cases.into_iter().enumerate() {
        let device = fixture.device_dir(&format!("device-{index}"));
        let mut offer = fixture.server.pair_with_grant(grant).await?;
        let options = RemotePair {
            device_kind: kind,
            ..fixture.pair_options(&device, offer.code().to_owned())
        };
        let (pending, request) = tokio::join!(remote::pair(options), offer.next());
        let (pending, request) = (pending?, request.expect("a pairing request"));
        assert_eq!((request.profile(), request.egress()), (profile, egress));
        let (paired, stored) = tokio::join!(pending.finish(), request.approve(None));
        let (paired, stored) = (paired?, stored?);
        assert_eq!(paired.profile, Some(profile), "case {index}");
        let listed = fixture.server.devices()?;
        let listed = listed.iter().find(|entry| entry.id == stored.id).unwrap();
        assert_eq!(
            (listed.kind, listed.profile, listed.egress),
            (kind, profile, egress),
            "case {index}"
        );

        // The host holds the device to it, whatever the device thinks.
        let client = Client::connect_remote(fixture.connect_options(&device)).await?;
        client.call("session.list", json!({})).await?;
        let opened = client.call("session.open", json!({"title": "new"})).await;
        match profile {
            Profile::Read => assert!(
                matches!(opened, Err(ClientError::Rpc { code: -32003, .. })),
                "case {index}: {opened:?}"
            ),
            _ => assert!(opened.is_ok(), "case {index}: {opened:?}"),
        }
        client.close().await?;
    }
    fixture.server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}

/// A host from before browsers could pair cannot read the introduction and
/// drops the session after the code is proved.
#[tokio::test]
async fn a_browser_learns_that_an_older_host_needs_an_update() -> Result<()> {
    let root = tempfile::tempdir()?;
    let key = DeviceKey::from_seed(&[23; 32]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = RemoteAddress::Direct(format!("ws://{}", listener.local_addr()?));
    for (kind, expected_browser) in [(DeviceKind::Browser, true), (DeviceKind::Phone, false)] {
        let mut code = PairingCode::generate()?;
        let options = RemotePair {
            address: address.clone(),
            host_id: key.id().to_string(),
            code: code.code().to_owned(),
            key_file: root.path().join("device.bpkey"),
            hosts: root.path().join("hosts.json"),
            device_name: "Page".into(),
            device_kind: kind,
            limits: Limits::default(),
        };
        let host = async {
            let (stream, _) = listener.accept().await?;
            let mut session =
                bubblepaw_remote::direct::accept(stream, Duration::from_secs(10)).await?;
            session.recv_frame().await?;
            drop(accept(session, &key, &mut code, "Old host").await?);
            anyhow::Ok(())
        };
        let (pending, host) = tokio::join!(remote::pair(options), host);
        host?;
        let refused = pending?.finish().await.unwrap_err();
        assert_eq!(
            refused == RemoteError::HostRefusedBrowser,
            expected_browser,
            "{refused:?}"
        );
        assert!(list_hosts(&root.path().join("hosts.json"))?.is_empty());
    }
    Ok(())
}
