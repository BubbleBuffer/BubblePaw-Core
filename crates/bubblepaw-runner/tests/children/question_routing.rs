//! Actual CodeMode question routing through recursive worker wake bindings.
use crate::common::{js_call, js_config, make_repl, owner_ctx, ro_profile, sid, text_resp};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, MessageOrigin, ModelRequest, ModelResponse, Provider, Role, Store,
    StreamCallback, ToolRegistry,
};
use bubblepaw_runner::{
    agent_handles::{register_agent_handles, register_agent_handles_weak},
    agents::{AgentRegistry, AgentTools},
    config::Agents,
    question::QuestionTools,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

const Q: &str = "Which answer belongs to my immediate parent?";
const A: &str = "Answered by the immediate parent";

struct Script {
    store: Store,
    root: String,
    reqs: Mutex<Vec<ModelRequest>>,
    ask: Notify,
    woke: Notify,
    answer: Notify,
}
#[async_trait]
impl Provider for Script {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let session = self.store.session(&req.session_id)?;
        self.reqs.lock().unwrap().push(req.clone());
        if session.id == self.root {
            bail!("a descendant question escaped its direct parent");
        }
        let direct = session.parent_session_id.as_deref() == Some(self.root.as_str());
        let has_tool = req.messages.iter().any(|m| m.role == Role::Tool);
        let answered = req
            .messages
            .iter()
            .any(|m| m.tool_call_id.is_some() && m.text().contains("\"answered\":true"));
        let waking = req.messages.iter().any(|m| {
            m.origin == Some(MessageOrigin::Generated)
                && m.text().contains("waiting_for_answer")
                && m.text().contains(Q)
        });
        let code = match (direct, has_tool, waking, answered) {
            (true, false, _, _) => Some("return await tools.agent({task:'leaf-question'})".into()),
            (true, true, false, _) => None,
            (true, true, true, false) => {
                let leaf = self
                    .store
                    .list_sessions()?
                    .into_iter()
                    .find(|c| c.parent_session_id.as_deref() == Some(session.id.as_str()))
                    .unwrap();
                assert!(
                    req.messages
                        .iter()
                        .any(|m| m.origin == Some(MessageOrigin::Generated)
                            && m.text().contains(&leaf.id))
                );
                self.woke.notify_one();
                self.answer.notified().await;
                Some(format!(
                    "return await tools.agent_send({{sessionId:{},text:{}}})",
                    json!(leaf.id),
                    json!(A)
                ))
            }
            (true, true, true, true) => None,
            (false, false, _, _) => {
                self.ask.notified().await;
                Some(format!(
                    "return await tools.question({{text:{},options:['parent answer']}})",
                    json!(Q)
                ))
            }
            (false, true, _, _) => {
                assert!(
                    req.messages
                        .iter()
                        .any(|m| m.role == Role::Tool && m.text().contains(A))
                );
                None
            }
        };
        Ok(match code {
            Some(c) => js_call(&c),
            None => text_resp(if direct {
                "parent finished"
            } else {
                "leaf finished"
            }),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn descendant_and_worker_questions_wake_only_idle_direct_parent() -> Result<()> {
    let (dir, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let root_id = store.create_session("question ancestor")?.id;
    let repl = make_repl(dir.path())?;
    let script = Arc::new(Script {
        store: store.clone(),
        root: root_id.clone(),
        reqs: Mutex::default(),
        ask: Notify::new(),
        woke: Notify::new(),
        answer: Notify::new(),
    });
    let cfg = Agents {
        auto_wake: false,
        wake_debounce_ms: 5,
        ..Default::default()
    };
    let agents = AgentTools::new_recursive(
        store.clone(),
        cfg,
        Arc::new(AgentRegistry::default()),
        Some(repl.clone()),
        None,
        |mgr| {
            let mut tools = ToolRegistry::new();
            mgr.register_weak(&mut tools)?;
            register_agent_handles_weak(&mut tools, mgr)?;
            let questions = Arc::new(QuestionTools::new(
                store.clone(),
                mgr.wake_coordinator(),
                true,
            ));
            mgr.set_questions(questions.clone())?;
            questions.register(&mut tools)?;
            repl.register(&mut tools, &store)?;
            let h = Arc::new(Harness::new(
                store.clone(),
                script.clone(),
                tools,
                js_config(),
            ));
            Ok(vec![ro_profile("read-only", h, Some(12), None)])
        },
    )?;
    let wake = agents.wake_coordinator();
    let mut rtools = ToolRegistry::new();
    agents.register(&mut rtools)?;
    register_agent_handles(&mut rtools, agents.clone())?;
    repl.register(&mut rtools, &store)?;
    let root = Arc::new(Harness::new(
        store.clone(),
        script.clone(),
        rtools,
        js_config(),
    ));
    let (_reg, _drv) = (wake.register_harness(root.clone()), wake.start_driver());
    let root_ctx = owner_ctx(&root_id);
    let mut prof = agents.profile("read-only").unwrap().clone();
    prof.name = "internal-question-parent".into();
    let parent = agents.start_worker(&root_ctx, prof, json!({"task": "parent-task"}))?;
    let pid = sid(&parent);
    assert_eq!(
        agents.wait(&root_id, pid, Some(3_000)).await?["status"],
        "completed"
    );
    let leaf = store
        .list_sessions()?
        .into_iter()
        .find(|s| s.parent_session_id.as_deref() == Some(pid))
        .unwrap();
    assert!(store.session(pid)?.hidden && leaf.hidden && store.runs(&root_id)?.is_empty());

    script.ask.notify_one();
    tokio::time::timeout(Duration::from_secs(3), script.woke.notified()).await?;
    assert!(store.runs(pid)?.len() == 2 && store.runs(&root_id)?.is_empty());
    assert!(
        agents
            .send(&root_ctx, json!({"sessionId": leaf.id, "text": "no"}))
            .is_err()
    );
    let st = agents.status(pid, &json!({"sessionId": leaf.id}))?;
    assert!(st["status"] == "waiting_for_answer" && st["question"]["text"] == Q);
    script.answer.notify_one();
    assert_eq!(
        agents.wait(&root_id, pid, Some(3_000)).await?["status"],
        "completed"
    );
    assert_eq!(
        agents.wait(pid, &leaf.id, Some(3_000)).await?["status"],
        "completed"
    );
    assert!(store.runs(&leaf.id)?.len() == 1 && store.runs(&root_id)?.is_empty());
    assert!(
        wake.take_reminders(&root_id, "question:").is_empty()
            && agents.take_reminders(&root_id).is_empty()
    );
    assert!(
        store
            .messages(&root_id)?
            .iter()
            .all(|m| !m.text().contains(Q))
    );
    {
        let reqs = script.reqs.lock().unwrap();
        assert_eq!(reqs.iter().filter(|r| r.session_id == pid).count(), 4);
        assert_eq!(reqs.iter().filter(|r| r.session_id == leaf.id).count(), 2);
    }
    agents.shutdown().await?;
    repl.shutdown().await;
    root.shutdown(Duration::from_secs(2)).await
}
