use crate::common::{
    SyncProvider, eventually, has_tool_after, js_call, js_config, js_host_tools, last_tool_json,
    last_user, text_resp,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextStrategy, Harness, ModelRequest, ModelResponse, Provider, Role,
    RunOptions, Store, StreamCallback, ToolRegistry, Usage,
};
use bubblepaw_runner::{
    agent_handles::register_agent_handles, agents::AgentTools, codemode::CodeMode,
    tools::ProcessTools,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

struct CellProvider;
#[async_trait]
impl Provider for CellProvider {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let (idx, text) = last_user(&req).unwrap();
        if text == "blocking child" {
            cancel.cancelled().await;
            bail!("synthetic child cancelled");
        }
        if let Some(code) = text.strip_prefix("CELL:")
            && !has_tool_after(&req, idx)
        {
            return Ok(js_call(code));
        }
        Ok(text_resp("parent settled"))
    }
}

struct ControlFixture {
    _dir: tempfile::TempDir,
    store: Store,
    session: String,
    harness: Harness,
    registry: ToolRegistry,
    agents: Arc<AgentTools>,
    repl: Arc<CodeMode>,
    processes: Arc<ProcessTools>,
}
impl ControlFixture {
    fn with_provider(
        store: Store,
        dir: tempfile::TempDir,
        session: String,
        provider: Arc<dyn Provider>,
    ) -> Result<Self> {
        let (mut registry, processes, repl) = js_host_tools(dir.path(), &store, false)?;
        let ctools = registry.read_only();
        let child_h = Harness::new(store.clone(), provider.clone(), ctools, js_config());
        let agents = Arc::new(
            AgentTools::new(store.clone(), child_h, None)
                .with_repl(repl.clone())
                .with_processes(processes.clone()),
        );
        agents.register(&mut registry)?;
        register_agent_handles(&mut registry, agents.clone())?;
        let harness = Harness::new(store.clone(), provider, registry.clone(), js_config());
        Ok(Self {
            _dir: dir,
            store,
            session,
            harness,
            registry,
            agents,
            repl,
            processes,
        })
    }
    fn new() -> Result<Self> {
        let (dir, store) = (tempfile::tempdir()?, Store::in_memory()?);
        let session = store.create_session("parent controls")?.id;
        Self::with_provider(store, dir, session, Arc::new(CellProvider))
    }
    async fn script(&self, script: String) -> Result<Value> {
        self.harness
            .prompt(
                &self.session,
                "turn",
                RunOptions {
                    script: Some(script),
                    ..Default::default()
                },
            )
            .await?;
        last_tool_json(&self.store, &self.session)
    }
    fn no_envs(&self, id: &str) -> bool {
        self.repl.status(id)["environments"]
            .as_array()
            .unwrap()
            .is_empty()
    }
    async fn close(&self) -> Result<()> {
        self.agents.shutdown().await?;
        self.repl.shutdown().await;
        self.processes.shutdown().await;
        Ok(())
    }
}

#[tokio::test]
async fn parent_repl_delegates_waits_and_publishes_child_answer_with_isolated_context() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("archive.sqlite");
    let store = Store::open(&db)?;
    std::fs::write(dir.path().join("one.txt"), "first document")?;
    let session = store
        .create_session_with_strategy("PARENT PRIVATE", ContextStrategy::Classical)?
        .id;
    let reqs = Arc::new(Mutex::new(Vec::<ModelRequest>::new()));
    let seen = reqs.clone();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        let parent = req
            .messages
            .iter()
            .any(|m| m.role == Role::User && m.text() == "parent proof");
        let has_res = req.messages.iter().any(|m| m.role == Role::Tool);
        if !parent {
            assert!(
                req.tools.len() == 1
                    && req.tools[0].name == "js"
                    && !req.tools[0].description.contains("tools.agent(")
            );
            assert!(
                !req.messages
                    .iter()
                    .any(|m| m.text().contains("PARENT PRIVATE"))
            );
            if !has_res {
                assert_eq!(req.messages.len(), 1);
            }
        }
        seen.lock().unwrap().push(req);
        if has_res {
            return Ok(ModelResponse {
                text: if parent {
                    "delegation finished"
                } else {
                    "child answer"
                }
                .into(),
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        Ok(js_call(if parent {
            "state.parent='private'; const w=await tools.agent({task:'Explain',context:[{p:'one.txt',...await tools.read({path:'one.txt'})}]}); const r=await wait({handle:w.handle}); text(r.text); return r;"
        } else {
            "if(state.parent!==undefined) throw Error('leaked'); text('child-only'); return {read:(await tools.read({path:'one.txt'})).content,hasWrite:'write' in tools,hasAgent:'agent' in tools};"
        }))
    }));
    let f = ControlFixture::with_provider(store, dir, session.clone(), provider)?;
    f.harness
        .prompt(&session, "parent proof", RunOptions::default())
        .await?;
    let res = last_tool_json(&f.store, &session)?;
    let cid = res["sessionId"].as_str().unwrap().to_owned();
    assert!(
        res["status"] == "completed"
            && res["text"] == "child answer"
            && f.store.pending_effects(&session)?.is_empty()
    );
    let pout = f.store.outputs(&session, 128)?;
    assert!(
        pout.iter().any(|o| o.output["text"] == "child answer")
            && !pout.iter().any(|o| o.output["text"] == "child-only")
    );
    assert!(
        f.store
            .outputs(&cid, 128)?
            .iter()
            .any(|o| o.output["text"] == "child-only")
            && f.no_envs(&cid)
    );
    let cs = f.store.session(&cid)?;
    assert!(
        cs.context_strategy == ContextStrategy::default()
            && cs.parent_session_id.as_deref() == Some(session.as_str())
    );
    assert_eq!(f.store.chat_path(&cid)?, f.store.chat_path(&session)?);
    {
        let guard = reqs.lock().unwrap();
        let creq = guard
            .iter()
            .find(|r| {
                r.messages.iter().any(|m| m.role == Role::Tool)
                    && !r.messages.iter().any(|m| m.text() == "parent proof")
            })
            .unwrap();
        let read: Value = serde_json::from_str(
            &creq
                .messages
                .iter()
                .find(|m| m.role == Role::Tool)
                .unwrap()
                .text(),
        )?;
        assert!(read["hasWrite"] == false && read["hasAgent"] == false);
    }
    f.close().await?;
    let reopened = Store::open(&db)?;
    assert!(reopened.runs(&cid)?[0].status == "completed" && reopened.messages(&cid)?.len() >= 2);
    Ok(())
}

#[tokio::test]
async fn child_js_heap_resets_across_turns() -> Result<()> {
    let f = ControlFixture::new()?;
    let t1 = "CELL:if(state.previous!==undefined) throw Error('inherited heap'); state.previous='first'; text('first heap'); return true;";
    let first = f
        .script(format!(
            "const c=await tools.agent({}); return await wait({{sessionId:c.sessionId}});",
            json!({"task": t1})
        ))
        .await?;
    let cid = first["sessionId"].as_str().unwrap();
    assert!(first["status"] == "completed" && f.no_envs(cid));
    let t2 = "CELL:if(state.previous!==undefined) throw Error('prior heap survived'); text('second heap'); return true;";
    let second = f
        .script(format!(
            "await tools.agent_send({}); return await wait({{sessionId:{}}});",
            json!({"sessionId": cid, "text": t2}),
            serde_json::to_string(cid)?
        ))
        .await?;
    assert!(second["status"] == "completed" && f.store.runs(cid)?.len() == 2 && f.no_envs(cid));
    f.close().await
}

#[tokio::test]
async fn explicit_host_interrupt_backgrounds_child_wait_and_parent_stop_cancels_child() -> Result<()>
{
    let f = ControlFixture::new()?;
    f.harness.start(&f.session, "CELL:state.job=await tools.agent({task:'blocking child'}); return await wait({handle:state.job.handle});", RunOptions::default())?;
    eventually(Duration::from_secs(3), || {
        f.repl.status(&f.session)["environments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["waiting"] == 1)
    })
    .await;
    let child_id = f
        .store
        .list_sessions()?
        .into_iter()
        .find(|s| s.id != f.session)
        .unwrap()
        .id;
    f.harness.steer(&f.session, "inspect")?;
    assert!(f.registry.interrupt_waits(&f.session) > 0);
    tokio::time::timeout(Duration::from_secs(3), f.harness.wait_for_idle(&f.session)).await??;
    assert!(
        f.repl.status(&f.session)["environments"][0]["status"] == "background"
            && f.store.runs(&child_id)?[0].status == "running"
    );
    assert!(f.harness.cancel(&f.session));
    tokio::time::timeout(Duration::from_secs(3), f.agents.shutdown()).await??;
    assert_eq!(f.store.runs(&child_id)?[0].status, "cancelled");
    assert_eq!(
        f.store
            .messages(&child_id)?
            .iter()
            .filter(|m| m.role == Role::User)
            .count(),
        1
    );
    assert!(f.no_envs(&child_id));
    f.close().await
}
