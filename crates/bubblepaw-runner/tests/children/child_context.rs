//! Scripted host acceptance for isolated children through LiveConfig,
//! child_agent_host_live and worktree adapters.
use crate::common::{CodeScript, git, git_commit, js_config, make_repl, owner_ctx, sid};
use anyhow::{Result, ensure};
use bubblepaw_core::{HarnessConfig, Role, Store, ToolRegistry};
use bubblepaw_mcp::McpHost;
use bubblepaw_runner::{
    agent_handles::register_agent_handles,
    agents::{AgentRegistry, AgentTools},
    codemode::CodeMode,
    config::{EffectiveConfig, LoadOptions},
    live_config::LiveConfig,
    profiles::child_agent_host_live,
    provider::LiveProviderConfig,
    register_native_tools_with_exec,
    tools::ProcessTools,
    worktrees,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::eventually::eventually;
#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;

struct Host {
    store: Store,
    script: Arc<CodeScript>,
    live: Arc<LiveConfig>,
    agents: Arc<AgentTools>,
    repl: Arc<CodeMode>,
    processes: Arc<ProcessTools>,
    mcp: Arc<McpHost>,
}
impl Host {
    async fn start(dir: &Path, repo: &Path, extra: &str) -> Result<Self> {
        let cfg_text = format!(
            "[model]\nmain='demo/first'\n[approvals]\nconfirm='allow'\n[roles]\nsummary='main'\napprover='main'\n{extra}"
        );
        let file = dir.join("config").join("config.toml");
        write_file(&file, &cfg_text)?;
        let effective = EffectiveConfig::load(LoadOptions {
            workspace: repo.to_owned(),
            home: None,
            custom_file: Some(file),
            env: vec![],
            cli: vec![],
        })?;
        let settings = effective.settings()?;
        let data = dir.join("data");
        let store = Store::open_data_dir(data.clone())?;
        let mut tools = ToolRegistry::new();
        let processes = register_native_tools_with_exec(
            &mut tools,
            repo,
            false,
            settings.exec.clone(),
            data,
            &store,
        )?;
        let mcp = Arc::new(McpHost::start(&settings.mcp, repo).await);
        let providers = Arc::new(LiveProviderConfig::new(effective.clone())?);
        let live = LiveConfig::new(
            effective,
            providers.clone(),
            mcp.clone(),
            processes.clone(),
            store.clone(),
        )?;
        let repl = make_repl(repo)?;
        let script = Arc::new(CodeScript::default());
        let mut harness = HarnessConfig {
            model: "demo/first".into(),
            ..js_config()
        };
        live.configure_harness(&mut harness);
        let agents = child_agent_host_live(
            store.clone(),
            script.clone(),
            &tools,
            &repl,
            &harness,
            repo,
            true,
            None,
            settings.agents,
            Arc::new(AgentRegistry::default()),
            processes.clone(),
            providers,
        )?;
        agents.register(&mut tools)?;
        register_agent_handles(&mut tools, agents.clone())?;
        repl.register(&mut tools, &store)?;
        live.bind(tools, &agents)?;
        Ok(Self {
            store,
            script,
            live,
            agents,
            repl,
            processes,
            mcp,
        })
    }
    async fn stop(&self) -> Result<()> {
        self.agents.shutdown().await?;
        self.repl.shutdown().await;
        self.processes.shutdown().await;
        self.mcp.shutdown(Duration::from_secs(2)).await;
        Ok(())
    }
    fn spawn(&self, owner: &str, code: &str) -> Result<String> {
        let req = json!({"task": json!({"code": code}).to_string(), "profile": "workspace", "worktree": true});
        Ok(sid(&self.agents.start(&owner_ctx(owner), req)?).to_owned())
    }
    async fn finish(&self, owner: &str, child: &str) -> Result<()> {
        let r = self.agents.wait(owner, child, Some(30_000)).await?;
        let ok = self.store.messages(child)?.into_iter().all(|m| !m.is_error);
        ensure!(r["status"] == "completed" && ok, "child failed: {r}");
        Ok(())
    }
    fn result(&self, session: &str) -> Result<Value> {
        let msg = self
            .store
            .messages(session)?
            .into_iter()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        Ok(serde_json::from_str(
            msg.text().split("\n[---]\n").next().unwrap(),
        )?)
    }
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    Ok(std::fs::write(path, text)?)
}
fn skill(name: &str, desc: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {desc}\n---\n{body}\n")
}
fn initialize(repo: &Path) -> Result<()> {
    std::fs::create_dir_all(repo)?;
    git(repo, &["init", "-q"])?;
    write_file(&repo.join("base.txt"), "committed\n")?;
    write_file(
        &repo.join(".agents/skills/committed-skill/SKILL.md"),
        &skill(
            "committed-skill",
            "COMMITTED-SKILL-DESCRIPTION",
            "COMMITTED-BODY",
        ),
    )?;
    git_commit(repo, &["."], "initial")
}
fn hash(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |h, b| (h * 31 + u64::from(*b)) % 2_147_483_647)
}
const OUTCOME: &str = "const outcome=async f=>{try{return {ok:true,value:await f()};}catch(e){return {ok:false,error:String(e)};}};";

#[tokio::test]
async fn isolated_children_keep_skills_external_resources_and_owned_spills() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (repo, data) = (dir.path().join("repo"), dir.path().join("data"));
    initialize(&repo)?;
    let head = git(&repo, &["rev-parse", "HEAD"])?;
    write_file(
        &repo.join(".agents/skills/committed-skill/SKILL.md"),
        &skill("committed-skill", "DIRTY-REPLACEMENT-DESCRIPTION", "DIRTY"),
    )?;
    write_file(
        &repo.join(".agents/skills/dirty-only/SKILL.md"),
        &skill("dirty-only", "DIRTY-ONLY-DESCRIPTION", "DIRTY"),
    )?;
    let ext = dir.path().join("external");
    write_file(
        &ext.join("external-skill/SKILL.md"),
        &skill(
            "external-skill",
            "EXTERNAL-DESCRIPTION",
            "EXTERNAL-BODY-TOKEN",
        ),
    )?;
    write_file(
        &ext.join("external-skill/helper.txt"),
        "EXTERNAL-HELPER-TOKEN\n",
    )?;
    let toml_ext = toml::Value::String(ext.to_string_lossy().into_owned()).to_string();
    let host = Host::start(
        dir.path(),
        &repo,
        &format!("[agents]\nauto_wake=false\n[skills]\ndirs=[{toml_ext}]\n"),
    )
    .await?;
    assert!(host.live.registry().get("exec").is_some());
    let owner = host.store.create_session("parent")?.id;
    let body = json!(ext.join("external-skill/SKILL.md")).to_string();
    let helper = json!(ext.join("external-skill/helper.txt")).to_string();

    let child = host.spawn(&owner, &work_code("child", &body, &helper, dir.path()))?;
    host.finish(&owner, &child).await?;
    let child_path = worktrees::get(&host.store, &child)?.unwrap().path;
    let prompt = host
        .script
        .1
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.session_id == child)
        .unwrap()
        .system_prompt
        .clone();
    assert!(
        prompt.contains("COMMITTED-SKILL-DESCRIPTION") && prompt.contains("EXTERNAL-DESCRIPTION")
    );
    assert!(
        !prompt.contains("DIRTY-REPLACEMENT-DESCRIPTION")
            && !prompt.contains("DIRTY-ONLY-DESCRIPTION")
    );
    let val = host.result(&child)?;
    let path = PathBuf::from(val["exec"]["path"].as_str().unwrap());
    let full = std::fs::read(&path)?;
    assert!(val["tag"] == "child" && val["external"] == json!({"body": true, "helper": true}));
    assert!(path.starts_with(data.canonicalize()?.join("spill").join(&child)));
    assert_eq!(val["exec"]["bytes"].as_u64(), Some(full.len() as u64));
    assert_eq!(val["exec"]["hash"].as_u64(), Some(hash(&full)));
    assert!(val["exec"]["pages"].as_u64().unwrap() > 1);
    let lines: Vec<_> = String::from_utf8(full)?
        .lines()
        .filter(|l| l.starts_with("line-"))
        .map(str::to_owned)
        .collect();
    assert!(
        lines.len() == 20_000
            && lines[0] == "line-00000 payload"
            && lines[19_999] == "line-19999 payload"
    );
    assert_eq!(
        std::fs::read_to_string(child_path.join("cwd-child.txt"))?,
        "cwd-child.txt"
    );

    let probe_code = format!(
        "{OUTCOME} const read=await outcome(()=>tools.read({{path:{}}})); return {{read}};",
        json!(path)
    );
    let sibling = host.spawn(&owner, &probe_code)?;
    host.finish(&owner, &sibling).await?;
    let probe = host.result(&sibling)?;
    let err = probe["read"]["error"].as_str().unwrap_or("");
    assert!(probe["read"]["ok"] == false && err.contains("outside this chat"));
    assert!(!repo.join("cwd-child.txt").exists() && git(&repo, &["rev-parse", "HEAD"])? == head);
    host.stop().await
}

#[path = "child_context/exec.rs"]
mod exec;
#[path = "child_context/process_lifetime.rs"]
mod process_lifetime;
use exec::{long_command, quick_command, work_code};
