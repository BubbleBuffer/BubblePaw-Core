//! Section owners, toolsets, and MCP deferral: runtime edits reach subscribers without restart.
use super::*;

#[path = "config_set.rs"]
mod config_set;

#[tokio::test]
async fn live_restart_sections_and_toolsets_follow_ownership() {
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let extra = "[toolsets.looker]\ntools=['category:files','web_fetch']\n";
    let f = Fixture::new(&config(extra)).await;
    let hub = f.providers.hub();
    let (mut sub, mut ctx, mut mcp) = (f.providers.subscribe(), hub.context(), hub.mcp());

    let edited = config(extra).replace("demo/first", "alternate/second")
        + "[providers.alternate]\nkind='scripted'\n[context]\nwindow_tokens=64000\n[mcp.servers.later]\ncommand='unused'\nenabled=false\n[web]\nuser_agent='probe'\n";
    f.write(&edited);
    let r = f.live.reload(None).await;
    assert!(
        r.applied
            && !r.restart_needed
            && sub.borrow_and_update().settings.main_model == "alternate/second"
    );
    assert!(
        ctx.borrow_and_update().window_tokens == Some(64000)
            && mcp.borrow_and_update().servers.contains_key("later")
            && hub.web().user_agent == "probe"
    );

    let setup = config_set::setup(&f);
    assert!(
        !setup
            .config_set("agent.toolset", Some(&json!("looker")))
            .await
            .unwrap()
            .reload
            .unwrap()
            .restart_needed
    );
    let main = f.live.main_registry();
    assert!(
        main.get("read").is_some()
            && main.get("exec").is_none()
            && main.is_unavailable("exec")
            && f.live.registry().get("exec").is_some()
    );
    assert!(
        setup
            .config_set("agent.toolset", Some(&json!("missing")))
            .await
            .is_err()
    );

    f.write(&config(&format!(
        "[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['echo','pid']\n"
    )));
    f.live.reload(None).await;
    let reg = f.live.registry();
    assert!(
        reg.is_deferred("mcp__late__echo")
            && !reg
                .with_execution_mode(ExecutionMode::Native)
                .definitions()
                .iter()
                .any(|t| t.name.starts_with("mcp__"))
    );

    f.write(&config(&format!("[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['echo','pid']\ndefer=false\n")));
    let report = f.live.reload(None).await;
    let reg = f.live.registry();
    assert!(
        report.applied
            && !reg.is_deferred("mcp__late__echo")
            && reg
                .with_execution_mode(ExecutionMode::Native)
                .definitions()
                .iter()
                .any(|t| t.name == "mcp__late__echo")
    );
    assert!(
        report
            .changed
            .iter()
            .any(|c| c.contains("visibility settings updated"))
            && !report.changed.iter().any(|c| c.contains("restarted"))
    );

    f.write(&config(&format!("[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['*']\nexclude_tools=['echo']\n")));
    f.code("filtered", "const n=(await tools.$list()).map(t=>t.name); if(n.includes('mcp__late__echo')||!n.includes('mcp__late__fail')) throw Error('filter'); return await tools.mcp__late__pid({});");
    f.turn("filtered").await;
    assert!(
        f.live.registry().get("mcp__late__echo").is_none()
            && f.notices().iter().any(|n| n.contains("− mcp__late__echo"))
    );
    f.shutdown().await;
}
