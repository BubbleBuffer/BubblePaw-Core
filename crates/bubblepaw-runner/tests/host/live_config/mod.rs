//! Scripted host acceptance: no model or external service requests.
use crate::common::{Sink, build_child_tools, live_stack, load_cfg};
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
async fn live_reload_applies_settings_deny_rules_read_only_and_keeps_old_on_invalid() {
    let f = Fixture::new(&config("")).await;
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let updated = config(&format!(
        "[agents]\nmax_depth=0\nauto_wake=false\n\
         [mcp.servers.fixture]\ncommand={cmd}\napproval='none'\n\
         [providers.alternate]\nkind='scripted'\n"
    ))
    .replace("demo/first", "alternate/second")
    .replace("[approvals]", "[approvals]\ndeny=['exec']");
    f.write(&updated);
    f.code(
        "changed",
        "try{await tools.exec({command:'printf x'});throw Error('allowed');}\
         catch(e){if(!String(e).includes('deny rule exec'))throw e;}\
         if(!(await tools.$list()).some(t=>t.name==='mcp__fixture__echo'))throw Error('missing');\
         return 'ok';",
    );
    f.turn("changed").await;
    assert_eq!(
        f.providers.snapshot().settings.main_model,
        "alternate/second"
    );
    assert_eq!(f.live.approval().deny, ["exec"]);
    let notices = f.notices();
    assert!(
        notices.len() == 1
            && notices[0].contains("approval deny rules")
            && notices[0].contains("+ mcp__fixture__echo")
    );
    assert!(!f.sink.0.lock().unwrap().is_empty());

    // Removing a deny rule reloads and allows the tool again.
    let undenied = config("[providers.alternate]\nkind='scripted'\n")
        .replace("demo/first", "alternate/second");
    f.write(&undenied);
    let reload = f.live.reload(None).await;
    assert!(reload.applied && !reload.restart_needed && f.live.approval().deny.is_empty());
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

    // Live read_only applies only to new sessions, while config.get reports the active state.
    let rp = |sid: &str| f.harness.request_template(sid).unwrap().system_prompt;
    assert!(rp(&f.session).ends_with("Workspace access: read/write."));
    f.write(&undenied.replace("confirm='allow'", "confirm='allow'\nread_only=true"));
    let ro = f.store.create_session("ro").unwrap().id;
    assert!(f.live.reload(None).await.applied);
    assert!(rp(&f.session).ends_with("Workspace access: read/write."));
    assert!(rp(&ro).ends_with("Workspace access: read-only (no commands or writes)."));

    let mut ctx = HostCtx::new(f.harness.clone(), f.store.clone(), f._root.path());
    (ctx.provider_config, ctx.live_config, ctx.views) = (
        Some(f.providers.clone()),
        Some(f.live.clone()),
        Some(Arc::new(Mutex::new(ServingView::new().unwrap()))),
    );
    let cur = dispatch(&ctx, Profile::Full, "config.get", json!({}))
        .await
        .unwrap();
    assert!(cur["model"] == "alternate/second" && cur["read_only"] == true);

    // Invalid disk config leaves the active config and config.get untouched and surfaces a notice.
    f.write("[exec]\nmax_output_bytes=0\n[approvals]\nconfirm='allow'\n");
    assert!(!f.live.reload(None).await.applied);
    assert_eq!(
        dispatch(&ctx, Profile::Full, "config.get", json!({}))
            .await
            .unwrap(),
        cur
    );
    f.turn("invalid").await;
    assert_eq!(f.providers.main_model(), "alternate/second");
    assert!(
        f.notices()
            .iter()
            .any(|n| n.contains("exec.max_output_bytes"))
    );
    f.shutdown().await;
}
