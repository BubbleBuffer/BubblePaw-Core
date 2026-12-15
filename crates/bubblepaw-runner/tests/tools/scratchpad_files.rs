use anyhow::Result;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, RunOptions, Store, ToolRegistry, ToolResult,
};
use bubblepaw_runner::tools::WorkspaceTools;
use serde_json::{Value, json};
use std::{fs, sync::Arc};

struct Fixture {
    root: tempfile::TempDir,
    ws: WorkspaceTools,
    store: Store,
    session: String,
    harness: Harness,
}
impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let ws = WorkspaceTools::new(root.path())?;
        ws.prepare_scratchpads(root.path().join("host-data"))?;
        let store = Store::in_memory()?;
        let session = store.create_session("scratch files")?.id;
        let mut tools = ToolRegistry::new();
        ws.register(&mut tools, false, &store)?;
        let harness = Harness::new(
            store.clone(),
            Arc::new(crate::test_support::NoProvider),
            tools,
            HarnessConfig::default(),
        );
        Ok(Self {
            root,
            ws,
            store,
            session,
            harness,
        })
    }
    async fn call(&self, name: &str, input: Value) -> Result<ToolResult> {
        self.harness
            .call_tool(
                &self.session,
                name,
                input,
                RunOptions::default(),
                CancellationToken::new(),
            )
            .await
    }
    async fn ok(&self, name: &str, input: Value) -> String {
        let r = self.call(name, input).await.unwrap();
        assert!(!r.is_error, "{}", r.body());
        r.body().into_owned()
    }
    async fn deny(&self, name: &str, input: Value) {
        assert!(self.call(name, input).await.unwrap().is_error, "{name}");
    }
}

#[tokio::test]
async fn file_tools_scratchpads_traversal_isolation_and_links() -> Result<()> {
    let f = Fixture::new()?;
    let paths = f.ws.scratchpads(&f.store, &f.session)?;
    for root in [&paths.chat, &paths.workspace] {
        let p = root.join("nested/script.txt");
        let w: Value =
            serde_json::from_str(&f.ok("write", json!({"path":p,"content":"old\r\n"})).await)?;
        assert_eq!(w, json!({"path":p,"bytes":5,"created":true}));
        f.ok(
            "edit",
            json!({"path":p,"old_string":"old","new_string":"new"}),
        )
        .await;
        assert_eq!(f.ok("read", json!({"path":p})).await, "new\r\n");
    }
    assert!(
        f.store
            .checkpoint_records_page(&f.session, None, 100)?
            .is_empty()
    );
    f.ok("write", json!({"path":"workspace.txt","content":"ws"}))
        .await;
    assert_eq!(
        f.store
            .checkpoint_records_page(&f.session, None, 100)?
            .len(),
        1
    );

    let other = f.store.create_session("another")?;
    let other_p = f.ws.scratchpads(&f.store, &other.id)?;
    fs::write(other_p.chat.join("private.txt"), "private")?;
    f.deny("read", json!({"path":other_p.chat.join("private.txt")}))
        .await;
    f.deny("read", json!({"path":paths.chat.join("../outside.txt")}))
        .await;

    fs::write(f.root.path().join("target.txt"), "original")?;
    for pad in [&paths.chat, &paths.workspace] {
        let escape = pad.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(f.root.path(), &escape)?;
        #[cfg(windows)]
        {
            let plain =
                |p: &std::path::Path| p.to_string_lossy().trim_start_matches(r"\\?\").to_owned();
            assert!(
                std::process::Command::new("cmd.exe")
                    .args(["/d", "/c", "mklink", "/J"])
                    .arg(plain(&escape))
                    .arg(plain(f.root.path()))
                    .output()?
                    .status
                    .success()
            );
        }
        let esc_f = escape.join("target.txt");
        f.deny("read", json!({"path":&esc_f})).await;
        f.deny("write", json!({"path":&esc_f,"content":"x"})).await;
        f.deny(
            "edit",
            json!({"path":&esc_f,"old_string":"original","new_string":"x"}),
        )
        .await;
    }

    let outside = tempfile::tempdir()?;
    let out_f = outside.path().join("outside.txt");
    f.deny("write", json!({"path":&out_f,"content":"x"})).await;
    assert!(!out_f.exists() && fs::read_to_string(f.root.path().join("target.txt"))? == "original");
    Ok(())
}
