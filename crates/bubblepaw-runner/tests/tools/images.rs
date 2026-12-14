use base64::{Engine as _, engine::general_purpose::STANDARD};
use bubblepaw_core::{
    CancellationToken, ContentBlock, Harness, ImageRef, Message, ModelRequest, Provider, Role,
    RunOptions, Store, ToolRegistry,
};
use bubblepaw_runner::{
    codemode::CodeMode,
    images::{ImageProvider, MAX_IMAGE_BYTES, store_image},
    tools::{ProcessTools, WorkspaceTools},
};
use serde_json::{Value, json};
use std::sync::Arc;

const PNG: &[u8] = include_bytes!("../fixtures/image-two-colors.png");
fn refs(m: &Message) -> Vec<ImageRef> {
    m.images().cloned().collect()
}
fn sent_images(req: &ModelRequest) -> usize {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, ContentBlock::Image { data: Some(d), .. } if d.as_ref() == PNG))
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
        let ws = WorkspaceTools::new(root.path()).unwrap();
        ws.register(&mut tools, true, &store).unwrap();
        Arc::new(ProcessTools::new(ws))
            .register_wait(&mut tools)
            .unwrap();
        let manager = crate::test_support::codemode(root.path(), &mut tools, &store);
        let inner = crate::test_support::JsCells::new(vision);
        let harness = crate::test_support::js_harness(
            store.clone(),
            Arc::new(ImageProvider::new(inner.clone(), store.clone())),
            tools,
        );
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
                json!({"code":code}).to_string(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        assert!(r.error.is_none(), "{:?}", r.error);
        crate::test_support::last_tool(&self.store, &self.session)
    }
    fn last_sent(&self) -> usize {
        sent_images(self.inner.requests.lock().unwrap().last().unwrap())
    }
    async fn wait_env(&self, key: &str, expected: Value) {
        crate::test_support::wait_until(|| {
            self.manager.status(&self.session)["environments"]
                .as_array()
                .is_some_and(|e| e.iter().any(|x| x["name"] == "main" && x[key] == expected))
        })
        .await;
    }
}

#[tokio::test]
async fn image_dedup_formats_caps_limits_nonvision_and_bg() {
    let f = Fixture::new(true);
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
            && f.last_sent() == 1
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
    assert!(f.last_sent() == 1 && hist.contains("Image already provided earlier"));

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
    assert_eq!(f.last_sent(), 1);

    let four = f.cell("for (const p of ['e.png','b.jpg','c.gif','d.webp','f.png']) await tools.read({path:p}); return 'ok';").await;
    assert_eq!(
        refs(&four)
            .into_iter()
            .map(|i| i.mime_type)
            .collect::<Vec<_>>(),
        ["image/png", "image/jpeg", "image/gif", "image/webp"]
    );
    assert!(four.text().contains("at most 4") && four.text().contains("omitted"));

    let mut bytes = PNG.to_vec();
    bytes.resize(MAX_IMAGE_BYTES + 1, 0);
    std::fs::write(f.root.path().join("over.png"), &bytes).unwrap();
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

    let bg = Fixture::new(true);
    std::fs::write(bg.root.path().join("image.png"), PNG).unwrap();
    bg.harness.start(&bg.session, json!({"code":"await wait({ms:60000}); await tools.read({path:'image.png'}); return 'late';"}).to_string(), RunOptions::default()).unwrap();
    bg.wait_env("time_waiting", json!(1)).await;
    bg.manager
        .control(
            &bg.session,
            json!({"action":"background","environment":"main"}),
        )
        .unwrap();
    assert!(
        bg.harness
            .wait_for_idle(&bg.session)
            .await
            .unwrap()
            .error
            .is_none()
    );
    bg.manager
        .control(&bg.session, json!({"action":"wake","environment":"main"}))
        .unwrap();
    bg.wait_env("status", json!("idle")).await;
    bg.manager
        .control(
            &bg.session,
            json!({"action":"create","environment":"inspector"}),
        )
        .unwrap();
    let insp = json!({"environment":"inspector","code":"return await tools.environments({action:'inspect',environment:'main'});"});
    assert!(
        bg.harness
            .prompt(&bg.session, insp.to_string(), RunOptions::default())
            .await
            .unwrap()
            .error
            .is_none()
    );
    assert!(
        refs(&crate::test_support::last_tool(&bg.store, &bg.session)).len() == 1
            && bg.last_sent() == 1
    );
    bg.manager.shutdown().await;
}

#[tokio::test]
async fn canonical_image_blob_is_stored_once_and_replayed_after_file_removal() {
    let fixture = Fixture::new(true);
    let mut bytes = PNG.to_vec();
    bytes.resize(256_000, 0x5A);
    std::fs::write(fixture.root.path().join("image.png"), &bytes).unwrap();
    fixture.store.idle_checkpoint().unwrap();
    let baseline = fixture.store.storage_stats().unwrap();
    let reference = store_image(&fixture.store, &fixture.session, "image/png", &bytes).unwrap();
    let before = fixture.store.storage_stats().unwrap();
    assert_eq!(
        store_image(&fixture.store, &fixture.session, "image/png", &bytes).unwrap(),
        reference
    );
    assert_eq!(
        fixture.store.storage_stats().unwrap().transaction_count,
        before.transaction_count
    );
    fixture
        .cell("await tools.read({path:'image.png'}); return 'inspected';")
        .await;
    std::fs::remove_file(fixture.root.path().join("image.png")).unwrap();
    fixture.manager.shutdown().await;
    fixture.store.idle_checkpoint().unwrap();
    let conn =
        rusqlite::Connection::open(fixture.store.chat_path(&fixture.session).unwrap().unwrap())
            .unwrap();
    let sql = "SELECT count(*),sum(raw_bytes),sum(length(data)) FROM blobs WHERE hash=(SELECT blob_hash FROM attachments WHERE id=?1)";
    let (count, raw, compressed): (i64, i64, i64) = conn
        .query_row(sql, [&reference.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert!(count == 1 && raw == i64::try_from(bytes.len()).unwrap() && compressed < raw + 1024);
    let data: Vec<String> = conn
        .prepare("SELECT data FROM messages")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        data.iter()
            .all(|d| !d.contains(&STANDARD.encode(&bytes)) && !d.contains("BubblePawImages"))
    );
    let db_delta = fixture
        .store
        .storage_stats()
        .unwrap()
        .database_bytes
        .saturating_sub(baseline.database_bytes);
    assert!(db_delta < bytes.len() as u64 + 128 * 1024);
    let session = fixture.session.clone();
    let db = fixture.root.path().join("record.db");
    drop((
        conn,
        fixture.inner,
        fixture.harness,
        fixture.manager,
        fixture.store,
    ));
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
    let has = inner.requests.lock().unwrap().last().unwrap().messages.iter().flat_map(|m| &m.content).any(|b| matches!(b, ContentBlock::Image { data: Some(d), .. } if d.as_ref() == bytes.as_slice()));
    assert!(has);
}
