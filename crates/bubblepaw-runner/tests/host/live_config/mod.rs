//! Scripted host acceptance: no model or external service requests.
use crate::common::{Sink, build_child_tools, live_stack, load_cfg, wait_until};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::*;
use bubblepaw_mcp::McpHost;
use bubblepaw_runner::host_api::{HostCtx, Profile, dispatch, views::ServingView};
use bubblepaw_runner::{
    agents::AgentTools, live_config::LiveConfig, provider::LiveProviderConfig, tools::ProcessTools,
};
use serde_json::json;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

mod compaction;
mod sections;

#[derive(Default)]
pub(crate) struct Script {
    pub(crate) scripts: Mutex<HashMap<String, String>>,
    pub(crate) requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for Script {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let p = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User && m.origin != Some(MessageOrigin::Generated))
            .map(|m| m.text().into_owned())
            .unwrap_or_default();
        self.requests.lock().unwrap().push(req);
        if let Some(c) = self.scripts.lock().unwrap().remove(&p) {
            let tc = ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: "js".into(),
                arguments: json!({"code": c}),
            };
            return Ok(ModelResponse {
                tool_calls: vec![tc],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text: "fixture done".into(),
            ..Default::default()
        })
    }
}

pub(crate) struct Fixture {
    pub(crate) _root: tempfile::TempDir,
    pub(crate) file: PathBuf,
    pub(crate) store: Store,
    pub(crate) live: Arc<LiveConfig>,
    pub(crate) providers: Arc<LiveProviderConfig>,
    pub(crate) mcp: Arc<McpHost>,
    pub(crate) processes: Arc<ProcessTools>,
    pub(crate) agents: Arc<AgentTools>,
    pub(crate) harness: Arc<Harness>,
    pub(crate) script: Arc<Script>,
    pub(crate) sink: Arc<Sink>,
    pub(crate) session: String,
}

pub(crate) fn config(extra: &str) -> String {
    format!(
        "[model]\nmain='demo/first'\n[approvals]\nconfirm='allow'\n[roles]\nsummary='main'\napprover='main'\n{extra}"
    )
}

impl Fixture {
    pub(crate) async fn new(text: &str) -> Self {
        Self::boot(
            tempfile::tempdir().unwrap(),
            text,
            None,
            ExecutionMode::Js,
            None,
        )
        .await
    }
    pub(crate) async fn boot(
        root: tempfile::TempDir,
        text: &str,
        session: Option<String>,
        mode: ExecutionMode,
        custom: Option<Arc<dyn Provider>>,
    ) -> Self {
        let p = root.path();
        let file = p.join("config.toml");
        std::fs::write(&file, text).unwrap();
        let eff = load_cfg(p, &file);
        let agents_cfg = eff.settings().unwrap().agents;
        let store = Store::open_data_dir(p.join("data")).unwrap();
        let session = session.unwrap_or_else(|| store.create_session("fixture").unwrap().id);
        let mut tools = ToolRegistry::new();
        let (processes, mcp, providers, live) = live_stack(eff, p, &store, &mut tools).await;
        let (script, sink) = (Arc::new(Script::default()), Arc::new(Sink::default()));
        let provider: Arc<dyn Provider> = custom.unwrap_or_else(|| script.clone());
        let mut hc = HarnessConfig {
            execution_mode: mode,
            model: "demo/first".into(),
            observation: Some(Observation {
                sink: sink.clone(),
                mode: ObservationMode::Metadata,
                max_payload_bytes: 0,
            }),
            ..Default::default()
        };
        let (lp, sp) = (providers.clone(), provider.clone());
        hc.provider_resolver = Some(Arc::new(move || (lp.main_model(), sp.clone())));
        live.configure_harness(&mut hc);
        let (_repl, agents, tools) = build_child_tools(
            &store,
            p,
            tools,
            &hc,
            agents_cfg,
            provider.clone(),
            providers.clone(),
            processes.clone(),
        );
        live.bind(tools, &agents).unwrap();
        let harness = Arc::new(Harness::new(store.clone(), provider, live.registry(), hc));
        Self {
            _root: root,
            file,
            store,
            live,
            providers,
            mcp,
            processes,
            agents,
            harness,
            script,
            sink,
            session,
        }
    }
    pub(crate) fn write(&self, text: &str) {
        std::fs::write(&self.file, text).unwrap();
    }
    pub(crate) fn code(&self, prompt: &str, code: &str) {
        self.script
            .scripts
            .lock()
            .unwrap()
            .insert(prompt.into(), code.into());
    }
    pub(crate) async fn turn(&self, prompt: &str) -> String {
        let run = self
            .harness
            .prompt(&self.session, prompt, RunOptions::default())
            .await
            .unwrap();
        assert_eq!(run.status, "completed");
        run.id
    }
    pub(crate) async fn shutdown(&self) {
        self.agents.shutdown().await.unwrap();
        self.processes.shutdown().await;
        self.mcp.shutdown(Duration::from_secs(2)).await;
    }
    pub(crate) fn notices(&self) -> Vec<String> {
        self.store
            .messages(&self.session)
            .unwrap()
            .into_iter()
            .filter(|m| {
                m.origin == Some(MessageOrigin::Generated) && m.text().starts_with("<harness ")
            })
            .map(|m| m.text().into_owned())
            .collect()
    }
}

#[tokio::test]
async fn turn_start_applies_sections_deny_rules_and_invalid_keeps_old_config() {
    let f = Fixture::new(&config("")).await;
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    f.write(&(config(&format!("[agents]\nmax_depth=0\nauto_wake=false\n[mcp.servers.fixture]\ncommand={cmd}\napproval='none'\n")).replace("demo/first", "alternate/second").replace("[approvals]", "[approvals]\ndeny=['exec']") + "[providers.alternate]\nkind='scripted'\n"));
    f.code("changed", "try{await tools.exec({command:'printf x'});throw Error('allowed');}catch(e){if(!String(e).includes('deny rule exec'))throw e;} if(!(await tools.$list()).some(t=>t.name==='mcp__fixture__echo'))throw Error('missing');return 'ok';");
    f.turn("changed").await;
    assert!(
        f.providers.snapshot().settings.main_model == "alternate/second"
            && f.live.approval().deny == ["exec"]
    );
    let n = f.notices();
    assert!(
        n.len() == 1
            && n[0].contains("approval deny rules")
            && n[0].contains("+ mcp__fixture__echo")
    );

    f.write("[exec]\nmax_output_bytes=0\n[approvals]\nconfirm='allow'\n");
    f.turn("invalid").await;
    assert!(
        f.providers.main_model() == "alternate/second"
            && f.notices().len() == 2
            && f.notices()[1].contains("exec.max_output_bytes")
    );
    f.shutdown().await;
}

#[tokio::test]
async fn removing_a_deny_rule_reloads_and_allows_the_tool_again() {
    let f = Fixture::new(&config("").replace("[approvals]", "[approvals]\ndeny=['exec']")).await;
    f.code("denied", "try{await tools.exec({command:'printf x'});throw Error('allowed');}catch(e){if(!String(e).includes('deny rule exec'))throw e;}return 'denied';");
    f.turn("denied").await;
    assert_eq!(f.live.approval().deny, ["exec"]);

    f.write(&config(""));
    let reload = f.live.reload(None).await;
    assert!(reload.applied && !reload.restart_needed);
    assert!(f.live.approval().deny.is_empty());
    f.code(
        "allowed",
        "return await tools.exec({command:'printf allowed'});",
    );
    f.turn("allowed").await;
    assert!(
        f.store
            .messages(&f.session)
            .unwrap()
            .iter()
            .all(|m| !m.is_error)
    );
    f.shutdown().await;
}

#[tokio::test]
async fn notified_tool_list_and_skills_freeze_apply_on_turn_start() {
    let tools_file = tempfile::tempdir().unwrap();
    let tf = tools_file.path().join("tools.json");
    let def = |n: &str| json!({"name": n, "inputSchema": {"type": "object"}});
    std::fs::write(&tf, json!([def("echo"), def("gone")]).to_string()).unwrap();
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let tp = toml::Value::String(tf.to_string_lossy().into_owned());
    let f = Fixture::new(&config(&format!(
        "[mcp.servers.fixture]\ncommand={cmd}\nargs=['--tools-file',{tp}]\napproval='none'\n"
    )))
    .await;
    f.turn("read").await;
    let frozen = f.script.requests.lock().unwrap()[0].system_prompt.clone();

    std::fs::write(&tf, json!([def("echo"), def("added")]).to_string()).unwrap();
    f.code(
        "notify",
        "return await tools.mcp__fixture__echo({text:'notify',notify_tools_changed:true});",
    );
    f.turn("notify").await;
    assert!(f.live.registry().get("mcp__fixture__added").is_none());
    f.turn("refresh").await;
    let reg = f.live.registry();
    assert!(reg.get("mcp__fixture__added").is_some() && reg.get("mcp__fixture__gone").is_none());
    assert!(
        f.script
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.system_prompt == frozen)
    );
    f.shutdown().await;
}

#[tokio::test]
async fn live_reload_cursors_interrupted_refresh_and_atomic_context_views() {
    let f = Fixture::new(&config(
        "[context]\nwindow_tokens=100000\ncompact_threshold_tokens=90000\n",
    ))
    .await;
    let rp = |f: &Fixture| {
        f.harness
            .request_template(&f.session)
            .unwrap()
            .system_prompt
    };
    assert!(rp(&f).ends_with("Workspace access: read/write."));

    let mut ctx = HostCtx::new(f.harness.clone(), f.store.clone(), f._root.path());
    (ctx.provider_config, ctx.live_config, ctx.views) = (
        Some(f.providers.clone()),
        Some(f.live.clone()),
        Some(Arc::new(Mutex::new(ServingView::new().unwrap()))),
    );
    let get = |m: &'static str, p| dispatch(&ctx, Profile::Full, m, p);
    assert_eq!(
        get("session.view", json!({"session_id": f.session}))
            .await
            .unwrap()["view"]["usage"]["context"]["compaction_trigger_tokens"],
        74000
    );

    f.turn("warm").await;
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let pid = f._root.path().join("starting.pid");
    let pid_toml = toml::Value::String(pid.to_string_lossy().into_owned());
    let body = config(&format!("[providers.alt]\nkind='scripted'\n[context]\nwindow_tokens=150000\ncompact_threshold_tokens=130000\nauto_summarize=false\n[exec]\nsync_timeout_secs=7\n[mcp.servers.delayed]\ncommand={cmd}\nargs=['--initialize-delay-ms','500','--pid-file',{pid_toml}]\n")).replace("main='demo/first'", "main='alt/second'");
    f.write(&body);
    let live = f.live.clone();
    let check = tokio::spawn(async move { live.check().await });
    wait_until(Duration::from_secs(3), || pid.is_file()).await;
    check.abort();
    assert!(
        check.await.unwrap_err().is_cancelled()
            && f.live.registry().get("mcp__delayed__echo").is_none()
    );

    assert!(f.live.check().await.applied && f.live.registry().get("mcp__delayed__echo").is_some());
    assert!(
        f.live.take_reminders(&f.session)[0]
            .text
            .contains("exec updated")
    );
    f.write(&body.replace("confirm='allow'", "confirm='allow'\nread_only=true"));
    let ro = f.store.create_session("ro").unwrap().id;
    assert!(
        f.live.reload(None).await.applied
            && rp(&f).ends_with("Workspace access: read/write.")
            && f.harness
                .request_template(&ro)
                .unwrap()
                .system_prompt
                .ends_with("Workspace access: read-only (no commands or writes).")
    );
    let cur = get("config.get", json!({})).await.unwrap();
    let usage = &get("session.view", json!({"session_id": f.session}))
        .await
        .unwrap()["view"]["usage"];
    assert!(
        cur["model"] == "alt/second"
            && cur["read_only"] == true
            && usage["context"]["compaction_trigger_tokens"] == 114000
            && usage["context"]["auto_compaction_enabled"] == false
    );

    f.write(&config(
        "[context]\nwindow_tokens=16000\ncompact_threshold_tokens=110000\n",
    ));
    assert!(
        !f.live.reload(None).await.applied && get("config.get", json!({})).await.unwrap() == cur
    );
    f.shutdown().await;
}
