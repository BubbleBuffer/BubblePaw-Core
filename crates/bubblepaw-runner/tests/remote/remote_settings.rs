//! Local-only executable selection and process-free remote inspection.
#[allow(unused_imports)]
use super::fake;

use bubblepaw_core::CancellationToken;
use bubblepaw_runner::{
    host_api::{self, Profile},
    host_attach,
    host_config::{ConfigOptions, HostConfig},
    host_lifetime::HostLifetime,
    host_transport::HostEndpoint,
    remote::{
        self, DeviceKind, Limits, RemoteConnect, RemotePair, RemoteReach, RemoteServeOptions,
        RemoteServer, SessionBackend,
    },
    session_host::host_context::HostContext,
};
use serde_json::json;
use std::path::Path;

fn load_config(root: &Path, config_file: &Path) -> anyhow::Result<HostConfig> {
    Ok(HostConfig::load(ConfigOptions {
        workspace: Some(root.to_owned()),
        data_dir: Some(root.join("data")),
        config_file: Some(config_file.to_owned()),
        home: None,
        env: Some(Vec::new()),
        overrides: Vec::new(),
    })?)
}

async fn start_host(root: &Path, config_path: &Path, extra: &str) -> anyhow::Result<HostContext> {
    std::fs::write(
        config_path,
        format!(
            "[model]\nprovider='demo'\nmain='demo/first'\n[providers.demo]\nkind='scripted'\n\
             models=[{{id='first'}}]\n[context]\nauto_summarize=false\n[agents]\nauto_wake=false\n\
             {extra}"
        ),
    )?;
    let config = load_config(root, config_path)?;
    let store = config.open_store()?;
    HostContext::start(config.into_request(), store, HostLifetime::default(), None).await
}

#[tokio::test]
async fn a_validated_choice_is_persisted_without_copying_and_can_be_cleared() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let config_path = root.path().join("config.toml");
    let host = start_host(root.path(), &config_path, "").await?;
    let fake = fake::install(&root.path().join("selected-bin"), &[], None);
    let sidecar = fake.program.with_file_name("fake-cloudflared.json");
    std::fs::write(&sidecar, json!({"version":"2026.9.0"}).to_string())?;
    let before = std::fs::read(&config_path)?;
    assert!(
        host_api::dispatch(
            host.ctx(),
            Profile::Full,
            "remote.cloudflared.set",
            json!({"path":root.path().join("missing")})
        )
        .await
        .is_err()
    );
    assert_eq!(std::fs::read(&config_path)?, before);
    let chosen = host_api::dispatch(
        host.ctx(),
        Profile::Full,
        "remote.cloudflared.set",
        json!({"path":fake.program}),
    )
    .await?;
    assert_eq!(chosen["info"]["chosen"], true);
    assert_eq!(chosen["info"]["managed"], false);
    assert!(!root.path().join("data/remote/cloudflare/bin").exists());
    let saved = load_config(root.path(), &config_path)?;
    assert_eq!(
        std::path::Path::new(saved.settings().remote.cloudflared.as_deref().unwrap())
            .canonicalize()?,
        fake.program.canonicalize()?
    );
    let info = host_api::dispatch(
        host.ctx(),
        Profile::Read,
        "remote.cloudflared.info",
        json!({}),
    )
    .await?;
    assert_eq!(info["info"]["chosen"], true);
    host_api::dispatch(
        host.ctx(),
        Profile::Full,
        "remote.cloudflared.set",
        json!({"path":null}),
    )
    .await?;
    assert!(!std::fs::read_to_string(config_path)?.contains("cloudflared"));
    assert!(fake.program.exists());
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn remote_info_is_process_free_for_read_and_full_direct_and_attached_callers()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let fake = fake::install(&root.path().join("bin"), &[], None);
    let log = root.path().join("versions.log");
    let sidecar = fake.program.with_file_name("fake-cloudflared.json");
    let mut script: serde_json::Value = serde_json::from_slice(&std::fs::read(&sidecar)?)?;
    script["version_log"] = json!(log);
    std::fs::write(sidecar, script.to_string())?;
    let extra = format!(
        "[remote]\ncloudflared={}\n",
        serde_json::to_string(&fake.program)?
    );
    let host = start_host(root.path(), &root.path().join("config.toml"), &extra).await?;
    let data = root.path().join("data");
    let endpoint = HostEndpoint::bind(&data).await?;
    let stop = CancellationToken::new();
    let serving = tokio::spawn(host_attach::serve_embedded(
        endpoint,
        host.ctx().store.clone(),
        HostLifetime::default(),
        host.ctx().clone(),
        stop.clone(),
    ));
    for (attached, profile) in [(false, Profile::Read), (true, Profile::Full)] {
        let backend = if attached {
            SessionBackend::Attach(data.clone())
        } else {
            SessionBackend::Context(Box::new(host.ctx().clone()))
        };
        let options = RemoteServeOptions::in_data_dir(
            &data,
            RemoteReach::Local {
                port: 0,
                address: None,
            },
            "Inspection host".into(),
        );
        let server = RemoteServer::start(options, Some(backend))?;
        let device = root.path().join(format!("{attached}-{profile:?}"));
        let mut offer = server.pair(profile).await?;
        let address = server.address().unwrap();
        let pairing = remote::pair(RemotePair {
            address: address.clone(),
            host_id: server.host_id(),
            code: offer.code().into(),
            key_file: device.join("device.bpkey"),
            hosts: device.join("hosts.json"),
            device_name: "Inspector".into(),
            device_kind: DeviceKind::Other,
            limits: Limits::default(),
        });
        let (pending, request) = tokio::join!(pairing, offer.next());
        let (paired, approved) = tokio::join!(pending?.finish(), request.unwrap().approve(None));
        paired?;
        approved?;
        let client = remote::connect(RemoteConnect {
            address,
            host_id: server.host_id(),
            key_file: device.join("device.bpkey"),
            hosts: device.join("hosts.json"),
            limits: Limits::default(),
        })
        .await?;
        let result = client.call("remote.cloudflared.info", json!({})).await?;
        assert_eq!(result["checked"], false);
        assert!(result["info"].is_null());
        assert!(
            !log.exists(),
            "remote {profile:?}, attached={attached} launched a check"
        );
        client.close().await;
        server.shutdown().await;
    }
    let checked = host_api::dispatch(
        host.ctx(),
        Profile::Read,
        "remote.cloudflared.info",
        json!({}),
    )
    .await?;
    assert_eq!(checked["checked"], true);
    let mut remote_ctx = host.ctx().clone();
    remote_ctx.remote_caller = true;
    assert_eq!(
        host_api::dispatch(
            &remote_ctx,
            Profile::Read,
            "remote.cloudflared.info",
            json!({})
        )
        .await?["checked"],
        true
    );
    fake::invalidate(&fake.program);
    assert_eq!(
        host_api::dispatch(
            &remote_ctx,
            Profile::Full,
            "remote.cloudflared.info",
            json!({})
        )
        .await?["checked"],
        false
    );
    assert_eq!(std::fs::read_to_string(log)?.lines().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&fake.program)?.permissions();
        permissions.set_mode(permissions.mode() & !0o111);
        std::fs::set_permissions(&fake.program, permissions)?;
        let result = host_api::dispatch(
            &remote_ctx,
            Profile::Read,
            "remote.cloudflared.info",
            json!({}),
        )
        .await?;
        assert_eq!(result["checked"], false);
        assert!(result["info"].is_null());
    }
    stop.cancel();
    serving.await??;
    host.shutdown().await?;
    Ok(())
}
