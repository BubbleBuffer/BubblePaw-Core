use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, CheckpointRecord, Harness, HarnessConfig, MessageOrigin, ModelRequest,
    ModelResponse, Provider, Role, RunOptions, Store, StreamCallback, ToolCall, ToolRegistry,
    is_typed_user,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore,
    codemode::CodeMode,
    rewind::{RewindResult, rewind_command, rewind_session},
    tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};

fn make_harness(root: &Path, data: &Path, store: &Store) -> Harness {
    let mut tools = ToolRegistry::new();
    WorkspaceTools::new(root)
        .unwrap()
        .register(&mut tools, false, store)
        .unwrap();
    let art = Arc::new(ArtifactStore::new(root, data.join("artifacts")).unwrap());
    Arc::new(CodeMode::new(root.to_owned(), art).unwrap())
        .register(&mut tools, store)
        .unwrap();
    let cfg = HarnessConfig {
        execution_mode: bubblepaw_core::ExecutionMode::Js,
        ..Default::default()
    };
    Harness::new(store.clone(), Arc::new(Edits), tools, cfg)
}

struct Edits;
#[async_trait]
impl Provider for Edits {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let last = req.messages.last().unwrap();
        if last.role != Role::User {
            return Ok(ModelResponse {
                text: "done".into(),
                ..Default::default()
            });
        }
        let typed = req
            .messages
            .iter()
            .rev()
            .find(|m| is_typed_user(m))
            .unwrap_or(last);
        let input: Value = serde_json::from_str(&typed.text())?;
        let call = ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "js".into(),
            arguments: json!({"code": input["code"].as_str().unwrap()}),
        };
        Ok(ModelResponse {
            tool_calls: vec![call],
            ..Default::default()
        })
    }
}

struct Fixture {
    root: tempfile::TempDir,
    data: tempfile::TempDir,
    store: Store,
    harness: Harness,
    session: String,
}
impl Fixture {
    fn new() -> Self {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::open_data_dir(data.path()).unwrap();
        let session = store.create_session("src").unwrap().id;
        let harness = make_harness(root.path(), data.path(), &store);
        Self {
            root,
            data,
            store,
            harness,
            session,
        }
    }
    fn w(&self, p: &str, s: &str) {
        fs::write(self.root.path().join(p), s).unwrap();
    }
    fn r(&self, p: &str) -> String {
        fs::read_to_string(self.root.path().join(p)).unwrap()
    }
    async fn code(&self, sid: &str, code: &str, origin: MessageOrigin) {
        let opts = RunOptions {
            origin,
            ..Default::default()
        };
        let run = self
            .harness
            .prompt(sid, json!({"code": code}).to_string(), opts)
            .await
            .unwrap();
        assert!(run.error.is_none(), "{:?}", run.error);
        for m in self.store.messages(sid).unwrap() {
            assert!(m.role != Role::Tool || !m.is_error, "{}", m.text());
        }
    }
    async fn edit(&self, p: &str, o: &str, n: &str) {
        let arg = json!({"path": p, "old_string": o, "new_string": n});
        self.code(
            &self.session,
            &format!("return await tools.edit({arg});"),
            MessageOrigin::Typed,
        )
        .await;
    }
    fn first(&self) -> String {
        self.store.messages(&self.session).unwrap()[0].id.clone()
    }
    fn latest(&self) -> String {
        self.store
            .messages(&self.session)
            .unwrap()
            .into_iter()
            .rfind(is_typed_user)
            .unwrap()
            .id
    }
    fn recs(&self, sid: &str) -> Vec<(String, String)> {
        self.store.checkpoint_records_page(sid, None, 1000).unwrap()
    }
    fn rw(&self, target: &str) -> RewindResult {
        rewind_session(&self.store, self.root.path(), &self.session, target).unwrap()
    }
    fn put_cp(&self, idx: i64, bseq: i64, meta: &str, data: &[u8]) {
        let id = format!("file-checkpoint-v1/{idx:020}/000000");
        let rec = CheckpointRecord {
            id: &id,
            patch_index: idx as u64,
            boundary_seq: bseq,
            metadata: meta,
        };
        self.store
            .write_checkpoint(&self.session, rec, data, &[])
            .unwrap();
    }
}

#[path = "rewind/isolation.rs"]
mod isolation;

#[tokio::test]
async fn direct_tool_corrupt_metadata_and_intent_conflict_guards() {
    assert_eq!(
        (
            rewind_command(" /rewind abc "),
            rewind_command("/rewinder abc")
        ),
        (Some("abc"), None)
    );
    let f = Fixture::new();
    let mut tools = ToolRegistry::new();
    WorkspaceTools::new(f.root.path())
        .unwrap()
        .register(&mut tools, false, &f.store)
        .unwrap();
    let ctx = bubblepaw_core::ToolContext {
        session_id: "d".into(),
        run_id: "r".into(),
        invocation_id: "c".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };
    let err = tools
        .get("write")
        .unwrap()
        .invoke(ctx, json!({"path":"a","content":"x\n"}))
        .await;
    assert!(err.unwrap_err().to_string().contains("dispatcher"));

    f.w("a", "one\n");
    f.put_cp(1, 0, "invalid", b"");
    let msg =
        json!({"code": "return await tools.edit({path:'a',old_string:'one',new_string:'two'});"})
            .to_string();
    f.harness
        .prompt(&f.session, msg, RunOptions::default())
        .await
        .unwrap();
    let msgs = f.store.messages(&f.session).unwrap();
    let tm = msgs.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(tm.is_error && tm.text().contains("checkpoint metadata") && f.r("a") == "one\n");

    let f = Fixture::new();
    f.w("a", "one\n");
    f.edit("a", "one", "two").await;
    let mut meta: Value = serde_json::from_str(&f.recs(&f.session)[0].1).unwrap();
    meta["patch_index"] = json!(2);
    meta["pre_hash"] = meta["post_hash"].clone();
    meta["post_hash"] = json!(bubblepaw_core::fingerprint(b"three\n"));
    f.put_cp(
        2,
        meta["boundary_seq"].as_i64().unwrap(),
        &meta.to_string(),
        b"two\n",
    );
    let res = f.rw(&f.first());
    assert!(
        res.conflicts.len() == 1
            && res.conflicts[0].reason.contains("postimage")
            && f.r("a") == "two\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn replacement_symlink_conflicts_without_touching_target() {
    let (f, out) = (Fixture::new(), tempfile::tempdir().unwrap());
    f.w("a", "one\n");
    f.edit("a", "one", "two").await;
    let target = out.path().join("outside");
    fs::write(&target, "two\n").unwrap();
    fs::remove_file(f.root.path().join("a")).unwrap();
    std::os::unix::fs::symlink(&target, f.root.path().join("a")).unwrap();
    let res = f.rw(&f.first());
    assert!(res.conflicts.len() == 1 && res.conflicts[0].reason.contains("symlink"));
    assert_eq!(fs::read(&target).unwrap(), b"two\n");
}

#[tokio::test]
async fn rewind_multiple_edits_and_cutoff_order_guards() {
    let f = Fixture::new();
    f.w("a", "one\n");
    f.edit("a", "one", "two").await;
    f.code(
        &f.session,
        "await tools.write({path:'new',content:'created\\n'});",
        MessageOrigin::Typed,
    )
    .await;
    let c2 = "await tools.edit({path:'a',old_string:'two',new_string:'three'}); return await tools.edit({path:'new',old_string:'created',new_string:'changed'});";
    f.code(&f.session, c2, MessageOrigin::Typed).await;
    let before = f.store.messages(&f.session).unwrap();
    let (before_recs, target) = (f.recs(&f.session), f.latest());
    let res = f.rw(&target);
    assert!(res.conflicts.is_empty() && res.restored == ["a", "new"]);
    assert!(f.r("a") == "two\n" && f.r("new") == "created\n");
    assert!(
        f.recs(&f.session) == before_recs
            && f.store.messages(&f.session).unwrap().len() == before.len()
    );
    let fork_last = f.store.messages(&res.session_id).unwrap().pop().unwrap();
    assert!(fork_last.id != target && res.limitation.contains("Exec"));

    let f = Fixture::new();
    f.w("a", "one\n");
    let c3 = "await tools.edit({path:'a',old_string:'one',new_string:'two'}); return await tools.edit({path:'a',old_string:'two',new_string:'three'});";
    f.code(&f.session, c3, MessageOrigin::Typed).await;
    let recs = f.recs(&f.session);
    let a: Value = serde_json::from_str(&recs[0].1).unwrap();
    let b: Value = serde_json::from_str(&recs[1].1).unwrap();
    assert_eq!(a["boundary_message_id"], b["boundary_message_id"]);
    assert_eq!(
        (a["patch_index"].as_i64(), b["patch_index"].as_i64()),
        (Some(1), Some(2))
    );
    assert_ne!(a["invocation_id"], b["invocation_id"]);

    let first = f.first();
    let opts = RunOptions {
        max_tool_calls: Some(10),
        ..Default::default()
    };
    let msg = json!({"code": "return await tools.edit({path:'a',old_string:'three',new_string:'four'});"}).to_string();
    f.harness.prompt(&f.session, msg, opts).await.unwrap();
    let msgs = f.store.messages(&f.session).unwrap();
    let notice = msgs
        .into_iter()
        .find(|m| m.role == Role::User && !is_typed_user(m))
        .unwrap()
        .id;
    for bad in [&first, &notice] {
        let e = rewind_session(&f.store, f.root.path(), &f.session, bad).unwrap_err();
        assert!(format!("{e:#}").contains("only the last message can be rewound"));
    }
    let res = f.rw(&f.latest());
    assert!(res.conflicts.is_empty() && res.restored == ["a"] && f.r("a") == "three\n");
}

#[tokio::test]
async fn chain_break_wrong_workspace_and_boundary_guards() {
    let f = Fixture::new();
    f.w("a", "one\n");
    let c = "await tools.edit({path:'a',old_string:'one',new_string:'two'}); return await tools.edit({path:'a',old_string:'two',new_string:'three'});";
    f.code(&f.session, c, MessageOrigin::Typed).await;
    let (id, meta_s) = f.recs(&f.session).remove(1);
    let mut meta: Value = serde_json::from_str(&meta_s).unwrap();
    meta["pre_hash"] = json!(bubblepaw_core::fingerprint(b"other\n"));
    let db = rusqlite::Connection::open(f.store.chat_path(&f.session).unwrap().unwrap()).unwrap();
    let sql = "UPDATE checkpoint_records SET metadata=?1 WHERE session_id=?2 AND id=?3";
    db.execute(sql, rusqlite::params![meta.to_string(), &f.session, id])
        .unwrap();
    let res = f.rw(&f.latest());
    assert!(
        res.conflicts.len() == 1
            && res.conflicts[0].reason.contains("between patches")
            && f.r("a") == "three\n"
    );

    let wrong = tempfile::tempdir().unwrap();
    fs::write(wrong.path().join("a"), "unrelated\n").unwrap();
    let before = f.store.list_sessions().unwrap().len();
    let err = rewind_session(&f.store, wrong.path(), &f.session, &f.latest()).unwrap_err();
    assert!(err.to_string().contains("workspace"));

    let bseq = meta["boundary_seq"].as_i64().unwrap() + 1;
    meta["boundary_seq"] = json!(bseq);
    meta["patch_index"] = json!(3);
    f.put_cp(3, bseq, &meta.to_string(), b"three\n");
    let e = rewind_session(&f.store, f.root.path(), &f.session, &f.latest()).unwrap_err();
    assert!(format!("{e:#}").contains("boundary no longer matches source history"));
    assert_eq!(f.store.list_sessions().unwrap().len(), before);
}
