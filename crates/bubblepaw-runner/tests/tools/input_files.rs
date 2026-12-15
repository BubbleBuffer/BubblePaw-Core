use bubblepaw_core::{Message, Role, Store};
use bubblepaw_runner::input_files::{InputFiles, InputLimits};
use serde_json::Value;
use uuid::Uuid;

fn id() -> String {
    Uuid::new_v4().to_string()
}

fn files(text: &str) -> Value {
    let part = text.split("\n\n<BubblePawAttachments>\n").nth(1).unwrap();
    serde_json::from_str(part.strip_suffix("\n</BubblePawAttachments>").unwrap()).unwrap()
}

#[test]
fn record_backed_large_attachments_share_blobs_and_survive_cache_loss() {
    let ws = tempfile::tempdir().unwrap();
    let db = ws.path().join("record.db");
    let store = Store::open(&db).unwrap();
    let session = store.create_session("attachments").unwrap();
    let storage = InputFiles::new(ws.path(), InputLimits::default())
        .unwrap()
        .with_store(store.clone());
    let binary = vec![0; 100 * 1024];
    let first = storage.upload(&session.id, "first.bin", &binary).unwrap();
    let _second = storage.upload(&session.id, "second.bin", &binary).unwrap();
    let text = "猫\"\\\n".repeat(1200);
    let inline = storage
        .upload(&session.id, "text.txt", text.as_bytes())
        .unwrap();
    let content = storage
        .prepare(&session.id, "Original", std::slice::from_ref(&inline.id))
        .unwrap();
    assert_eq!(files(&content.text())["files"][0]["inline"], text);
    let msg = Message {
        id: "m".into(),
        session_id: session.id.clone(),
        role: Role::User,
        content: content.clone().into_blocks(),
        created_at: "2026-10-12T00:00:00Z".into(),
        ..Default::default()
    };
    store.append_batch(&[msg]).unwrap();
    let conn = rusqlite::Connection::open(store.chat_path(&session.id).unwrap().unwrap()).unwrap();
    let (count, raw): (i64, i64) = conn
        .query_row("SELECT COUNT(*), SUM(raw_bytes) FROM blobs", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(count == 2 && raw < (binary.len() + text.len() + 4096) as i64);
    std::fs::remove_file(ws.path().join(&first.path)).unwrap();
    std::fs::remove_file(
        ws.path()
            .join(format!(".run/attachments/{}/{}.json", session.id, first.id)),
    )
    .unwrap();
    assert!(
        storage.read(&session.id, &first.id).unwrap().1 == binary
            && storage.read(&id(), &first.id).is_err()
    );
    drop((conn, storage, store));

    let reopened = Store::open(&db).unwrap();
    let s2 = InputFiles::new(ws.path(), InputLimits::default())
        .unwrap()
        .with_store(reopened.clone());
    assert!(s2.read(&session.id, &inline.id).unwrap().1 == text.as_bytes());
    assert_eq!(
        reopened.messages(&session.id).unwrap()[0].text(),
        content.text()
    );
}

#[test]
fn validation_ownership_budgets_tamper_and_symlink_rejection() {
    let limits = InputLimits::default();
    assert!(
        limits.validate_prompt(&"🐾".repeat(32_000)).is_ok()
            && limits.validate_prompt(&"🐾".repeat(32_001)).is_err()
    );
    let ws = tempfile::tempdir().unwrap();
    let lim = InputLimits {
        max_file_bytes: 10,
        max_total_bytes: 12,
        max_files: 2,
        ..Default::default()
    };
    let s2 = InputFiles::new(ws.path(), lim).unwrap();
    let sess = id();
    let a = s2.upload(&sess, "one.txt", b"1234567").unwrap();
    let b = s2.upload(&sess, "two.txt", b"abcdefg").unwrap();
    assert!(
        s2.upload(&sess, "large", b"12345678901").is_err()
            && s2.prepare(&sess, "t", &[a.id.clone(), b.id]).is_err()
    );
    assert!(
        s2.prepare(&id(), "t", std::slice::from_ref(&a.id)).is_err()
            && s2.read(&sess, "../outside").is_err()
    );

    let s3 = InputFiles::new(ws.path(), InputLimits::default()).unwrap();
    let sess3 = id();
    let f1 = s3
        .upload(&sess3, "../CON.txt", &b"abc ".repeat(120))
        .unwrap();
    let f2 = s3
        .upload(&sess3, "evil\r\nheader:\".bin", &[0, 255, 128, 1])
        .unwrap();
    assert!(!f1.name.contains('/') && !f2.name.contains('\r'));
    let full = s3
        .prepare(&sess3, "Original", &[f1.id.clone(), f2.id.clone()])
        .unwrap()
        .text()
        .into_owned();
    let inline_tokens = tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&full["Original".len()..])
        .len()
        - 1;
    let s3_t = InputFiles::new(
        ws.path(),
        InputLimits {
            inline_tokens,
            ..Default::default()
        },
    )
    .unwrap();
    let bounded = s3_t
        .prepare(&sess3, "Original", &[f1.id.clone(), f2.id.clone()])
        .unwrap()
        .text()
        .into_owned();
    let fl = files(&bounded);
    assert!(
        fl["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["omitted"] == true)
    );
    assert!(
        fl["files"][1]["text"] == false
            && s3_t.read(&sess3, &f1.id).unwrap().1 == b"abc ".repeat(120)
    );

    let p5 = ws.path().join(&f2.path);
    let mut perms = std::fs::metadata(&p5).unwrap().permissions();
    #[cfg(windows)]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o600);
    }
    std::fs::set_permissions(&p5, perms).unwrap();
    std::fs::write(&p5, b"modified").unwrap();
    assert!(
        s3_t.read(&sess3, &f2.id).is_err() && s3_t.prepare(&sess3, "inspect", &[f2.id]).is_err()
    );

    let ext = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let path = ws.path().join(&f1.path);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(ext.path().join("fixture"), "external").unwrap();
        symlink(ext.path().join("fixture"), &path).unwrap();
        assert!(s3_t.read(&sess3, &f1.id).is_err());
        let foreign = id();
        symlink(
            ext.path(),
            ws.path().join(".run/attachments").join(&foreign),
        )
        .unwrap();
        assert!(s3_t.upload(&foreign, "fixture", b"data").is_err());
    }
    #[cfg(windows)]
    {
        let foreign = id();
        let link = ws.path().join(".run/attachments").join(&foreign);
        let ps = "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:BUBBLEPAW_TEST_LINK -Target $env:BUBBLEPAW_TEST_TARGET | Out-Null";
        let res = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                ps,
            ])
            .env("BUBBLEPAW_TEST_LINK", &link)
            .env("BUBBLEPAW_TEST_TARGET", ext.path())
            .output()
            .unwrap();
        assert!(res.status.success() && s3_t.upload(&foreign, "fixture", b"data").is_err());
        assert!(
            s3_t.read(&foreign, &id()).is_err()
                && std::fs::read_dir(ext.path()).unwrap().next().is_none()
        );
    }
}
