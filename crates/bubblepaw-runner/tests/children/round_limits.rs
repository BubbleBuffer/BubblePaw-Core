//! Scripted providers only; no network/model calls.
use crate::common::{SyncProvider, js_call, js_config, make_repl, owner_ctx, sid};
use anyhow::Result;
use bubblepaw_core::{HarnessConfig, ModelRequest, ModelResponse, Role, Store, ToolRegistry};
use bubblepaw_runner::{
    agents::AgentTools, net::WebConfig, profiles::workspace_profiles,
    research::research_profile_with_tools,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[tokio::test]
async fn child_paths_inherit_optional_limits_and_reattach_refreshes_saved_policy() -> Result<()> {
    let counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let seen = counts.clone();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        *seen
            .lock()
            .unwrap()
            .entry(req.session_id.clone())
            .or_default() += 1;
        let round = req
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != Role::User)
            .filter(|m| m.role == Role::Tool)
            .count();
        Ok(if round < 14 {
            js_call("return 'next round';")
        } else {
            ModelResponse {
                text: "finished".into(),
                ..Default::default()
            }
        })
    }));

    let (root, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let repl = make_repl(root.path())?;
    let mk = |max_rounds| {
        let hcfg = HarnessConfig {
            max_rounds,
            ..js_config()
        };
        workspace_profiles(
            store.clone(),
            provider.clone(),
            &ToolRegistry::new(),
            &repl,
            &hcfg,
            root.path(),
            false,
        )
    };
    let cfg = HarnessConfig {
        max_rounds: Some(2),
        ..js_config()
    };
    let mut profiles = mk(Some(2))?;
    profiles.push(research_profile_with_tools(
        store.clone(),
        provider.clone(),
        &ToolRegistry::new(),
        &repl,
        &cfg,
        &WebConfig::default(),
    )?);
    assert!(
        profiles
            .iter()
            .all(|p| p.max_rounds == Some(2) && p.harness.max_rounds() == Some(2))
    );
    let mgr = AgentTools::from_profiles(store.clone(), profiles.clone())?;
    let ctx = owner_ctx(&store.create_session("parent")?.id);
    for p in [&profiles[0], profiles.last().unwrap()] {
        let id = sid(&mgr.start(&ctx, json!({"profile": p.name, "task": "fourteen"}))?).to_owned();
        assert_eq!(
            mgr.wait(&ctx.session_id, &id, Some(crate::eventually::wait_ms()))
                .await?["status"],
            "failed"
        );
        assert_eq!(counts.lock().unwrap()[&id], 2);
    }
    let wid =
        sid(&mgr.start_worker(&ctx, profiles[0].clone(), json!({"task": "fourteen"}))?).to_owned();
    assert_eq!(
        mgr.wait(&ctx.session_id, &wid, None).await?["status"],
        "failed"
    );
    assert_eq!(counts.lock().unwrap()[&wid], 2);
    mgr.shutdown().await?;

    let old = AgentTools::from_profiles(store.clone(), mk(Some(12))?)?;
    let addr = sid(&old.start(&ctx, json!({"task": "fourteen"}))?).to_owned();
    assert_eq!(
        old.wait(&ctx.session_id, &addr, Some(crate::eventually::wait_ms()))
            .await?["status"],
        "failed"
    );
    assert_eq!(counts.lock().unwrap()[&addr], 12);
    let raw = store
        .attachment(&addr, "bubblepaw-agent-binding-v1")?
        .unwrap()
        .0;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw)?["max_rounds"],
        12
    );
    old.shutdown().await?;

    let reattached = AgentTools::from_profiles(store.clone(), mk(None)?)?;
    reattached.send(&ctx, json!({"sessionId": addr, "text": "more"}))?;
    assert_eq!(
        reattached
            .wait(&ctx.session_id, &addr, Some(crate::eventually::wait_ms()))
            .await?["status"],
        "completed"
    );
    assert_eq!(counts.lock().unwrap()[&addr], 27);
    reattached.shutdown().await?;
    repl.shutdown().await;
    Ok(())
}
