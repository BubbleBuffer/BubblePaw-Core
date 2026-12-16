use anyhow::{Result, bail};
use bubblepaw_core::{HarnessConfig, Store, ToolRegistry};
use bubblepaw_runner::{rewind::rewind_session, tools::WorkspaceTools};
use serde_json::{Value, json};
use std::fs;

struct Fixture {
    root: tempfile::TempDir,
    store: Store,
    session: String,
}
impl Fixture {
    fn new() -> Self {
        let (root, store) = (tempfile::tempdir().unwrap(), Store::in_memory().unwrap());
        let session = store.create_session("literal file tools").unwrap().id;
        Self {
            root,
            store,
            session,
        }
    }
    fn registry(&self, ro: bool) -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        WorkspaceTools::new(self.root.path())
            .unwrap()
            .register(&mut reg, ro, &self.store)
            .unwrap();
        reg
    }
    async fn call(&self, name: &str, input: Value) -> Result<Value> {
        let res = crate::test_support::dispatch_one(
            &self.store,
            self.registry(false),
            &self.session,
            name,
            input,
            HarnessConfig::default(),
        )
        .await?;
        if res.is_error {
            bail!("{}", res.body());
        }
        Ok(serde_json::from_str(&res.body())?)
    }
    async fn ok(&self, name: &str, input: Value) -> Value {
        self.call(name, input).await.unwrap()
    }
    async fn err(&self, name: &str, input: Value) -> String {
        self.call(name, input).await.unwrap_err().to_string()
    }
    async fn edit_err(&self, p: &str, old: &str, new: &str) -> String {
        self.err("edit", json!({"path":p,"old_string":old,"new_string":new}))
            .await
    }
    fn wf(&self, rel: &str, b: impl AsRef<[u8]>) {
        fs::write(self.root.path().join(rel), b).unwrap();
    }
    fn rf(&self, rel: &str) -> Vec<u8> {
        fs::read(self.root.path().join(rel)).unwrap()
    }
}

#[tokio::test]
async fn literal_edit_nearest_region_ambiguity_size_and_endings() {
    let f = Fixture::new();
    f.wf("a.rs", "unrelated\n  let count = 42;\ntrailer\n");
    let err = f.edit_err("a.rs", "  let count = 41;", "x").await;
    assert!(
        err.contains("no exact match")
            && err.contains("Nearest region")
            && err.contains("2:   let count = 42;")
    );

    f.wf("a.txt", "cat\nkeep\ncat\ncat");
    assert!(
        f.edit_err("a.txt", "cat", "dog")
            .await
            .contains("3 occurrences")
    );
    let rep = f
        .ok(
            "edit",
            json!({"path":"a.txt","old_string":"cat","new_string":"dog","replace_all":true}),
        )
        .await;
    assert!(rep["replacements"] == 3 && f.rf("a.txt") == b"dog\nkeep\ndog\ndog");
    assert_eq!(
        f.store
            .checkpoint_records_page(&f.session, None, 100)
            .unwrap()
            .len(),
        1
    );

    let repeated = "a".repeat(4096);
    f.wf("grow.txt", &repeated);
    let big = json!({
        "path":"grow.txt","old_string":"a","new_string":"b".repeat(8193),"replace_all":true
    });
    assert!(f.err("edit", big).await.contains("32 MiB") && f.rf("grow.txt") == repeated.as_bytes());

    let two = |old: &str, new: &str| json!({"old_string":old,"new_string":new});
    for (orig, mut inp, exp) in [
        (
            b"\xEF\xBB\xBFa\r\nold\r\n" as &[u8],
            two("a\nold", "a\nnew"),
            b"\xEF\xBB\xBFa\r\nnew\r\n" as &[u8],
        ),
        (
            b"one\r\ntwo\r\n",
            json!({"edits":[two("one", "two"), two("two\ntwo", "x")]}),
            b"x\r\n",
        ),
    ] {
        f.wf("e.txt", orig);
        inp["path"] = "e.txt".into();
        f.ok("edit", inp).await;
        assert_eq!(f.rf("e.txt"), exp);
    }
    f.wf("e.txt", b"one\r\ntwo\r\n");
    let e2 = f
        .err(
            "edit",
            json!({"path":"e.txt","edits":[two("one", "1"), two("missing", "z")]}),
        )
        .await;
    assert!(e2.contains("edits[1]") && f.rf("e.txt") == b"one\r\ntwo\r\n");
}

#[tokio::test]
async fn invalid_edits_write_parents_unicode_escape_rewind_and_corrupt_metadata() {
    let f = Fixture::new();
    let w = f
        .ok(
            "write",
            json!({"path":"nested/deep/a.txt","content":"  hé 🐱 `$value`\n"}),
        )
        .await;
    assert_eq!(w["created"], true);
    assert!(
        f.edit_err("nested/deep/a.txt", "  he\u{301} 🐱", "wrong")
            .await
            .contains("no exact match")
    );
    f.ok(
        "edit",
        json!({
            "path":"nested/deep/a.txt",
            "old_string":"🐱 `$value`",
            "new_string":"🐶 `${other}`"
        }),
    )
    .await;
    assert_eq!(f.rf("nested/deep/a.txt"), "  hé 🐶 `${other}`\n".as_bytes());

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("outside.txt");
    fs::write(&target, "old").unwrap();
    for p in [json!(target), json!("../escape.txt")] {
        let e = f.err("write", json!({"path":p,"content":"new"})).await;
        assert!(e.contains("workspace-relative") || e.contains("escapes workspace"));
    }
    assert_eq!(fs::read(target).unwrap(), b"old");

    let ro = f.registry(true);
    assert!(ro.get("read").is_some() && ro.get("edit").is_none() && ro.get("write").is_none());
    let arg = json!({"path":"nested/deep/a.txt","old_string":"a","new_string":"b"});
    let direct = f
        .registry(false)
        .get("edit")
        .unwrap()
        .invoke(crate::test_support::ctx(&f.session), arg)
        .await
        .unwrap_err()
        .to_string();
    assert!(direct.contains("dispatcher"));

    f.wf("original.txt", "before");
    f.ok(
        "edit",
        json!({"path":"original.txt","old_string":"before","new_string":"after"}),
    )
    .await;
    f.ok(
        "write",
        json!({"path":"original.txt","content":"overwritten"}),
    )
    .await;
    let first_turn = f.store.messages(&f.session).unwrap()[0].id.clone();
    assert!(
        rewind_session(&f.store, f.root.path(), &f.session, &first_turn)
            .unwrap_err()
            .to_string()
            .contains("only the last message")
    );
    let latest = f
        .store
        .messages(&f.session)
        .unwrap()
        .into_iter()
        .rfind(bubblepaw_core::is_typed_user)
        .unwrap()
        .id;
    let rw = rewind_session(&f.store, f.root.path(), &f.session, &latest).unwrap();
    assert!(
        rw.conflicts.is_empty()
            && rw.restored == ["original.txt"]
            && f.rf("original.txt") == b"after"
    );

    let rec = bubblepaw_core::CheckpointRecord {
        id: "file-checkpoint-v1/00000000000000000001/000000",
        patch_index: 99,
        boundary_seq: 0,
        metadata: "invalid",
    };
    f.store.write_checkpoint(&f.session, rec, b"", &[]).unwrap();
    assert!(
        f.edit_err("original.txt", "after", "new")
            .await
            .contains("invalid file checkpoint metadata")
            && f.rf("original.txt") == b"after"
    );
}
