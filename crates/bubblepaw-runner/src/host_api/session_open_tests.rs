//! `session.open` with a `workspace`: tunnel callers open only known workspaces.
use super::*;
use anyhow::Result;

async fn open_at(ctx: &HostCtx, path: &std::path::Path) -> Result<Value, HostError> {
    dispatch(
        ctx,
        Profile::Edit,
        "session.open",
        json!({"title":"at","workspace":path}),
    )
    .await
}

fn bound(store: &Store, session: &Value) -> Result<PathBuf> {
    Ok(store
        .session_workspace(session["id"].as_str().expect("session id"))?
        .expect("session workspace"))
}

fn tunnel(store: Store, default: &std::path::Path) -> HostCtx {
    let mut ctx = HostCtx::for_store(store, default);
    ctx.read_scope = ReadScope::Host;
    ctx.known_workspaces_only = true;
    ctx
}

#[tokio::test]
async fn tunnel_workspace_authorization_and_local_open() -> Result<()> {
    let default = tempfile::tempdir()?;
    let known = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let child = known.path().join("child");
    std::fs::create_dir(&child)?;
    let store = Store::in_memory()?;
    store.create_session_with_workspace("existing", known.path())?;
    let ctx = tunnel(store.clone(), default.path());

    for (label, path, expected) in [
        (
            "default",
            default.path().to_path_buf(),
            Some(default.path()),
        ),
        ("known", known.path().to_path_buf(), Some(known.path())),
        ("back-to-known", child.join(".."), Some(known.path())),
        ("unknown", other.path().to_path_buf(), None),
        ("missing", other.path().join("nope"), None),
        ("child", child, None),
        ("escape", known.path().join(".."), None),
    ] {
        match expected {
            Some(root) => {
                let opened = open_at(&ctx, &path).await?;
                assert_eq!(bound(&store, &opened)?, root.canonicalize()?, "{label}");
            }
            None => {
                let err = open_at(&ctx, &path).await.unwrap_err();
                assert_eq!(
                    (err.http_status(), err.rpc_code()),
                    (403, -32003),
                    "{label}"
                );
                assert!(err.message.contains(&path.display().to_string()), "{label}");
                assert!(
                    err.message.contains("does not know"),
                    "{label}: {}",
                    err.message
                );
                assert_eq!(
                    err.data.as_ref().unwrap()["workspace"],
                    path.display().to_string()
                );
            }
        }
    }

    let local = HostCtx::for_store(store.clone(), default.path());
    let opened = open_at(&local, other.path()).await?;
    assert_eq!(bound(&store, &opened)?, other.path().canonicalize()?);
    assert_eq!(
        open_at(&local, &other.path().join("nope"))
            .await
            .unwrap_err()
            .http_status(),
        400
    );
    let plain = dispatch(&local, Profile::Edit, "session.open", json!({})).await?;
    assert_eq!(bound(&store, &plain)?, default.path().canonicalize()?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn tunnel_follows_a_symlink_to_the_real_path() -> Result<()> {
    let (default, known, secret, links) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let store = Store::in_memory()?;
    store.create_session_with_workspace("existing", known.path())?;
    let ctx = tunnel(store.clone(), default.path());
    std::os::unix::fs::symlink(secret.path(), links.path().join("secret"))?;
    std::os::unix::fs::symlink(known.path(), links.path().join("known"))?;
    assert_eq!(
        open_at(&ctx, &links.path().join("secret"))
            .await
            .unwrap_err()
            .rpc_code(),
        -32003
    );
    let opened = open_at(&ctx, &links.path().join("known")).await?;
    assert_eq!(bound(&store, &opened)?, known.path().canonicalize()?);
    Ok(())
}
