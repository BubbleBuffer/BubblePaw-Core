//! `session.open` with a `workspace`: any caller opens any existing directory.
use super::*;
use anyhow::Result;

async fn open_at(ctx: &HostCtx, path: &std::path::Path) -> Result<Value, HostError> {
    dispatch(ctx, "session.open", json!({"title":"at","workspace":path})).await
}

fn bound(store: &Store, session: &Value) -> Result<PathBuf> {
    Ok(store
        .session_workspace(session["id"].as_str().expect("session id"))?
        .expect("session workspace"))
}

#[tokio::test]
async fn session_open_accepts_any_existing_directory_and_rejects_invalid_paths() -> Result<()> {
    let default = tempfile::tempdir()?;
    let used = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let child = other.path().join("child");
    std::fs::create_dir(&child)?;
    let store = Store::in_memory()?;
    store.create_session_with_workspace("existing", used.path())?;
    let mut ctx = HostCtx::for_store(store.clone(), default.path());
    ctx.read_scope = ReadScope::Host;

    for (label, path, root) in [
        ("default", default.path().to_path_buf(), default.path()),
        ("used", used.path().to_path_buf(), used.path()),
        ("unused", other.path().to_path_buf(), other.path()),
        ("child", child.clone(), child.as_path()),
        ("parent", child.join(".."), other.path()),
    ] {
        let opened = open_at(&ctx, &path).await?;
        assert_eq!(bound(&store, &opened)?, root.canonicalize()?, "{label}");
    }

    let file = other.path().join("file");
    std::fs::write(&file, "not a directory")?;
    for path in [other.path().join("missing"), file] {
        let err = open_at(&ctx, &path).await.unwrap_err();
        assert_eq!((err.http_status(), err.rpc_code()), (400, -32000));
        assert_eq!(
            err.message,
            format!("workspace {} must be an existing directory", path.display())
        );
    }
    let opened = dispatch(&ctx, "session.open", json!({})).await?;
    assert_eq!(bound(&store, &opened)?, default.path().canonicalize()?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn session_open_resolves_a_symlink_to_its_target() -> Result<()> {
    let (default, real, links) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let store = Store::in_memory()?;
    let ctx = HostCtx::for_store(store.clone(), default.path());
    std::os::unix::fs::symlink(real.path(), links.path().join("link"))?;
    let opened = open_at(&ctx, &links.path().join("link")).await?;
    assert_eq!(bound(&store, &opened)?, real.path().canonicalize()?);
    Ok(())
}
