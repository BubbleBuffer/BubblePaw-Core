//! Scripted worktree acceptance through the real runner JS/file/process adapters.
use crate::common::{CodeScript, git, git_commit, js_config, make_repl, owner_ctx, sid};
use anyhow::{Result, ensure};
use bubblepaw_core::{Store, ToolRegistry};
use bubblepaw_runner::{
    agents::{AgentRegistry, AgentTools},
    codemode::CodeMode,
    config::Agents,
    profiles::child_agent_host,
    tools::{ProcessTools, register_native_tools},
    worktrees,
};
use serde_json::json;
use std::{path::Path, sync::Arc};

struct Host {
    store: Store,
    agents: Arc<AgentTools>,
    repl: Arc<CodeMode>,
    processes: Arc<ProcessTools>,
}
impl Host {
    fn new(store: &Store, ws: &Path) -> Result<Self> {
        let mut tools = ToolRegistry::new();
        let processes = register_native_tools(&mut tools, ws, false, store)?;
        let repl = make_repl(store.data_dir().unwrap())?;
        let agents = child_agent_host(
            store.clone(),
            Arc::new(CodeScript::default()),
            &tools,
            &repl,
            &js_config(),
            ws,
            true,
            None,
            Agents {
                auto_wake: false,
                ..Default::default()
            },
            Arc::new(AgentRegistry::default()),
            processes.clone(),
        )?;
        Ok(Self {
            store: store.clone(),
            agents,
            repl,
            processes,
        })
    }
    async fn stop(&self) -> Result<()> {
        self.agents.shutdown().await?;
        self.repl.shutdown().await;
        self.processes.shutdown().await;
        Ok(())
    }
    async fn wait(&self, owner: &str, child: &str) -> Result<()> {
        let r = self
            .agents
            .wait(owner, child, Some(crate::eventually::wait_ms()))
            .await?;
        let msgs = self.store.messages(child)?;
        ensure!(
            r["status"] == "completed" && msgs.iter().all(|m| !m.is_error),
            "child failed: {r}"
        );
        Ok(())
    }
}
fn task(code: &str) -> String {
    json!({"code": code}).to_string()
}
fn wf(path: &str, val: &str) -> String {
    format!(
        "await tools.write({});",
        json!({"path": path, "content": format!("{val}\n")})
    )
}
fn init_repo(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    git(path, &["init", "-q"])?;
    std::fs::write(path.join("base.txt"), "committed parent evidence\n")?;
    git_commit(path, &["base.txt"], "initial")
}

#[cfg(windows)]
const WRITE_EXEC: &str = "<nul set /p=owned child process>exec.txt& cmd /c exit 0";
#[cfg(not(windows))]
const WRITE_EXEC: &str = "printf 'owned child process' > exec.txt";
#[cfg(windows)]
const WRITE_RESTORED: &str = "<nul set /p=restored command>restored-exec.txt& cmd /c exit 0";
#[cfg(not(windows))]
const WRITE_RESTORED: &str = "printf 'restored command' > restored-exec.txt";

#[tokio::test]
async fn isolated_js_tools_nested_heads_and_inherited_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    init_repo(&repo)?;
    let orig_head = git(&repo, &["rev-parse", "HEAD"])?;
    std::fs::write(repo.join("parent-dirty.txt"), "uncommitted")?;
    let store = Store::open_data_dir(dir.path().join("data"))?;
    let owner = store.create_session("parent")?.id;
    let host = Host::new(&store, &repo)?;
    let init = format!(
        "const ev=await tools.read({{path:'base.txt'}}); if(!JSON.stringify(ev).includes('committed parent evidence')) throw Error('wrong'); {} const ch=await tools.edit({{path:'isolated.txt',old_string:'child write',new_string:'child edited'}}); if(ch.replacements!==1) throw Error('edit'); await tools.exec({{command:{}}}); return ev;",
        wf("isolated.txt", "child write"),
        json!(WRITE_EXEC)
    );
    let child = host.agents.start(
        &owner_ctx(&owner),
        json!({"task": task(&init), "profile": "workspace", "worktree": true}),
    )?;
    let cid = sid(&child);
    host.wait(&owner, cid).await?;
    let info = worktrees::get(&store, cid)?.unwrap();
    assert!(child["workspace"] == info.path.to_str().unwrap() && child["branch"] == info.branch);
    assert_eq!(git(&info.path, &["rev-parse", "HEAD"])?, orig_head);
    assert_eq!(
        std::fs::read_to_string(info.path.join("isolated.txt"))?,
        "child edited\n"
    );
    assert_eq!(
        std::fs::read_to_string(info.path.join("exec.txt"))?,
        "owned child process"
    );
    assert!(!info.path.join("parent-dirty.txt").exists() && !repo.join("isolated.txt").exists());

    git_commit(&info.path, &["isolated.txt", "exec.txt"], "child changes")?;
    let child_head = git(&info.path, &["rev-parse", "HEAD"])?;
    assert_ne!(child_head, orig_head);
    let gc_code = format!(
        "{} return await tools.read({{path:'isolated.txt'}});",
        wf("grandchild.txt", "own gc")
    );
    let inh_code = format!(
        "{} return await tools.read({{path:'isolated.txt'}});",
        wf("inherited.txt", "shared")
    );
    let spawn = format!(
        "return {{isolated: await tools.agent({}), inherited: await tools.agent({})}};",
        json!({"task":task(&gc_code),"profile":"workspace","worktree":true}),
        json!({"task":task(&inh_code),"profile":"workspace","worktree":false})
    );
    host.agents.send(
        &owner_ctx(&owner),
        json!({"sessionId": cid, "text": task(&spawn)}),
    )?;
    host.wait(&owner, cid).await?;
    let descs: Vec<_> = store
        .list_sessions()?
        .into_iter()
        .filter(|s| s.parent_session_id.as_deref() == Some(cid))
        .collect();
    assert_eq!(descs.len(), 2);
    for s in descs {
        host.wait(cid, &s.id).await?;
        if let Some(gc) = worktrees::get(&store, &s.id)? {
            assert!(
                git(&gc.path, &["rev-parse", "HEAD"])? == child_head
                    && gc.parent_workspace == info.path
            );
            assert!(!info.path.join("grandchild.txt").exists());
        } else {
            assert_eq!(worktrees::workspace(&store, &s.id, &repo)?, info.path);
            assert_eq!(
                host.agents.status(cid, &json!({"sessionId": s.id}))?["branch"],
                info.branch
            );
        }
    }
    assert!(info.path.join("inherited.txt").exists() && !repo.join("inherited.txt").exists());
    host.stop().await
}

#[tokio::test]
async fn non_git_and_data_dir_inside_repo_reject_before_child_execution() -> Result<()> {
    for (is_git, inner, expected) in [(false, false, "git"), (true, true, "outside")] {
        let dir = tempfile::tempdir()?;
        let ws = dir.path().join("workspace");
        if is_git {
            init_repo(&ws)?;
        } else {
            std::fs::create_dir(&ws)?;
        }
        let store = Store::open_data_dir(if inner {
            ws.join("data")
        } else {
            dir.path().join("data")
        })?;
        let owner = store.create_session("parent")?.id;
        let host = Host::new(&store, &ws)?;
        let req = json!({"task": task("return 'x';"), "profile": "workspace", "worktree": true});
        let err = host.agents.start(&owner_ctx(&owner), req).unwrap_err();
        assert!(err.to_string().contains(expected) && store.runs(&owner)?.is_empty());
        if is_git {
            assert!(git(&ws, &["branch", "--list", "bp/*"])?.is_empty());
        }
        host.stop().await?;
    }
    Ok(())
}

#[test]
fn archived_dirty_grandchild_keeps_its_clean_parent_worktree_and_branch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    init_repo(&repo)?;
    let store = Store::open_data_dir(dir.path().join("data"))?;
    let root = store.create_session("parent")?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let p_wt = worktrees::create(&store, &repo, &child.id)?;
    let gc = store.create_session_with_parent("grandchild", Default::default(), Some(&child.id))?;
    let gc_wt = worktrees::create(&store, &p_wt.path, &gc.id)?;
    std::fs::write(gc_wt.path.join("unfinished.txt"), "retained")?;
    let (archived, reports) = worktrees::archive_chat(&store, &root.id)?;
    assert!(
        archived
            && reports.len() == 2
            && reports
                .iter()
                .all(|r| r.status == worktrees::CleanupStatus::Retained)
    );
    assert!(gc_wt.path.join("unfinished.txt").exists() && p_wt.path.join(".git").exists());
    assert_eq!(
        git(
            &repo,
            &["rev-parse", &format!("refs/heads/{}", p_wt.branch)]
        )?,
        git(&repo, &["rev-parse", "HEAD"])?
    );
    assert!(
        [&root.id, &child.id, &gc.id]
            .into_iter()
            .all(|id| store.active_session_metadata(id).unwrap().is_none())
    );
    Ok(())
}

#[tokio::test]
async fn explicit_send_recreates_clean_archived_worktree_with_cached_runtime() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    init_repo(&repo)?;
    let store = Store::open_data_dir(dir.path().join("data"))?;
    let owner = store.create_session("parent")?.id;
    let host = Host::new(&store, &repo)?;
    let child = host.agents.start(&owner_ctx(&owner), json!({"task": task("return await tools.read({path:'base.txt'});"), "profile": "workspace", "worktree": true}))?;
    let cid = sid(&child);
    host.wait(&owner, cid).await?;
    let info = worktrees::get(&store, cid)?.unwrap();
    let (archived, reports) = worktrees::archive_chat(&store, &owner)?;
    assert!(
        archived
            && reports.len() == 1
            && reports[0].status == worktrees::CleanupStatus::Removed
            && !info.path.exists()
    );
    let inspector = Host::new(&store, &repo)?;
    let st = inspector
        .agents
        .status(&owner, &json!({"sessionId": cid}))?;
    assert!(st["worktreeAvailable"] == false && st["handle"].is_null());
    inspector.stop().await?;
    let resumed = format!(
        "const p=await tools.read({{path:'base.txt'}}); {} await tools.exec({{command:{}}}); return p;",
        wf("restored-patch.txt", "restored patch"),
        json!(WRITE_RESTORED)
    );
    host.agents.send(
        &owner_ctx(&owner),
        json!({"sessionId": cid, "text": task(&resumed)}),
    )?;
    host.wait(&owner, cid).await?;
    assert_eq!(
        std::fs::read_to_string(info.path.join("restored-patch.txt"))?,
        "restored patch\n"
    );
    assert_eq!(
        std::fs::read_to_string(info.path.join("restored-exec.txt"))?,
        "restored command"
    );
    assert!(
        !repo.join("restored-patch.txt").exists()
            && store.active_session_metadata(cid)?.is_some()
            && store.runs(cid)?.len() == 2
    );
    host.stop().await
}
