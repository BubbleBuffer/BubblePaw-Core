use crate::common::{SyncProvider, js_call, make_repl, owner_ctx, text_resp};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ExecutionMode, Harness, HarnessConfig, ModelRequest, ModelResponse,
    Provider, Role, RunOptions, Store, StreamCallback, ToolRegistry,
};
use bubblepaw_runner::{
    agent_handles::register_agent_handles,
    agents::AgentTools,
    codemode::CodeMode,
    config::Agents,
    net::{SearchBackend, WebConfig, register_fetch_search_tools_with_store},
    research::research_profile_with_tools,
    tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn base_tools(root: &Path, store: &Store, web: &WebConfig, writable: bool) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    WorkspaceTools::new(root)
        .unwrap()
        .register(&mut tools, writable, store)
        .unwrap();
    register_fetch_search_tools_with_store(&mut tools, web, store).unwrap();
    tools
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    repl: Arc<CodeMode>,
    manager: Arc<AgentTools>,
    parent: Harness,
    session: String,
}
impl Fixture {
    fn new(provider: Arc<dyn Provider>, web: WebConfig, model: Option<String>) -> Self {
        let cfg = HarnessConfig {
            execution_mode: ExecutionMode::Js,
            model: "parent/model".into(),
            ..Default::default()
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("notes.txt"),
            "Local fixture: cross-check evidence.",
        )
        .unwrap();
        let store = Store::open(root.path().join("archive.sqlite")).unwrap();
        let repl = make_repl(root.path()).unwrap();
        let mut tools = base_tools(root.path(), &store, &web, false);
        tools.show_always(["read", "search"]);
        let mut res =
            research_profile_with_tools(store.clone(), provider.clone(), &tools, &repl, &cfg, &web)
                .unwrap();
        res.model = model;
        let manager = Arc::new(
            AgentTools::from_profiles(store.clone(), vec![res])
                .unwrap()
                .with_limits(Agents {
                    max_active_per_parent: Some(2),
                    ..Default::default()
                })
                .with_repl(repl.clone()),
        );
        manager.register(&mut tools).unwrap();
        register_agent_handles(&mut tools, manager.clone()).unwrap();
        assert!(tools.get_host("research").is_none());
        repl.register(&mut tools, &store).unwrap();
        let session = store.create_session("parent").unwrap().id;
        Self {
            _root: root,
            store: store.clone(),
            repl,
            manager,
            parent: Harness::new(store, provider, tools, cfg),
            session,
        }
    }
    async fn shutdown(&self) {
        self.manager.shutdown().await.unwrap();
        self.repl.shutdown().await;
    }
}

#[tokio::test]
async fn main_model_uses_ordinary_research_child_and_follows_up_in_its_persisted_session() {
    use axum::{Json, Router, response::Html, routing::get};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (page, sc, fc) = (
        format!("{base}/page"),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (url, searches, fetches) = (page.clone(), sc.clone(), fc.clone());
    let app = Router::new()
        .route(
            "/search",
            get(move || {
                let u = url.clone();
                searches.fetch_add(1, Ordering::SeqCst);
                async move { Json(json!({"results":[{"title":"T","url":u,"content":"S"}]})) }
            }),
        )
        .route(
            "/page",
            get(move || {
                fetches.fetch_add(1, Ordering::SeqCst);
                async { Html("<p>The fixture supports the answer.</p>") }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let saved_id = Arc::new(Mutex::new(None::<String>));
    let sid_ref = saved_id.clone();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        let user_count = req.messages.iter().filter(|m| m.role == Role::User).count();
        let has_tool = req
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != Role::User)
            .any(|m| m.role == Role::Tool);
        if req.system_prompt.starts_with("Answer the assigned") {
            assert!(
                !req.messages
                    .iter()
                    .any(|m| m.text().contains("PARENT PRIVATE"))
            );
            return match (user_count, has_tool) {
                (1, false) => Ok(js_call(
                    "for(const n of ['agent','agent_send','research','write','edit','exec']) if(n in tools) throw Error(n); const notes=await tools.read({path:'notes.txt'}); const hits=await tools.web_search({query:'fixture'}); const page=await tools.web_fetch({id:hits.results[0].id}); if(!notes.content.includes('cross-check')||!page.content.includes('supports')) throw Error('bad'); return {id:page.id};",
                )),
                (1, true) => {
                    let res = req
                        .messages
                        .iter()
                        .rev()
                        .find(|m| m.role == Role::Tool)
                        .unwrap();
                    let val: Value =
                        serde_json::from_str(res.text().split("\n[---]\n").next().unwrap())?;
                    let id = val["id"].as_str().unwrap().to_owned();
                    *sid_ref.lock().unwrap() = Some(id.clone());
                    Ok(text_resp(format!("Answer [{id}].")))
                }
                (2, false) => Ok(text_resp(format!(
                    "Confirmed [{}].",
                    sid_ref.lock().unwrap().as_deref().unwrap()
                ))),
                _ => bail!("unexpected child state"),
            };
        }
        if !has_tool {
            return Ok(js_call(
                "const w=await tools.agent({profile:'research',task:'Q?'}); const f=await wait({handle:w.handle}); if(f.status!=='completed') throw Error(JSON.stringify(f)); await tools.agent_send({sessionId:w.sessionId,text:'Followup'}); const s=await wait({sessionId:w.sessionId}); if(!s.text.includes('Confirmed')) throw Error(JSON.stringify(s)); return {sessionId:w.sessionId};",
            ));
        }
        Ok(text_resp(format!(
            "Done [{}].",
            sid_ref.lock().unwrap().as_deref().unwrap()
        )))
    }));

    let web = WebConfig {
        search: vec![SearchBackend::SearxNg { url: base }],
        allow_private: true,
        ..Default::default()
    };
    let f = Fixture::new(provider, web.clone(), None);
    let run = f
        .parent
        .prompt(
            &f.session,
            "Investigate. PARENT PRIVATE stays here.",
            RunOptions::default(),
        )
        .await
        .unwrap();
    let source = saved_id.lock().unwrap().clone().unwrap();
    assert!(
        run.status == "completed"
            && run.text.as_deref() == Some(format!("Done [{source}].").as_str())
    );
    assert!(sc.load(Ordering::SeqCst) == 1 && fc.load(Ordering::SeqCst) == 1);
    let child = f
        .store
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id != f.session)
        .unwrap();
    assert!(
        child.parent_session_id.as_deref() == Some(f.session.as_str())
            && f.store.runs(&child.id).unwrap().len() == 2
    );
    assert!(
        !f.store
            .messages(&child.id)
            .unwrap()
            .iter()
            .any(|m| m.text().contains("PARENT PRIVATE"))
    );
    let db_path = f._root.path().join("archive.sqlite");
    f.shutdown().await;

    let reopened = Store::open(&db_path).unwrap();
    let rtools = base_tools(f._root.path(), &reopened, &web, true);
    let fetched = rtools
        .get_host("web_fetch")
        .unwrap()
        .invoke(owner_ctx(&f.session), json!({"id": source}))
        .await
        .unwrap();
    let body = fetched.body();
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()["source"]["url"] == page
            && fc.load(Ordering::SeqCst) == 1
    );
    server.abort();
}

struct Probe(Mutex<Vec<String>>, tokio::sync::Notify);
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let idx = self.0.lock().unwrap().len();
        self.0.lock().unwrap().push(req.model);
        if idx == 1 {
            self.1.notify_one();
            cancel.cancelled().await;
            bail!("cancelled")
        }
        Ok(text_resp("Research answer."))
    }
}

#[tokio::test]
async fn research_model_selection_limits_and_cancel() {
    let p = Arc::new(Probe(Mutex::default(), tokio::sync::Notify::new()));
    let f = Fixture::new(
        p.clone(),
        WebConfig::default(),
        Some("research-provider/model".into()),
    );
    let run_js = |s: &str| RunOptions {
        script: Some(s.into()),
        ..Default::default()
    };
    let run = f.parent.prompt(&f.session, "r", run_js("const c=await tools.agent({task:'Check',profile:'research'}); return await wait({handle:c.handle});")).await.unwrap();
    let res: Value = serde_json::from_str(run.text.as_deref().unwrap()).unwrap();
    let first_id = res["sessionId"].as_str().unwrap().to_owned();
    assert!(res["status"] == "completed" && p.0.lock().unwrap()[0] == "research-provider/model");
    assert!(
        f.manager
            .start(
                &owner_ctx(&f.session),
                json!({"task":"bad","profile":"research","access":"read-only"})
            )
            .is_err()
    );

    f.parent.start(&f.session, "p", run_js("const c=await tools.agent({task:'Hang',profile:'research'}); return await wait({handle:c.handle});")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), p.1.notified())
        .await
        .unwrap();
    f.parent.cancel(&f.session);
    assert_eq!(
        f.parent.wait_for_idle(&f.session).await.unwrap().status,
        "cancelled"
    );
    let child = f
        .store
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id != f.session && s.id != first_id)
        .unwrap();
    let ch = &f.manager.profile("research").unwrap().harness;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), ch.wait_for_idle(&child.id))
            .await
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
    f.shutdown().await;
}
