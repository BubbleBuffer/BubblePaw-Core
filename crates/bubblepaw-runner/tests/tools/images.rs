use base64::{Engine as _, engine::general_purpose::STANDARD};
use bubblepaw_core::{
    CancellationToken, ContentBlock, Harness, ImageRef, Message, ModelRequest, Provider, Role,
    RunOptions, Store, ToolRegistry,
};
use bubblepaw_runner::{
    codemode::CodeMode,
    images::{ImageProvider, MAX_IMAGE_BYTES, store_image},
    tools::WorkspaceTools,
};
use serde_json::json;
use std::sync::Arc;

const PNG: &[u8] = include_bytes!("../fixtures/image-two-colors.png");

fn refs(m: &Message) -> Vec<ImageRef> {
    m.images().cloned().collect()
}

fn sent_images(req: &ModelRequest, expected: &[u8]) -> usize {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(
            |b| matches!(b, ContentBlock::Image { data: Some(d), .. } if d.as_ref() == expected),
        )
        .count()
}

struct Fixture {
    root: tempfile::TempDir,
    store: Store,
    harness: Harness,
    manager: Arc<CodeMode>,
    session: String,
    inner: Arc<crate::test_support::JsCells>,
}

impl Fixture {
    fn new(vision: bool) -> Self {
        let (root, mut tools) = (tempfile::tempdir().unwrap(), ToolRegistry::new());
        let store = Store::open(root.path().join("record.db")).unwrap();
        let session = store.create_session("images").unwrap().id;
        WorkspaceTools::new(root.path())
            .unwrap()
            .register(&mut tools, true, &store)
            .unwrap();
        let manager = crate::test_support::codemode(root.path(), &mut tools, &store);
        let inner = crate::test_support::JsCells::new(vision);
        let provider = Arc::new(ImageProvider::new(inner.clone(), store.clone()));
        let harness = crate::test_support::js_harness(store.clone(), provider, tools);
        Self {
            root,
            store,
            harness,
            manager,
            session,
            inner,
        }
    }
    async fn cell(&self, code: &str) -> Message {
        let r = self
            .harness
            .prompt(
                &self.session,
                json!({"code": code}).to_string(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        assert!(r.error.is_none(), "{:?}", r.error);
        crate::test_support::last_tool(&self.store, &self.session)
    }
    fn last_sent(&self, expected: &[u8]) -> usize {
        sent_images(
            self.inner.requests.lock().unwrap().last().unwrap(),
            expected,
        )
    }
}

#[tokio::test]
async fn image_formats_dedup_caps_nonvision_and_canonical_replay() {
    let f = Fixture::new(true);
    assert!(store_image(&f.store, &f.session, "image/png", b"not-png").is_err());
    for (n, b) in [
        ("image.png", PNG),
        ("copy.png", PNG),
        ("b.jpg", b"\xff\xd8\xffsyn" as &[u8]),
        ("c.gif", b"GIF89asyn"),
        ("d.webp", b"RIFF\x08\0\0\0WEBPsyn"),
        ("e.png", b"\x89PNG\r\n\x1a\na"),
        ("f.png", b"\x89PNG\r\n\x1a\nb"),
    ] {
        std::fs::write(f.root.path().join(n), b).unwrap();
    }
    let opts = RunOptions {
        max_tool_calls: Some(4),
        ..Default::default()
    };
    let msg = json!({"code":"await Promise.all([tools.read({path:'image.png'}),tools.read({path:'copy.png'})]); return 'x'.repeat(200000);", "maxOutputTokens":256});
    assert!(
        f.harness
            .prompt(&f.session, msg.to_string(), opts)
            .await
            .unwrap()
            .error
            .is_none()
    );
    let res = crate::test_support::last_tool(&f.store, &f.session);
    let imgs = refs(&res);
    assert!(
        imgs.len() == 1
            && imgs[0].mime_type == "image/png"
            && !res.text().contains(&STANDARD.encode(PNG))
    );
    assert!(
        res.text().contains("truncated")
            && res.text().ends_with("1 tool calls left")
            && f.last_sent(PNG) == 1
    );
    assert_eq!(
        f.store
            .attachment(&f.session, &imgs[0].id)
            .unwrap()
            .unwrap()
            .1,
        PNG
    );

    f.cell("await tools.read({path:'image.png'}); return 'again';")
        .await;
    let hist: String = f
        .inner
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.text().into_owned())
        .collect();
    assert!(f.last_sent(PNG) == 1 && hist.contains("Image already provided earlier"));

    let fork = f.store.fork(&f.session, "fork").unwrap();
    let fork_ref = f
        .store
        .messages(&fork.id)
        .unwrap()
        .iter()
        .find_map(|m| refs(m).into_iter().next())
        .unwrap();
    assert!(
        fork_ref.session_id == f.session
            && f.store
                .attachment(&fork.id, &fork_ref.id)
                .unwrap()
                .is_none()
    );
    f.harness
        .prompt(&fork.id, "Describe again", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(f.last_sent(PNG), 1);

    let four = f.cell("for (const p of ['e.png','b.jpg','c.gif','d.webp','f.png']) await tools.read({path:p}); return 'ok';").await;
    let mimes: Vec<_> = refs(&four).into_iter().map(|i| i.mime_type).collect();
    assert_eq!(
        mimes,
        ["image/png", "image/jpeg", "image/gif", "image/webp"]
    );
    assert!(four.text().contains("at most 4") && four.text().contains("omitted"));

    let mut over_bytes = PNG.to_vec();
    over_bytes.resize(MAX_IMAGE_BYTES + 1, 0);
    std::fs::write(f.root.path().join("over.png"), &over_bytes).unwrap();
    let over = f.cell("return await tools.read({path:'over.png'});").await;
    assert!(refs(&over).is_empty() && over.text().contains("5 MB"));
    f.manager.shutdown().await;

    let nv = Fixture::new(false);
    std::fs::write(nv.root.path().join("image.png"), PNG).unwrap();
    assert_eq!(
        refs(
            &nv.cell("await tools.read({path:'image.png'}); return 'done';")
                .await
        )
        .len(),
        1
    );
    {
        let reqs = nv.inner.requests.lock().unwrap();
        let sent = reqs
            .last()
            .unwrap()
            .messages
            .iter()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        assert!(sent.text().contains("Image input is unavailable") && sent.images().count() == 0);
    }
    nv.manager.shutdown().await;

    let f = Fixture::new(true);
    let mut bytes = PNG.to_vec();
    bytes.resize(256_000, 0x5A);
    std::fs::write(f.root.path().join("large.png"), &bytes).unwrap();
    f.store.idle_checkpoint().unwrap();
    let baseline = f.store.storage_stats().unwrap();
    let reference = store_image(&f.store, &f.session, "image/png", &bytes).unwrap();
    let before = f.store.storage_stats().unwrap();
    assert_eq!(
        store_image(&f.store, &f.session, "image/png", &bytes).unwrap(),
        reference
    );
    assert_eq!(
        f.store.storage_stats().unwrap().transaction_count,
        before.transaction_count
    );
    f.cell("await tools.read({path:'large.png'}); return 'inspected';")
        .await;
    std::fs::remove_file(f.root.path().join("large.png")).unwrap();
    f.manager.shutdown().await;
    f.store.idle_checkpoint().unwrap();
    let conn = rusqlite::Connection::open(f.store.chat_path(&f.session).unwrap().unwrap()).unwrap();
    let sql = "SELECT count(*),sum(raw_bytes),sum(length(data)) FROM blobs WHERE hash=(SELECT blob_hash FROM attachments WHERE id=?1)";
    let (count, raw, compressed): (i64, i64, i64) = conn
        .query_row(sql, [&reference.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert!(count == 1 && raw == i64::try_from(bytes.len()).unwrap() && compressed < raw + 1024);
    let b64 = STANDARD.encode(&bytes);
    {
        let mut stmt = conn.prepare("SELECT data FROM messages").unwrap();
        assert!(
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .all(|d| !d.contains(&b64) && !d.contains("BubblePawImages"))
        );
    }
    assert!(
        f.store
            .storage_stats()
            .unwrap()
            .database_bytes
            .saturating_sub(baseline.database_bytes)
            < bytes.len() as u64 + 128 * 1024
    );

    let (session, db) = (f.session.clone(), f.root.path().join("record.db"));
    drop((conn, f.inner, f.harness, f.manager, f.store));
    let reopened = Store::open(db).unwrap();
    let req = ModelRequest {
        model: "fixture".into(),
        session_id: session.clone(),
        messages: reopened.messages(&session).unwrap(),
        ..Default::default()
    };
    let inner = crate::test_support::JsCells::new(true);
    ImageProvider::new(inner.clone(), reopened)
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        sent_images(inner.requests.lock().unwrap().last().unwrap(), &bytes),
        1
    );
}
