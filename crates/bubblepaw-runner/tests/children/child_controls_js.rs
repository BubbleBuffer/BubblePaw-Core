//! Scripted model-facing JS child budget/tool control acceptance.
use crate::common::{CounterTool, SyncProvider, js_call, js_config, last_tool_json, make_repl};
use anyhow::Result;
use bubblepaw_core::{
    Approval, Harness, MessageOrigin, ModelRequest, ModelResponse, Role, RunOptions, Store,
    ToolRegistry,
};
use bubblepaw_runner::{agent_handles::register_agent_handles, agents::AgentTools};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_js_parallel_native_calls_share_budget_and_reject_before_invocation() -> Result<()> {
    let (dir, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let parent_id = store.create_session("model-facing child controls")?.id;
    let reads = Arc::new(AtomicUsize::new(0));
    let reqs = Arc::new(Mutex::new(Vec::<ModelRequest>::new()));
    let seen = reqs.clone();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        let idx = req
            .messages
            .iter()
            .rposition(|m| m.role == Role::User && m.origin != Some(MessageOrigin::Generated))
            .unwrap();
        let input = req.messages[idx].text().into_owned();
        let answered = req.messages[idx + 1..].iter().any(|m| m.role == Role::Tool);
        seen.lock().unwrap().push(req.clone());
        if let Some(code) = input.strip_prefix("PARENT CELL:") {
            if !answered {
                assert!(req.tools.len() == 1 && req.tools[0].description.contains("tools.agent("));
                return Ok(js_call(code));
            }
            return Ok(ModelResponse {
                text: "parent finished".into(),
                ..Default::default()
            });
        }
        assert!(input.contains("control:batch"));
        if !answered {
            return Ok(js_call(
                "return await Promise.all(['a','b','c','d'].map(async path=>{try{return {ok:true,...await tools.read({path})};}catch(error){return {ok:false,error:String(error)};}}));",
            ));
        }
        let res = req.messages[idx + 1..]
            .iter()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        assert!(!req.tools.is_empty() && res.text().ends_with("0 tool calls left"));
        let batch: Value =
            serde_json::from_str(res.text().split("\n\n0 tool calls left").next().unwrap())?;
        let arr = batch.as_array().unwrap();
        let rej: Vec<_> = arr.iter().filter(|v| v["ok"] == false).collect();
        assert!(arr.iter().filter(|v| v["ok"] == true).count() == 2 && rej.len() == 2);
        assert!(
            rej.iter()
                .all(|v| v["error"].as_str().unwrap().contains("budget exhausted"))
        );
        Ok(ModelResponse {
            text: "answer from two permitted reads".into(),
            ..Default::default()
        })
    }));

    let mut tools = ToolRegistry::new();
    tools.show_always(bubblepaw_runner::tools::ALWAYS_SHOWN_TOOLS.iter().copied());
    tools.register_host(Arc::new(CounterTool {
        name: "read",
        approval: Approval::None,
        calls: reads.clone(),
    }))?;
    let repl = make_repl(dir.path())?;
    let mut ctools = tools.read_only();
    repl.register(&mut ctools, &store)?;
    let cfg = js_config();
    let ch = Harness::new(store.clone(), provider.clone(), ctools, cfg.clone());
    let agents = Arc::new(AgentTools::new(store.clone(), ch, None).with_repl(repl.clone()));
    agents.register(&mut tools)?;
    register_agent_handles(&mut tools, agents.clone())?;
    repl.register(&mut tools, &store)?;
    let harness = Harness::new(store.clone(), provider, tools, cfg);

    let cell = "PARENT CELL:const child=await tools.agent({task:'control:batch',max_tool_calls:3,timeout:10000}); return await wait({handle:child.handle});";
    let run = tokio::time::timeout(
        Duration::from_secs(10),
        harness.prompt(&parent_id, cell, RunOptions::default()),
    )
    .await??;
    assert!(run.status == "completed" && store.pending_effects(&parent_id)?.is_empty());
    let res = last_tool_json(&store, &parent_id)?;
    assert!(
        res["status"] == "completed"
            && res["text"] == "answer from two permitted reads"
            && reads.load(Ordering::SeqCst) == 2
    );
    {
        let guard = reqs.lock().unwrap();
        let creqs: Vec<_> = guard.iter().filter(|r| r.session_id != parent_id).collect();
        assert!(
            creqs.len() == 2
                && creqs[0]
                    .messages
                    .iter()
                    .any(|m| m.text().contains("You have 3 tool calls"))
        );
        assert!(!creqs[1].tools.is_empty() && creqs[1].disabled_tools.is_empty());
        assert_eq!(
            serde_json::to_value(&creqs[1].tools)?,
            serde_json::to_value(&creqs[0].tools)?
        );
    }
    agents.shutdown().await?;
    repl.shutdown().await;
    Ok(())
}
