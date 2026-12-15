//! MCP through the real runner and a deterministic provider: no live models or servers.
use anyhow::{Result, ensure};
use bubblepaw_core::{
    ApprovalMode, Harness, HarnessConfig, Role, RunOptions, Store, ToolCall, ToolRegistry,
};
use bubblepaw_mcp::{McpHost, McpSettings};
use bubblepaw_runner::provider::{ScriptedProvider, ScriptedStep};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};

const SECRET: &str = "synthetic-mcp-test-secret";
const TOOL: &str = "mcp__fixture__echo";
const CODE: &str = "const listed = await tools.$list(); if (!listed.some(t => t.name === 'mcp__fixture__echo')) throw new Error('MCP tool missing'); try { const value = await tools.mcp__fixture__echo({text:'MCP accepted'}); text(JSON.stringify(value)); } catch (e) { text(e.message); }";

struct Fixture(tempfile::TempDir, std::path::PathBuf);
impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let config = root.path().join("config.toml");
        let mcp = json!({
            "command": env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp"),
            "args": ["--log", root.path().join("mcp.jsonl"), "--pid-file", root.path().join("mcp.pid")],
            "env_from": {"MCP_SECRET": "BUBBLEPAW_TEST_MCP_SECRET"},
            "startup_timeout_secs": 5, "call_timeout_secs": 5
        });
        let val = json!({
            "model":{"main":"fixture/direct-model"}, "agent":{"execution_mode":"js"}, "context":{"auto_summarize":false},
            "storage":{"data_dir":root.path().join("data")},
            "extensions":{"fixture":{"command":env!("CARGO_BIN_EXE_bubblepaw-fake-extension")}},
            "mcp":{"servers":{"fixture":mcp}}
        });
        fs::write(&config, toml::to_string(&val)?)?;
        Ok(Self(root, config))
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bubblepaw"));
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("BUBBLEPAW_") {
                cmd.env_remove(k);
            }
        }
        cmd.args([
            "--config",
            &self.1.to_string_lossy(),
            "--workspace",
            &self.path().to_string_lossy(),
        ]);
        cmd.env("CODEX_HOME", self.path().join("absent-codex"))
            .env("BUBBLEPAW_TEST_MCP_SECRET", SECRET);
        cmd
    }
    fn call_count(&self) -> Result<usize> {
        let s = fs::read_to_string(self.path().join("mcp.jsonl"))?;
        Ok(s.lines()
            .filter(|l| {
                serde_json::from_str::<Value>(l).unwrap()["request"]["method"] == "tools/call"
            })
            .count())
    }
    fn effects(data_dir: &Path) -> Result<Vec<String>> {
        let p = fs::read_dir(data_dir.join("chats"))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| p.extension().is_some_and(|e| e == "db"))
            .expect("db");
        let conn =
            rusqlite::Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt = conn.prepare("SELECT state FROM effects")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[test]
fn config_redacts_secrets_and_cli_runs_respect_approval() -> Result<()> {
    let f = Fixture::new()?;
    let cfg_out = f.cmd().arg("config").output()?;
    let cfg_txt = format!(
        "{}\n{}",
        String::from_utf8_lossy(&cfg_out.stdout),
        String::from_utf8_lossy(&cfg_out.stderr)
    );
    ensure!(cfg_out.status.success(), "{cfg_txt}");
    assert!(
        !cfg_txt.contains(SECRET)
            && !f.path().join("mcp.pid").exists()
            && !f.path().join("data").exists()
    );

    let approved = f
        .cmd()
        .args(["--approve-all", "--json", "run", &format!("js {CODE}")])
        .output()?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&approved.stdout),
        String::from_utf8_lossy(&approved.stderr)
    );
    ensure!(approved.status.success(), "{text}");
    assert!(text.contains("MCP accepted") && !text.contains(SECRET) && f.call_count()? == 1);
    assert_eq!(
        Fixture::effects(&f.path().join("data"))?,
        ["completed", "completed"]
    );
    #[cfg(unix)]
    {
        let pid: i32 = fs::read_to_string(f.path().join("mcp.pid"))?
            .trim()
            .parse()?;
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    }

    let f2 = Fixture::new()?;
    let denied = f2
        .cmd()
        .args(["--json", "run", &format!("js {CODE}")])
        .output()?;
    let dtext = format!(
        "{}\n{}",
        String::from_utf8_lossy(&denied.stdout),
        String::from_utf8_lossy(&denied.stderr)
    );
    ensure!(denied.status.success(), "{dtext}");
    assert!(
        dtext.contains("no client to approve; use --approve-all")
            && dtext.contains("\"state\":\"denied\"")
            && !dtext.contains(SECRET)
    );
    assert_eq!(f2.call_count()?, 0);
    Ok(())
}

#[tokio::test]
async fn scripted_provider_calls_mcp_through_js_and_keeps_the_effect_boundary() -> Result<()> {
    let f = Fixture::new()?;
    let mut mcp = toml::from_str::<toml::Value>(&fs::read_to_string(&f.1)?)?["mcp"].clone();
    mcp["servers"]["fixture"]
        .as_table_mut()
        .unwrap()
        .remove("env_from");
    let host = McpHost::start(&mcp.try_into::<McpSettings>()?, f.path()).await;
    ensure!(host.warnings().is_empty(), "{:?}", host.warnings());
    let mut tools = ToolRegistry::new();
    for tool in host.tools() {
        tools.register_host(tool)?;
    }
    let repl = crate::test_support::codemode(f.path(), &mut tools, &Store::in_memory()?);
    assert!(tools.definitions()[0].description.contains(TOOL));
    let calls = vec![ToolCall {
        id: "s".into(),
        name: "js".into(),
        arguments: json!({"code":CODE}),
    }];
    let prov = Arc::new(ScriptedProvider::with_steps(
        vec![ScriptedStep::Calls { calls }],
        "finished",
    ));
    let data = f.path().join("scripted-data");
    let store = Store::open_data_dir(&data)?;
    let session = store.create_session("MCP scripted")?;
    let mut cfg = HarnessConfig {
        execution_mode: bubblepaw_core::ExecutionMode::Js,
        ..Default::default()
    };
    cfg.approval.confirm = ApprovalMode::Allow;
    let harness = Harness::new(store.clone(), prov, tools, cfg);
    let run = harness
        .prompt(&session.id, "call MCP", RunOptions::default())
        .await?;
    ensure!(run.status == "completed", "{run:?}");
    assert!(
        store
            .messages(&session.id)?
            .iter()
            .any(|m| m.role == Role::Tool && m.text().contains("MCP accepted"))
    );
    assert!(store.pending_effects(&session.id)?.is_empty());
    assert_eq!(Fixture::effects(&data)?, ["completed", "completed"]);
    harness.shutdown(Duration::from_secs(2)).await?;
    repl.shutdown().await;
    host.shutdown(Duration::from_secs(2)).await;
    Ok(())
}
