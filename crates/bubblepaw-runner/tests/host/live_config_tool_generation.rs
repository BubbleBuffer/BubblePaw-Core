//! Scripted live-config acceptance: registry changes append bounded notices with frozen chat prefix.
use super::live_config::{Fixture, config};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::*;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

struct NativeReloadScript {
    file: Mutex<PathBuf>,
    added: String,
    reqs: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for NativeReloadScript {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        if req.messages.len() == 1 && req.messages[0].text() == "warm" {
            return Ok(ModelResponse {
                text: "warm".into(),
                ..Default::default()
            });
        }
        let step = {
            let mut r = self.reqs.lock().unwrap();
            r.push(req);
            r.len() - 1
        };
        let (name, args) = match step {
            0 => {
                std::fs::write(&*self.file.lock().unwrap(), &self.added)?;
                ("reload", json!({}))
            }
            1 => ("tool_search", json!({"query": "select:mcp__late__echo"})),
            2 => (
                "call_tool",
                json!({"name": "mcp__late__echo", "arguments": {"text": "native late MCP proof"}}),
            ),
            3 => {
                std::fs::write(&*self.file.lock().unwrap(), config(""))?;
                ("reload", json!({}))
            }
            4 => (
                "call_tool",
                json!({"name": "mcp__late__echo", "arguments": {"text": "removed"}}),
            ),
            _ => {
                return Ok(ModelResponse {
                    text: "done".into(),
                    ..Default::default()
                });
            }
        };
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: format!("nr-{step}"),
                name: name.into(),
                arguments: args,
            }],
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn native_reload_connects_removes_mcp_with_frozen_prefix_and_single_inventory_change() {
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let added = config(&format!(
        "[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['echo']\n"
    ));
    let script = Arc::new(NativeReloadScript {
        file: Mutex::new(PathBuf::new()),
        added,
        reqs: Mutex::default(),
    });
    let f = Fixture::boot(
        tempfile::tempdir().unwrap(),
        &config(""),
        None,
        ExecutionMode::Native,
        Some(script.clone()),
    )
    .await;
    *script.file.lock().unwrap() = f.file.clone();
    let surface = || {
        let raw = f
            .store
            .chat_metadata(&f.session, &format!("tool_surface:{}", f.session))
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        (v["system_prompt"].clone(), v["declarations"].clone())
    };
    f.turn("warm").await;
    let prefix_before = surface();

    let rep = f.turn("native reload").await;
    {
        let reqs = script.reqs.lock().unwrap();
        let frozen = serde_json::to_vec(&reqs[0].tools).unwrap();
        assert!(
            reqs.len() == 6
                && reqs
                    .iter()
                    .all(|r| serde_json::to_vec(&r.tools).unwrap() == frozen
                        && r.system_prompt == reqs[0].system_prompt
                        && !r
                            .tools
                            .iter()
                            .any(|t| t.name == "mcp__late__echo" || t.name == "js"))
        );
        let delta = |m: &Message| -> Option<Value> {
            (m.origin == Some(MessageOrigin::Generated)
                && m.text().contains("<harness kind=\"tools_reloaded\">"))
            .then(|| serde_json::from_str(m.text().lines().find(|l| l.starts_with('{'))?).ok())
            .flatten()
        };
        assert_eq!(
            reqs[1].messages.iter().find_map(delta).unwrap()["added"],
            json!([{"name": "mcp__late__echo", "server": "late", "deferred": true}])
        );
        let dv: Value = serde_json::from_str(
            &reqs[2]
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .unwrap()
                .text(),
        )
        .unwrap();
        assert!(
            dv["tools"][0]["name"] == "mcp__late__echo"
                && dv["tools"][0]["inputSchema"]["type"] == "object"
        );
        assert!(reqs[4].messages.iter().filter_map(delta).any(|d| {
            d["removed"]
                .as_array()
                .unwrap()
                .contains(&json!("mcp__late__echo"))
        }));
    }

    let (notes, msgs) = (f.notices(), f.store.messages(&f.session).unwrap());
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::Tool && !m.is_error && m.text() == "native late MCP proof")
    );
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::Tool && m.is_error && m.text().contains("unavailable"))
    );
    assert_eq!(prefix_before, surface());
    assert!(
        notes.len() == 2
            && notes
                .iter()
                .all(|n| n.len() < 4096 && !n.contains("input_schema")),
        "{notes:?}"
    );
    assert!(f.mcp.tools().is_empty() && f.live.registry().get_host("mcp__late__echo").is_none());
    {
        let log = f.sink.0.lock().unwrap();
        let changes: Vec<_> = log
            .iter()
            .filter(|r| r.kind == "context_change" && r.scope.run_id == rep)
            .collect();
        assert!(
            changes.len() == 2
                && changes
                    .iter()
                    .all(|c| c.metrics["reason"] == "tools_reloaded"
                        && c.metrics["prefix_changed"] == false)
        );
    }
    f.shutdown().await;
}
