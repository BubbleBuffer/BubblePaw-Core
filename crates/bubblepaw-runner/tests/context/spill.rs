//! Scripted model and real local transport only; no live model calls.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, Role,
    RunOptions, Store, StreamCallback, Tool, ToolCall, ToolContext, ToolDefinition, ToolRegistry,
    ToolResult,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore, codemode::CodeMode, config::ExecConfig,
    register_native_tools_with_exec, spill::SpillStore, tools::ProcessTools,
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

struct Cells;
#[async_trait]
impl Provider for Cells {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        if let Some(msg) = request.messages.last().filter(|m| m.role == Role::User)
            && let Ok(arguments) = serde_json::from_str::<Value>(&msg.text())
        {
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: "js".into(),
                    arguments,
                }],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text: "complete".into(),
            ..Default::default()
        })
    }
}

struct Large(Arc<String>);
#[async_trait]
impl Tool for Large {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "large".into(),
            description: "Fixture large native result".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::text(self.0.as_str()))
    }
}

struct Fixture {
    workspace: tempfile::TempDir,
    data: tempfile::TempDir,
    store: Store,
    session: String,
    harness: Harness,
    mode: Arc<CodeMode>,
    processes: Arc<ProcessTools>,
}

impl Fixture {
    fn new(large: String) -> Self {
        Self::with_exec(large, ExecConfig::default())
    }

    fn with_exec(large: String, exec: ExecConfig) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = Store::open_data_dir(data.path()).unwrap();
        let session = store.create_session("spill").unwrap().id;
        let mut registry = ToolRegistry::new();
        let processes = register_native_tools_with_exec(
            &mut registry,
            workspace.path(),
            false,
            exec,
            data.path(),
            &store,
        )
        .unwrap();
        registry
            .register_host(Arc::new(Large(Arc::new(large))))
            .unwrap();
        let artifacts =
            Arc::new(ArtifactStore::new(workspace.path(), data.path().join("artifacts")).unwrap());
        let mode = Arc::new(CodeMode::new(workspace.path().to_owned(), artifacts).unwrap());
        mode.register(&mut registry, &store).unwrap();
        let harness = Harness::new(
            store.clone(),
            Arc::new(Cells),
            registry,
            HarnessConfig {
                execution_mode: bubblepaw_core::ExecutionMode::Js,
                ..Default::default()
            },
        );
        Self {
            workspace,
            data,
            store,
            session,
            harness,
            mode,
            processes,
        }
    }

    async fn cell_for(&self, session: &str, code: &str) -> ToolResult {
        self.harness
            .prompt(
                session,
                json!({"code":code}).to_string(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        let msg = self
            .store
            .messages(session)
            .unwrap()
            .into_iter()
            .rev()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        ToolResult {
            content: msg.content,
            is_error: msg.is_error,
            details: None,
            terminate: false,
            pending: false,
        }
    }

    async fn cell(&self, code: &str) -> Value {
        let result = self.cell_for(&self.session, code).await;
        assert!(!result.is_error, "{}", result.body());
        serde_json::from_str(result.body().split("\n[---]\n").next().unwrap()).unwrap()
    }

    async fn shutdown(&self) {
        self.mode.shutdown().await;
        self.processes.shutdown().await;
    }
}

#[tokio::test]
async fn tool_and_exec_outputs_spill_bounded_and_isolate_chats_and_symlinks() {
    let full = (0..10_000)
        .map(|i| format!("line-{i:05} full native payload\n"))
        .collect::<String>();
    let fixture = Fixture::new(full.clone());
    let result = fixture.cell("return await tools.large({});").await;
    assert_eq!(result["truncated"], true);
    let preview = result["preview"].as_str().unwrap();
    assert!(preview.contains("line-00000") && preview.contains("line-09999"));
    let path = result["fullOutput"]["path"].as_str().unwrap();
    assert!(Path::new(path).is_absolute());
    assert!(
        Path::new(path).starts_with(
            fixture
                .data
                .path()
                .canonicalize()
                .unwrap()
                .join("spill")
                .join(&fixture.session)
        )
    );
    let saved = std::fs::read_to_string(path).unwrap();
    assert_eq!(serde_json::from_str::<String>(&saved).unwrap(), full);
    assert_eq!(result["fullOutput"]["bytes"], saved.len());

    let read = fixture
        .cell(&format!(
            "return await tools.read({{path:{},startLine:1,lineCount:1}});",
            json!(path)
        ))
        .await;
    assert_eq!(read["truncated"], true);
    assert!(saved.starts_with(read["content"].as_str().unwrap()));

    let other = fixture.store.create_session("other").unwrap().id;
    let rejected = fixture
        .cell_for(
            &other,
            &format!("return await tools.read({{path:{}}});", json!(path)),
        )
        .await;
    assert!(rejected.is_error && rejected.text_has("outside this chat"));
    let traversal = Path::new(path)
        .parent()
        .unwrap()
        .join("..")
        .join(&fixture.session)
        .join(Path::new(path).file_name().unwrap());
    assert!(
        fixture
            .cell_for(
                &other,
                &format!("return await tools.read({{path:{}}});", json!(traversal)),
            )
            .await
            .is_error
    );
    assert!(
        fixture
            .cell_for(
                &fixture.session,
                &format!(
                    "return await tools.search({{path:{}}});",
                    json!(Path::new(path).parent().unwrap())
                ),
            )
            .await
            .is_error
    );

    let big_js = fixture
        .cell("state.keep=42; return {body:'x'.repeat(1200000),tail:'complete'};")
        .await;
    let big_raw = std::fs::read_to_string(big_js["fullOutput"]["path"].as_str().unwrap()).unwrap();
    let big_val: Value = serde_json::from_str(big_raw.split("\n[---]\n").next().unwrap()).unwrap();
    assert_eq!(big_val["body"].as_str().unwrap().len(), 1_200_000);
    assert_eq!(big_val["tail"], "complete");
    assert_eq!(fixture.cell("return state.keep;").await, 42);
    assert!(!fixture.workspace.path().join(".run/js-output").exists());

    let spills = SpillStore::new(fixture.data.path()).unwrap();
    let over_8m = "payload line\n".repeat(750_000);
    assert!(over_8m.len() > 8 * 1024 * 1024);
    let big_ref = spills.save(&fixture.session, &over_8m).unwrap();
    let range = fixture
        .cell(&format!(
            "return await tools.read({{path:{},startLine:749999,lineCount:2}});",
            big_ref["path"]
        ))
        .await;
    assert_eq!(range["content"], "payload line\npayload line\n");
    assert_eq!(range["totalLines"], 750_000);
    assert_eq!(range["truncated"], false);

    #[cfg(unix)]
    {
        let own = spills.save(&fixture.session, "own").unwrap();
        let foreign = spills.save(&other, "private").unwrap();
        let link = Path::new(own["path"].as_str().unwrap())
            .parent()
            .unwrap()
            .join("escape.txt");
        std::os::unix::fs::symlink(foreign["path"].as_str().unwrap(), &link).unwrap();
        assert!(
            fixture
                .cell_for(
                    &fixture.session,
                    &format!("return await tools.read({{path:{}}});", json!(link)),
                )
                .await
                .is_error
        );
        let ws_link = fixture.workspace.path().join("foreign.txt");
        std::os::unix::fs::symlink(foreign["path"].as_str().unwrap(), &ws_link).unwrap();
        assert!(
            fixture
                .cell_for(
                    &fixture.session,
                    "return await tools.read({path:'foreign.txt'});",
                )
                .await
                .is_error
        );

        let cmd = "awk 'BEGIN { for(i=0;i<20000;i++) printf \"line-%05d payload\\n\",i }'";
        let exec = fixture
            .cell(&format!(
                "return await tools.exec({{command:{}}});",
                json!(cmd)
            ))
            .await;
        assert_eq!(exec["status"], "exited");
        let diag = exec["diagnostic"].as_str().unwrap();
        assert!(
            diag.contains("complete decoded output") && !diag.contains("Capture is incomplete")
        );
        let epath = exec["fullOutput"]["path"].as_str().unwrap();
        let efull = std::fs::read_to_string(epath).unwrap();
        let stdout = efull
            .split_once("[stdout]\n")
            .unwrap()
            .1
            .split_once("\n[stderr]\n")
            .unwrap()
            .0;
        let expected = (0..20_000)
            .map(|i| format!("line-{i:05} payload\n"))
            .collect::<String>();
        assert_eq!(stdout, expected);
        assert_eq!(exec["fullOutput"]["bytes"], efull.len());
        let tail = fixture
            .cell(&format!(
                "return await tools.read({{path:{},startLine:20002,lineCount:3}});",
                json!(epath)
            ))
            .await;
        assert!(
            tail["content"]
                .as_str()
                .unwrap()
                .contains("line-19999 payload")
        );
        let polled = fixture
            .cell(&format!(
                "return await tools.poll({{handle:{}}});",
                exec["handle"]
            ))
            .await;
        assert_eq!(polled["fullOutput"], exec["fullOutput"]);
        assert_eq!(std::fs::read_to_string(epath).unwrap(), efull);

        let cap = Fixture::with_exec(
            String::new(),
            ExecConfig {
                max_output_bytes: 4096,
                ..Default::default()
            },
        );
        let trunc = cap
            .cell(
                "return await tools.exec({command:\"awk 'BEGIN \
                 {for(i=0;i<10000;i++)print \\\"payload line\\\"}'\"});",
            )
            .await;
        assert_eq!(trunc["status"], "exited");
        assert!(trunc.get("fullOutput").is_none());
        assert!(
            trunc["fullOutputError"]
                .as_str()
                .unwrap()
                .contains("capture limit")
        );
        assert!(
            trunc["diagnostic"]
                .as_str()
                .unwrap()
                .contains("Capture is incomplete")
        );
        cap.shutdown().await;
    }
    fixture.shutdown().await;
}

#[test]
fn spill_retention_evicts_per_chat_without_sqlite_writes_and_deletes_on_session_delete() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open_data_dir(data.path()).unwrap();
    let session = store.create_session("retention").unwrap();
    let other = store.create_session("retained").unwrap();
    let capped = SpillStore::with_chat_limit(data.path(), 150_000).unwrap();
    let before = store.storage_stats().unwrap();
    let first = capped.save(&session.id, &"a".repeat(70_000)).unwrap();
    let second = capped.save(&session.id, &"b".repeat(70_000)).unwrap();
    let separate = capped.save(&other.id, &"z".repeat(140_000)).unwrap();
    let third = capped.save(&session.id, &"c".repeat(70_000)).unwrap();
    let after = store.storage_stats().unwrap();
    assert!(!Path::new(first["path"].as_str().unwrap()).exists());
    for kept in [&second, &third, &separate] {
        assert!(Path::new(kept["path"].as_str().unwrap()).exists());
    }
    assert_eq!(after.transaction_count, before.transaction_count);
    assert_eq!(after.database_bytes, before.database_bytes);
    assert_eq!(after.wal_bytes, before.wal_bytes);
    assert!(capped.save(&session.id, &"x".repeat(150_001)).is_err());

    let data2 = tempfile::tempdir().unwrap();
    let spills = SpillStore::new(data2.path()).unwrap();
    let (del_id, keep_id, child_id, del_out, child_out, keep_out);
    {
        let s = Store::open_data_dir(data2.path()).unwrap();
        del_id = s.create_session("delete").unwrap().id;
        keep_id = s.create_session("keep").unwrap().id;
        child_id = s
            .create_session_with_visibility("hidden", Default::default(), Some(&del_id), true)
            .unwrap()
            .id;
        del_out = spills.save(&del_id, "one").unwrap();
        child_out = spills.save(&child_id, "child output").unwrap();
        keep_out = spills.save(&keep_id, "two").unwrap();
        assert!(s.archive_chat(&del_id).unwrap());
        assert!(Path::new(del_out["path"].as_str().unwrap()).exists());
        assert!(Path::new(child_out["path"].as_str().unwrap()).exists());
    }
    let reopened = Store::open_data_dir(data2.path()).unwrap();
    spills.attach(&reopened);
    reopened.delete_session(&del_id).unwrap();
    assert!(!Path::new(del_out["path"].as_str().unwrap()).exists());
    assert!(!Path::new(child_out["path"].as_str().unwrap()).exists());
    assert!(reopened.session(&child_id).is_err());
    assert!(Path::new(keep_out["path"].as_str().unwrap()).exists());
    assert!(reopened.session(&keep_id).is_ok());

    for through_code_mode in [false, true] {
        let reg_data = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let s = Store::open_data_dir(reg_data.path()).unwrap();
        let sid = s.create_session("spilled").unwrap().id;
        let saved = SpillStore::new(reg_data.path())
            .unwrap()
            .save(&sid, "output")
            .unwrap();
        let mut tools = ToolRegistry::new();
        if through_code_mode {
            let artifacts =
                ArtifactStore::new(root.path(), reg_data.path().join("artifacts")).unwrap();
            let mode =
                Arc::new(CodeMode::new(root.path().to_owned(), Arc::new(artifacts)).unwrap());
            mode.register(&mut tools, &s).unwrap();
        } else {
            register_native_tools_with_exec(
                &mut tools,
                root.path(),
                false,
                ExecConfig::default(),
                reg_data.path(),
                &s,
            )
            .unwrap();
        }
        s.delete_session(&sid).unwrap();
        assert!(!Path::new(saved["path"].as_str().unwrap()).exists());
    }
}
