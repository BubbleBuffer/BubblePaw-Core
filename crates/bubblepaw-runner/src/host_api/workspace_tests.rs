use super::*;
use crate::tools::WorkspaceTools;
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

async fn edit(ctx: &HostCtx, method: &str, params: Value) -> Result<Value, HostError> {
    dispatch(ctx, Profile::Edit, method, params).await
}

#[tokio::test]
async fn workspace_list_read_save_round_trip() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("note.txt"), "one\n")?;
    let listed = edit(&ctx, "workspace.list", json!({"session_id":id})).await?;
    assert_eq!(listed["path"], ".");
    assert_eq!(listed["entries"][0]["name"], "note.txt");
    assert_eq!(listed["entries"][0]["kind"], "file");
    assert_eq!(listed["entries"][0]["size"], 4);
    assert_eq!(listed["truncated"], false);

    let read = edit(
        &ctx,
        "workspace.read",
        json!({"session_id":id,"path":"note.txt"}),
    )
    .await?;
    let first = bubblepaw_core::fingerprint(b"one\n");
    assert_eq!(read["path"], "note.txt");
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
    let saved = edit(
        &ctx,
        "workspace.save",
        json!({"session_id":id,"path":"note.txt","text":"two\n","version":first}),
    )
    .await?;
    let second = bubblepaw_core::fingerprint(b"two\n");
    assert_eq!(saved["version"], second);
    assert_ne!(first, second);
    let reread = edit(
        &ctx,
        "workspace.read",
        json!({"session_id":id,"path":"note.txt"}),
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

    let missing = edit(
        &ctx,
        "workspace.save",
        json!({"session_id":id,"path":"absent.txt","text":"x","version":second}),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.rpc_code(), workspace::MISSING_CODE);
    assert!(!root.path().join("absent.txt").exists());
    Ok(())
}

#[tokio::test]
async fn workspace_list_orders_filters_and_caps_one_folder() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    for directory in ["zeta", "alpha", ".git", "node_modules", "target"] {
        fs::create_dir(root.path().join(directory))?;
    }
    fs::write(root.path().join("alpha").join("nested.txt"), "n")?;
    fs::write(root.path().join(".git").join("ignored"), "x")?;
    fs::write(root.path().join("b.txt"), "bb")?;
    fs::write(root.path().join("a.txt"), "a")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path().join("a.txt"), root.path().join("link"))?;

    let listed = edit(&ctx, "workspace.list", json!({"session_id":id})).await?;
    let names_kinds = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap().to_owned(),
                entry["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let expected = [
        ("alpha", "dir"),
        ("zeta", "dir"),
        ("a.txt", "file"),
        ("b.txt", "file"),
    ]
    .into_iter()
    .map(|(name, kind)| (name.to_owned(), kind.to_owned()))
    .collect::<Vec<_>>();
    assert_eq!(names_kinds, expected);

    let nested = edit(
        &ctx,
        "workspace.list",
        json!({"session_id":id,"path":"alpha"}),
    )
    .await?;
    assert_eq!(nested["path"], "alpha");
    assert_eq!(nested["entries"].as_array().unwrap().len(), 1);
    assert_eq!(nested["entries"][0]["name"], "nested.txt");

    let many = root.path().join("many");
    fs::create_dir(&many)?;
    for index in 0..2001 {
        fs::write(many.join(format!("{index:04}.txt")), "")?;
    }
    let capped = edit(
        &ctx,
        "workspace.list",
        json!({"session_id":id,"path":"many"}),
    )
    .await?;
    assert_eq!(capped["entries"].as_array().unwrap().len(), 2000);
    assert_eq!(capped["truncated"], true);
    Ok(())
}

#[tokio::test]
async fn workspace_paths_refuse_escapes_absolute_and_read_exceptions() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    let outside = tempfile::tempdir()?;
    let skill_root = tempfile::tempdir()?;
    let data_dir = tempfile::tempdir()?;
    fs::write(root.path().join("inside.txt"), "inside")?;
    fs::create_dir(root.path().join("subdir"))?;
    fs::write(outside.path().join("secret.txt"), "outside due")?;
    let skill_file = skill_root.path().join("skill.txt");
    fs::write(&skill_file, "skill text")?;

    let spills = crate::spill::SpillStore::new(data_dir.path())?;
    let saved_spill = spills.save(&id, "spill text")?;
    let spill_path = saved_spill["path"].as_str().unwrap().to_owned();
    let tools =
        WorkspaceTools::new(root.path())?.with_spill_data_dir(data_dir.path().canonicalize()?);
    tools.set_skill_read_roots(&id, vec![skill_root.path().canonicalize()?])?;
    let skill_path = skill_file.to_string_lossy().into_owned();
    assert!(tools.readable(&skill_path, &id, None).is_ok());
    assert!(tools.readable(&spill_path, &id, None).is_ok());

    let absolute_subdir = root.path().join("subdir").to_string_lossy().into_owned();
    let mut cases = vec![
        ("parent", "../outside.txt".to_owned()),
        ("parent-inside", "subdir/../inside.txt".to_owned()),
        ("absolute", absolute_subdir),
        ("skill-root", skill_path),
        ("spill", spill_path),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape-dir"))?;
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.path().join("escape-file"),
        )?;
        cases.push(("symlink-dir", "escape-dir".to_owned()));
        cases.push(("symlink-file", "escape-file".to_owned()));
    }
    let outside_version = bubblepaw_core::fingerprint(b"outside due");
    for (label, path) in cases {
        let list = edit(&ctx, "workspace.list", json!({"session_id":id,"path":path}))
            .await
            .unwrap_err();
        let read = edit(&ctx, "workspace.read", json!({"session_id":id,"path":path}))
            .await
            .unwrap_err();
        let save = edit(
            &ctx,
            "workspace.save",
            json!({"session_id":id,"path":path,"text":"written","version":outside_version}),
        )
        .await
        .unwrap_err();
        for (method, error) in [
            ("workspace.list", list),
            ("workspace.read", read),
            ("workspace.save", save),
        ] {
            assert_eq!(
                (error.http_status(), error.rpc_code()),
                (400, -32000),
                "{label} {method}: {error}"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(outside.path().join("secret.txt"))?,
        "outside due"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("inside.txt"))?,
        "inside"
    );
    Ok(())
}

#[tokio::test]
async fn workspace_save_with_stale_version_is_refused_and_leaves_file() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("note.txt"), "original")?;
    let first = edit(
        &ctx,
        "workspace.read",
        json!({"session_id":id,"path":"note.txt"}),
    )
    .await?["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let saved = edit(
        &ctx,
        "workspace.save",
        json!({"session_id":id,"path":"note.txt","text":"updated","version":first}),
    )
    .await?;
    let stale = edit(
        &ctx,
        "workspace.save",
        json!({"session_id":id,"path":"note.txt","text":"stale","version":first}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (stale.http_status(), stale.rpc_code()),
        (409, workspace::CHANGED_CODE)
    );
    assert_eq!(fs::read_to_string(root.path().join("note.txt"))?, "updated");
    let current = edit(
        &ctx,
        "workspace.read",
        json!({"session_id":id,"path":"note.txt"}),
    )
    .await?;
    assert_eq!(current["version"], saved["version"]);
    Ok(())
}

#[tokio::test]
async fn workspace_methods_refuse_read_profile_without_effects() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("note.txt"), "locked")?;
    let version = edit(
        &ctx,
        "workspace.read",
        json!({"session_id":id,"path":"note.txt"}),
    )
    .await?["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let calls = [
        ("workspace.list", json!({"session_id":id})),
        ("workspace.read", json!({"session_id":id,"path":"note.txt"})),
        (
            "workspace.save",
            json!({"session_id":id,"path":"note.txt","text":"changed","version":version}),
        ),
    ];
    for (method, params) in calls {
        let error = dispatch(&ctx, Profile::Read, method, params)
            .await
            .unwrap_err();
        assert_eq!(
            (error.http_status(), error.rpc_code()),
            (403, -32003),
            "{method}"
        );
    }
    assert_eq!(fs::read_to_string(root.path().join("note.txt"))?, "locked");
    Ok(())
}

#[tokio::test]
async fn workspace_read_reports_distinct_file_errors() -> Result<()> {
    let (root, ctx, id) = fixture()?;
    fs::write(root.path().join("big.txt"), vec![b'a'; 2 * 1024 * 1024 + 1])?;
    fs::write(root.path().join("binary.dat"), [0xff, 0xfe, 0x00])?;
    fs::create_dir(root.path().join("folder"))?;
    let cases = [
        ("big.txt", workspace::TOO_LARGE_CODE, 413),
        ("binary.dat", workspace::NOT_TEXT_CODE, 400),
        ("folder", workspace::FOLDER_CODE, 400),
        ("missing.txt", workspace::MISSING_CODE, 404),
    ];
    let mut codes = std::collections::BTreeSet::new();
    for (path, code, status) in cases {
        let error = edit(&ctx, "workspace.read", json!({"session_id":id,"path":path}))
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

    fs::write(root.path().join("small.txt"), "small")?;
    let large = "x".repeat(2 * 1024 * 1024 + 1);
    let error = edit(
        &ctx,
        "workspace.save",
        json!({"session_id":id,"path":"small.txt","text":large,"version":"irrelevant"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (error.http_status(), error.rpc_code()),
        (413, workspace::TOO_LARGE_CODE)
    );
    assert_eq!(fs::read_to_string(root.path().join("small.txt"))?, "small");

    let store = Store::in_memory()?;
    let legacy = store.create_session("legacy")?;
    let host_root = tempfile::tempdir()?;
    let host = HostCtx::for_store(store, host_root.path());
    let error = edit(&host, "workspace.list", json!({"session_id":legacy.id}))
        .await
        .unwrap_err();
    assert_eq!(error.http_status(), 400);
    assert!(error.message.contains("no workspace"), "{error}");
    Ok(())
}
