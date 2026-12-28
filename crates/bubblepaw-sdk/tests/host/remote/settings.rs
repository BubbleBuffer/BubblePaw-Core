use super::*;
use std::path::Path;

#[tokio::test]
async fn remote_callers_trust_and_revoke_workspaces_in_process_and_attached() -> Result<()> {
    for attached in [false, true] {
        let mut fixture = fixture().await?;
        if attached {
            fixture.server.shutdown().await;
            let RemoteAddress::Relay(url) = &fixture.address else {
                unreachable!()
            };
            let data = fixture.root.path().join("data");
            let options = RemoteServeOptions::in_data_dir(
                &data,
                RemoteReach::Relay(url.clone()),
                "Test host".into(),
            );
            let mut server =
                RemoteServer::start(options, Some(remote::SessionBackend::Attach(data.clone())))?;
            server
                .open_control(&remote::RemotePaths::in_data_dir(&data).control)
                .await?;
            server.wait_online(Duration::from_secs(10)).await?;
            fixture.server = server;
        }
        let (connect, _) = fixture.pair("phone").await?;
        let client = Client::connect_remote(connect).await?;
        let workspace = fixture.root.path().join(format!("trusted-{attached}"));
        std::fs::create_dir(&workspace)?;
        let grant = client.trust_workspace(&workspace).await?;
        assert_eq!(Path::new(&grant.trusted.path), workspace.canonicalize()?);
        let listed = client.trusted_workspaces().await?;
        assert!(
            listed
                .workspaces
                .iter()
                .any(|record| record.path == grant.trusted.path),
            "{listed:?}"
        );
        assert!(client.revoke_workspace_trust(&workspace).await?.removed);
        let listed = client.trusted_workspaces().await?;
        assert!(
            listed
                .workspaces
                .iter()
                .all(|record| record.path != grant.trusted.path),
            "{listed:?}"
        );
        client.close().await?;
        fixture.server.shutdown().await;
        fixture.host.close().await?;
    }
    Ok(())
}
