use super::*;

#[tokio::test]
async fn bound_child_worktree_and_child_task_rewind() {
    let f = Fixture::new();
    f.w("a", "one\n");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(f.root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    git(&["init", "--quiet"]);
    git(&["add", "a"]);
    git(&[
        "-c",
        "user.name=R",
        "-c",
        "user.email=r@e.invalid",
        "commit",
        "--quiet",
        "-m",
        "i",
    ]);
    let child = f
        .store
        .create_session_with_parent("wt", Default::default(), Some(&f.session))
        .unwrap();
    let b = bubblepaw_runner::worktrees::create(&f.store, f.root.path(), &child.id).unwrap();
    let orig = fs::read(b.path.join("a")).unwrap();
    let eol = if orig == b"one\r\n" { "\r\n" } else { "\n" };
    let changed = format!("child changed{eol}");
    let ch = make_harness(&b.path, f.data.path(), &f.store);
    let arg = json!({"path":"a","old_string":format!("one{eol}"),"new_string":&changed});
    let code = json!({"code": format!("return await tools.edit({arg});")}).to_string();
    assert!(
        ch.prompt(&child.id, code, RunOptions::default())
            .await
            .unwrap()
            .error
            .is_none()
    );
    let child_target = f.store.messages(&child.id).unwrap()[0].id.clone();
    f.edit("a", "one", "root changed").await;
    assert!(f.rw(&f.first()).conflicts.is_empty() && f.r("a") == "one\n");
    assert_eq!(fs::read(b.path.join("a")).unwrap(), changed.as_bytes());
    f.w("a", "keep root\n");
    let cres = rewind_session(&f.store, f.root.path(), &child.id, &child_target).unwrap();
    assert!(cres.conflicts.is_empty() && cres.restored == ["a"]);
    assert!(fs::read(b.path.join("a")).unwrap() == orig && f.r("a") == "keep root\n");

    let f = Fixture::new();
    let ct = f
        .store
        .create_session_with_parent("ct", Default::default(), Some(&f.session))
        .unwrap();
    f.w("child", "one\n");
    for (o, n) in [("one", "two"), ("two", "three")] {
        let arg = json!({"path":"child","old_string":o,"new_string":n});
        let code = format!("return await tools.edit({arg});");
        f.code(&ct.id, &code, MessageOrigin::ChildTask).await;
    }
    let msgs = f.store.messages(&ct.id).unwrap();
    let users: Vec<_> = msgs.into_iter().filter(|m| m.role == Role::User).collect();
    assert!(
        users.len() == 2 && users.iter().all(|m| !is_typed_user(m)) && f.recs(&ct.id).len() == 2
    );
    assert!(rewind_session(&f.store, f.root.path(), &ct.id, &users[0].id).is_err());
    let res = rewind_session(&f.store, f.root.path(), &ct.id, &users[1].id).unwrap();
    assert!(res.conflicts.is_empty() && res.restored == ["child"] && f.r("child") == "two\n");
}

#[tokio::test]
async fn oversized_barrier_dedup_compression_and_pruning() {
    let f = Fixture::new();
    fs::write(
        f.root.path().join("large"),
        vec![b'x'; 10 * 1024 * 1024 + 1],
    )
    .unwrap();
    f.code(
        &f.session,
        "return await tools.write({path:'large',content:'replaced'});",
        MessageOrigin::Typed,
    )
    .await;
    let id = f.recs(&f.session)[0].0.clone();
    assert!(
        f.store
            .checkpoint_preimage(&f.session, &id)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let res = f.rw(&f.first());
    assert!(res.conflicts.len() == 1 && res.conflicts[0].reason.contains("10 MiB"));
    assert_eq!(f.r("large"), "replaced");

    let f = Fixture::new();
    let child = f
        .store
        .create_session_with_parent("owner", Default::default(), Some(&f.session))
        .unwrap();
    let orig = "same content\n".repeat(2000);
    f.w("a", &orig);
    f.w("b", &orig);
    f.code(&child.id, "await tools.write({path:'a',content:'r'}); return await tools.write({path:'b',content:'r'});", MessageOrigin::Typed).await;
    let db = rusqlite::Connection::open(f.store.chat_path(&f.session).unwrap().unwrap()).unwrap();
    let q = "SELECT COUNT(*),COUNT(DISTINCT a.preimage_hash),SUM(b.raw_bytes),SUM(length(b.data)) FROM checkpoint_records a JOIN checkpoint_blobs b ON b.hash=a.preimage_hash";
    let (recs, blobs, raw, comp): (i64, i64, i64, i64) = db
        .query_row(q, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap();
    assert!(recs == 2 && blobs == 1 && comp < raw / 10);
    f.store.delete_session(&child.id).unwrap();
    let rem: i64 = db
        .query_row("SELECT COUNT(*) FROM checkpoint_records", [], |r| r.get(0))
        .unwrap();
    let orph: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM checkpoint_blobs WHERE raw_bytes=?1",
            [orig.len() as i64],
            |r| r.get(0),
        )
        .unwrap();
    assert!(rem == 0 && orph == 0 && f.store.session(&f.session).is_ok());
}
