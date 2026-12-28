use super::*;
use anyhow::Result;
use bubblepaw_core::Store;
use std::fs;

fn fixture() -> Result<(tempfile::TempDir, HostCtx, String)> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let session = store.create_session_with_workspace("files", root.path())?;
    let ctx = HostCtx::for_store(store, root.path());
    Ok((root, ctx, session.id))
}

async fn call(ctx: &HostCtx, method: &str, params: Value) -> Result<Value, HostError> {
    dispatch(ctx, Profile::Read, method, params).await
}

fn absolute(path: &std::path::Path) -> Result<String> {
    Ok(crate::plain_path::plain_path(&fs::canonicalize(path)?))
}

#[tokio::test]
async fn files_list_read_save_round_trip() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("note.txt"), "one\n")?;

    let listed = call(&ctx, "files.list", json!({"session_id": id})).await?;
    assert_eq!(listed["path"], absolute(root.path())?);
    assert_eq!(listed["entries"][0]["name"], "note.txt");
    assert_eq!(listed["entries"][0]["kind"], "file");
    assert_eq!(listed["entries"][0]["size"], 4);
    assert_eq!(listed["truncated"], false);

    let read = call(
        &ctx,
        "files.read",
        json!({"session_id": id, "path": "note.txt"}),
    )
    .await?;
    let first = bubblepaw_core::fingerprint(b"one\n");
    assert_eq!(read["path"], absolute(&root.path().join("note.txt"))?);
    assert_eq!(read["text"], "one\n");
    assert_eq!(read["size"], 4);
    assert_eq!(read["version"], first);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            root.path().join("note.txt"),
            fs::Permissions::from_mode(0o640),
        )?;
    }
    let saved = call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "note.txt", "text": "two\n", "version": first}),
    )
    .await?;
    let second = bubblepaw_core::fingerprint(b"two\n");
    assert_eq!(saved["version"], second);
    assert_ne!(first, second);

    let reread = call(
        &ctx,
        "files.read",
        json!({"session_id": id, "path": "note.txt"}),
    )
    .await?;
    assert_eq!(reread["text"], "two\n");
    assert_eq!(reread["size"], 4);
    assert_eq!(reread["version"], second);
    assert_eq!(fs::read_to_string(root.path().join("note.txt"))?, "two\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(root.path().join("note.txt"))?
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
    }
    Ok(())
}

#[tokio::test]
async fn files_save_refuses_stale_version_and_unversioned_save_overwrites() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("note.txt"), "original")?;
    let first = call(
        &ctx,
        "files.read",
        json!({"session_id": id, "path": "note.txt"}),
    )
    .await?["version"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "note.txt", "text": "updated", "version": first}),
    )
    .await?;

    let stale = call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "note.txt", "text": "stale", "version": first}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (stale.http_status(), stale.rpc_code()),
        (409, files::CHANGED_CODE)
    );
    assert_eq!(fs::read_to_string(root.path().join("note.txt"))?, "updated");

    let forced = call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "note.txt", "text": "forced"}),
    )
    .await?;
    let expected = bubblepaw_core::fingerprint(b"forced");
    assert_eq!(forced["version"], expected);
    assert_eq!(fs::read_to_string(root.path().join("note.txt"))?, "forced");
    Ok(())
}

#[tokio::test]
async fn files_save_creates_a_new_file_in_a_new_folder() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    let saved = call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "fresh/nested/note.txt", "text": "hello\n"}),
    )
    .await?;
    let expected = bubblepaw_core::fingerprint(b"hello\n");
    assert_eq!(saved["version"], expected);
    assert_eq!(
        fs::read_to_string(root.path().join("fresh/nested/note.txt"))?,
        "hello\n"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn files_save_through_a_symlink_writes_its_target() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    let elsewhere = tempfile::tempdir()?;
    let target = elsewhere.path().join("target.txt");
    let link = root.path().join("link.txt");
    fs::write(&target, "one\n")?;
    std::os::unix::fs::symlink(&target, &link)?;
    call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "link.txt", "text": "two\n"}),
    )
    .await?;
    assert_eq!(fs::read_to_string(&target)?, "two\n");
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    Ok(())
}

#[tokio::test]
async fn files_allow_absolute_elsewhere_and_resolve_relative_against_project() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    let outside = tempfile::tempdir()?;
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, "outside")?;
    fs::write(root.path().join("inside.txt"), "inside")?;

    let listed = call(
        &ctx,
        "files.list",
        json!({"path": outside.path().to_string_lossy()}),
    )
    .await?;
    assert_eq!(listed["path"], absolute(outside.path())?);
    assert_eq!(listed["entries"][0]["name"], "outside.txt");

    let read = call(
        &ctx,
        "files.read",
        json!({"path": outside_file.to_string_lossy()}),
    )
    .await?;
    assert_eq!(read["text"], "outside");
    let version = read["version"].as_str().unwrap().to_owned();
    let saved = call(
        &ctx,
        "files.save",
        json!({
            "path": outside_file.to_string_lossy(),
            "text": "outside saved",
            "version": version
        }),
    )
    .await?;
    assert_eq!(
        saved["version"],
        bubblepaw_core::fingerprint(b"outside saved")
    );
    assert_eq!(fs::read_to_string(&outside_file)?, "outside saved");

    let relative = call(&ctx, "files.list", json!({"session_id": id, "path": "."})).await?;
    assert_eq!(relative["path"], absolute(root.path())?);
    let read = call(
        &ctx,
        "files.read",
        json!({"session_id": id, "path": "inside.txt"}),
    )
    .await?;
    assert_eq!(read["path"], absolute(&root.path().join("inside.txt"))?);
    assert_eq!(read["text"], "inside");
    call(
        &ctx,
        "files.save",
        json!({"session_id": id, "path": "inside.txt", "text": "inside saved"}),
    )
    .await?;
    assert_eq!(
        fs::read_to_string(root.path().join("inside.txt"))?,
        "inside saved"
    );
    Ok(())
}

#[tokio::test]
async fn files_read_reports_distinct_file_errors() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("big.txt"), vec![b'a'; 8 * 1024 * 1024 + 1])?;
    fs::write(root.path().join("binary.dat"), [0xff, 0xfe, 0x00])?;
    fs::create_dir(root.path().join("folder"))?;
    let cases = [
        ("big.txt", files::TOO_LARGE_CODE, 413),
        ("binary.dat", files::NOT_TEXT_CODE, 400),
        ("folder", files::FOLDER_CODE, 400),
        ("missing.txt", files::MISSING_CODE, 404),
    ];
    let mut codes = std::collections::BTreeSet::new();
    for (path, code, status) in cases {
        let error = call(&ctx, "files.read", json!({"session_id": id, "path": path}))
            .await
            .unwrap_err();
        assert_eq!(
            (error.http_status(), error.rpc_code()),
            (status, code),
            "{path}"
        );
        codes.insert(error.rpc_code());
    }
    assert_eq!(codes.len(), 4);
    Ok(())
}
