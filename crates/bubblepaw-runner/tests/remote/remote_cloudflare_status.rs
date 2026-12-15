//! Cloudflare status: executable validation, fingerprint cache invalidation,
//! checksum-verified install/cleanup, and browser-cert sign-out.
#[allow(unused_imports)]
use super::fake;

use axum::Router;
use axum::extract::State;
use axum::routing::get;
use bubblepaw_runner::remote::install::{self, InstallSource};
use bubblepaw_runner::remote::{
    RemotePaths, cached_cloudflared_info, cloudflared_info, forget_cloudflare_login,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

const BODY: &[u8] = b"#!/bin/sh\necho fake cloudflared\n";

fn script(dir: &Path, extra: serde_json::Value) {
    let path = dir.join("fake-cloudflared.json");
    let mut sidecar: serde_json::Value = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    for (key, value) in extra.as_object().unwrap() {
        sidecar[key] = value.clone();
    }
    std::fs::write(path, sidecar.to_string()).unwrap();
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn fake_release(listed: String) -> InstallSource {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asset = install::asset_name().unwrap();
    let release = serde_json::json!({
        "tag_name": "2026.10.1",
        "body": format!("### SHA256 Checksums:\n```\n{asset}: {listed}\n```\n"),
        "assets": [{
            "name": asset,
            "browser_download_url": format!("{base}/download/{asset}"),
        }],
    });
    let app = Router::new()
        .route(
            "/releases/tags/2026.10.1",
            get(|State(release): State<Arc<serde_json::Value>>| async move {
                axum::Json((*release).clone())
            }),
        )
        .route(&format!("/download/{asset}"), get(|| async { BODY }))
        .with_state(Arc::new(release));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    InstallSource {
        api: format!("{base}/releases/tags"),
        version: "2026.10.1".into(),
    }
}

#[tokio::test]
async fn executable_validation_rejects_bad_binaries_and_invalidates_tampered_cache() {
    let root = tempfile::tempdir().unwrap();
    let paths = RemotePaths::in_data_dir(&root.path().join("data"));
    assert!(
        cloudflared_info(&root.path().join("missing"), &paths)
            .await
            .is_err()
    );
    assert!(cloudflared_info(root.path(), &paths).await.is_err());
    let plain = root.path().join("plain-file");
    std::fs::write(&plain, "not a program").unwrap();
    assert!(cloudflared_info(&plain, &paths).await.is_err());

    let fake = fake::install(&root.path().join("bin"), &[], None);
    let dir = fake.program.parent().unwrap();
    script(
        dir,
        serde_json::json!({"version_text": "another program version 2026.9.0"}),
    );
    let err = cloudflared_info(&fake.program, &paths).await.unwrap_err();
    assert!(err.to_string().contains("identify"), "{err:#}");

    fake::invalidate(&fake.program);
    script(
        dir,
        serde_json::json!({"version_text": "cloudflared version 2026.9.0", "version_exit_code": 2}),
    );
    let err = cloudflared_info(&fake.program, &paths).await.unwrap_err();
    assert!(err.to_string().contains("failed"), "{err:#}");

    let clean = fake::install(&root.path().join("clean"), &[], None);
    let log = root.path().join("versions.log");
    script(
        clean.program.parent().unwrap(),
        serde_json::json!({"version_log": log}),
    );
    assert!(
        cached_cloudflared_info(&clean.program, &paths)
            .unwrap()
            .is_none()
    );
    let first = cloudflared_info(&clean.program, &paths).await.unwrap();
    script(
        clean.program.parent().unwrap(),
        serde_json::json!({"version_text": "another program"}),
    );
    assert_eq!(
        cloudflared_info(&clean.program, &paths).await.unwrap(),
        first
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);

    fake::invalidate(&clean.program);
    assert!(
        cached_cloudflared_info(&clean.program, &paths)
            .unwrap()
            .is_none()
    );
    for _ in 0..2 {
        assert!(
            cloudflared_info(&clean.program, &paths)
                .await
                .unwrap_err()
                .to_string()
                .contains("identify")
        );
    }
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 2);
}

#[tokio::test]
async fn verified_download_bad_checksum_refusal_and_signout_preserve_state() {
    let root = tempfile::tempdir().unwrap();
    let paths = RemotePaths::in_data_dir(&root.path().join("data"));
    std::fs::create_dir_all(&paths.cloudflare).unwrap();
    let cert = paths.cloudflare.join("cert.pem");
    std::fs::write(
        &cert,
        "-----BEGIN ARGO TUNNEL TOKEN-----\ntest\n-----END ARGO TUNNEL TOKEN-----\n",
    )
    .unwrap();
    for name in ["tunnel.json", "state.json", "api-token"] {
        std::fs::write(paths.cloudflare.join(name), format!("preserve-{name}")).unwrap();
    }
    assert!(forget_cloudflare_login(Some(&cert)).unwrap());
    assert!(!forget_cloudflare_login(Some(&cert)).unwrap());
    for name in ["tunnel.json", "state.json", "api-token"] {
        assert_eq!(
            std::fs::read_to_string(paths.cloudflare.join(name)).unwrap(),
            format!("preserve-{name}")
        );
    }

    let bin = root.path().join("good/remote/cloudflare/bin");
    let source = fake_release(sha256(BODY)).await;
    let installed = install::install(&bin, &source).await.unwrap();
    assert_eq!(installed.parent(), Some(bin.as_path()));
    assert_eq!(std::fs::read(&installed).unwrap(), BODY);
    assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    let bad_root = root.path().join("bad/remote");
    let bad_cf = bad_root.join("cloudflare");
    let bad_bin = bad_cf.join("bin");
    let bad_src = fake_release(sha256(b"something else")).await;
    let err = install::install(&bad_bin, &bad_src).await.unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
    assert!(!bad_bin.exists() && !bad_cf.exists() && !bad_root.exists());

    let miss_bin = root.path().join("miss/bin");
    let mut wrong = fake_release(sha256(BODY)).await;
    wrong.version = "1999.1.1".into();
    assert!(install::install(&miss_bin, &wrong).await.is_err());
    assert!(!miss_bin.exists());
}
