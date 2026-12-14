//! Native/JS execution mode dispatch, profiles, and persisted-session resume.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ExecutionMode, Harness, HarnessConfig, ModelRequest, ModelResponse,
    Provider, Role, RunOptions, Store, StreamCallback, ToolCall, ToolRegistry,
};
use bubblepaw_runner::{
    codemode::CodeMode,
    execution_mode::configure_prompts,
    profiles::workspace_profiles,
    tools::{ProcessTools, register_native_tools},
};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

struct Probe(ExecutionMode, Mutex<usize>);
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let has = |n: &str| req.tools.iter().any(|t| t.name == n);
        assert!(
            has("read") == (self.0 == ExecutionMode::Native)
                && has("js") == (self.0 == ExecutionMode::Js)
        );
        assert_eq!(
            req.system_prompt,
            if self.0 == ExecutionMode::Js {
                "JS inst"
            } else {
                "Native inst"
            }
        );
        *self.1.lock().unwrap() += 1;
        if !req.messages.last().is_some_and(|m| m.role == Role::User) {
            return Ok(ModelResponse {
                text: "finished".into(),
                ..Default::default()
            });
        }
        let (name, args) = if self.0 == ExecutionMode::Native {
            ("read", json!({"path":"sample.txt"}))
        } else {
            (
                "js",
                json!({"code":"return await tools.read({path:'sample.txt'});"}),
            )
        };
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.into(),
                arguments: args,
            }],
            ..Default::default()
        })
    }
}

struct ModeCtx {
    base: ToolRegistry,
    h: Harness,
    probe: Arc<Probe>,
    repl: Arc<CodeMode>,
    procs: Arc<ProcessTools>,
    cfg: HarnessConfig,
}
impl ModeCtx {
    fn new(ws: &Path, store: &Store, mode: ExecutionMode, exp: ExecutionMode) -> Self {
        let (mut tools, probe) = (ToolRegistry::new(), Arc::new(Probe(exp, Mutex::default())));
        let procs = register_native_tools(&mut tools, ws, false, store).unwrap();
        let base = tools.clone();
        let repl = crate::test_support::codemode(ws, &mut tools, store);
        let mut cfg = HarnessConfig {
            execution_mode: mode,
            ..Default::default()
        };
        configure_prompts(
            &mut cfg,
            store.clone(),
            "Native inst".into(),
            "JS inst".into(),
        );
        let h = Harness::new(store.clone(), probe.clone(), tools, cfg.clone());
        Self {
            base,
            h,
            probe,
            repl,
            procs,
            cfg,
        }
    }
    async fn shutdown(self) {
        self.repl.shutdown().await;
        self.procs.shutdown().await;
    }
}

#[tokio::test]
async fn native_modes_profiles_and_js_chat_resume_under_native_default() -> Result<()> {
    let (root, mem) = (tempfile::tempdir()?, Store::in_memory()?);
    let data = root.path().join("data");
    std::fs::write(root.path().join("sample.txt"), "native and js\n")?;
    assert_eq!(
        HarnessConfig::default().execution_mode,
        ExecutionMode::Native
    );

    let sid = mem.create_session("native")?.id;
    let ctx = ModeCtx::new(
        root.path(),
        &mem,
        ExecutionMode::Native,
        ExecutionMode::Native,
    );
    let defs = ctx
        .h
        .effective_tool_definitions(&sid, &RunOptions::default())?;
    assert!(
        !defs.iter().any(|t| t.name == "js")
            && defs.iter().all(|t| !t.description.contains("tools."))
    );
    assert_eq!(
        ctx.h
            .prompt(&sid, "read it", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    let tool = crate::test_support::last_tool(&mem, &sid);
    assert!(
        !tool.is_error && tool.text() == "native and js\n" && mem.pending_effects(&sid)?.is_empty()
    );
    let rej = ctx
        .h
        .call_tool(
            &sid,
            "js",
            json!({"code":"return 1;"}),
            RunOptions::default(),
            CancellationToken::new(),
        )
        .await?;
    assert!(rej.is_error && rej.text_has("Unknown tool"));

    let p_prov = Arc::new(Probe(ExecutionMode::Native, Mutex::default()));
    let profiles = workspace_profiles(
        mem.clone(),
        p_prov,
        &ctx.base,
        &ctx.repl,
        &ctx.cfg,
        root.path(),
        true,
    )?;
    assert_eq!(profiles.len(), 2);
    for p in &profiles {
        let psid = mem.create_session(&p.name)?.id;
        let pdefs = p
            .harness
            .effective_tool_definitions(&psid, &RunOptions::default())?;
        assert!(!pdefs.iter().any(|t| t.name == "js") && pdefs.iter().any(|t| t.name == "read"));
        assert_eq!(
            pdefs.iter().any(|t| t.name == "write"),
            p.name == "workspace"
        );
    }
    ctx.shutdown().await;

    let session = {
        let store = Store::open_data_dir(&data)?;
        let sid = store.create_session("JS before")?.id;
        let jc = ModeCtx::new(root.path(), &store, ExecutionMode::Js, ExecutionMode::Js);
        let jdefs =
            jc.h.effective_tool_definitions(&sid, &RunOptions::default())?;
        assert!(
            jdefs.len() == 1
                && jdefs[0].name == "js"
                && jdefs[0].description.contains("tools.read(")
        );
        assert_eq!(
            jc.h.prompt(&sid, "before", RunOptions::default())
                .await?
                .status,
            "completed"
        );
        jc.shutdown().await;
        sid
    };
    let store = Store::open_data_dir(&data)?;
    let rc = ModeCtx::new(
        root.path(),
        &store,
        ExecutionMode::Native,
        ExecutionMode::Js,
    );
    assert_eq!(
        rc.h.effective_tool_definitions(&session, &RunOptions::default())?
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>(),
        ["js"]
    );
    let run =
        rc.h.prompt(&session, "after", RunOptions::default())
            .await?;
    assert!(
        run.status == "completed"
            && run.text.as_deref() == Some("finished")
            && *rc.probe.1.lock().unwrap() == 2
    );
    assert!(
        store
            .messages(&session)?
            .iter()
            .filter(|m| m.role == Role::Tool)
            .all(|m| !m.is_error)
    );
    rc.shutdown().await;
    Ok(())
}
