//! Workspace-root deletion checks use an inert exec tool; no shell is started.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, Role,
    RunOptions, Store, StreamCallback, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct RequestExec(Value);
#[async_trait]
impl Provider for RequestExec {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let tool_calls = if req.messages.last().is_some_and(|m| m.role == Role::User) {
            vec![crate::support::call("exec-once", "exec", self.0.clone())]
        } else {
            vec![]
        };
        Ok(ModelResponse {
            text: "done".into(),
            tool_calls,
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct InertExec(AtomicUsize);
#[async_trait]
impl Tool for InertExec {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "exec".into(),
            description: "Record admission without executing".into(),
            input_schema: json!({"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"}},"required":["command"]}),
            read_only: false,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("inert"))
    }
}

#[tokio::test]
async fn protected_workspace_and_worktree_roots_are_resolved_against_exec_cwd() -> Result<()> {
    let host = tempfile::tempdir()?;
    let worktree = host.path().join("worktree");
    std::fs::create_dir_all(host.path().join("child"))?;
    std::fs::create_dir_all(worktree.join("child"))?;
    let host_root = host.path().canonicalize()?;
    let worktree_root = worktree.canonicalize()?;
    let host_str = host_root.display().to_string();

    #[allow(unused_mut)]
    let mut cases = vec![
        (false, format!("rm -rf \"{host_str}\""), ".", true),
        (
            false,
            format!("Remove-Item -Recurse -Force \"{host_str}\""),
            ".",
            true,
        ),
        (false, "rm -rf ..".into(), "child", true),
        (false, "rm -rf .".into(), "child", false),
        (
            true,
            format!("rm -rf \"{}\"", worktree_root.display()),
            ".",
            true,
        ),
        (true, format!("rm -rf \"{host_str}\""), ".", true),
        (true, "rm -rf ..".into(), "child", true),
        (true, "rm -rf .".into(), "child", false),
    ];
    #[cfg(windows)]
    {
        let plain = host_str.trim_start_matches(r"\\?\").replace('\\', "/");
        let msys = format!("/{}{}", plain[..1].to_lowercase(), &plain[2..]);
        cases.push((false, format!("rm -rf '{msys}'"), ".", true));
        cases.push((false, format!("cd '{msys}' && rm -rf ."), "child", true));
        cases.push((false, format!("rm -rf '/{}'", &plain[..1]), ".", true));
    }
    for (use_worktree, command, cwd, blocked) in cases {
        let store = Store::in_memory()?;
        store.bind_workspace(host.path())?;
        let session = store.create_session("workspace checks")?;
        let tool = Arc::new(InertExec::default());
        let mut tools = ToolRegistry::new();
        tools.register(tool.clone())?;
        let resolved = worktree_root.clone();
        let config = HarnessConfig {
            workspace_resolver: use_worktree
                .then(|| Arc::new(move |_: &str| Some(resolved.clone())) as _),
            ..Default::default()
        };
        let harness = Harness::new(
            store.clone(),
            Arc::new(RequestExec(json!({"command": command, "cwd": cwd}))),
            tools,
            config,
        );
        let run = harness
            .prompt(&session.id, "inspect command", RunOptions::default())
            .await?;
        assert_eq!(run.status, "completed");
        assert_eq!(
            tool.0.load(Ordering::SeqCst),
            usize::from(!blocked),
            "{command}, cwd={cwd}"
        );
        if blocked {
            assert!(
                store
                    .messages(&session.id)?
                    .iter()
                    .any(|m| m.is_error && m.text().contains("hardline"))
            );
        }
    }
    Ok(())
}
