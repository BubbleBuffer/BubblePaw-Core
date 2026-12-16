use super::*;
use anyhow::Result;
use bubblepaw_core::{CancellationToken, HarnessConfig, RunOptions, ToolContext, ToolRegistry};

fn fixture() -> Result<(tempfile::TempDir, HostCtx, String)> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let id = store
        .create_session_with_workspace("fixture", root.path())?
        .id;
    let ctx = HostCtx::for_store(store, root.path());
    Ok((root, ctx, id))
}
async fn call(ctx: &HostCtx, method: &str, params: Value) -> Result<Value> {
    Ok(dispatch(ctx, Profile::Full, method, params).await?)
}

#[tokio::test]
async fn descriptors_gate_every_mutation_before_decoding_and_advertise_methods() -> Result<()> {
    let (_root, ctx, _id) = fixture()?;
    let initialized = call(&ctx, "initialize", json!({})).await?;
    for method in METHODS {
        assert!(
            initialized["features"]
                .as_array()
                .unwrap()
                .contains(&json!(method.name)),
            "{}",
            method.name
        );
        if method.profile > Profile::Read {
            let error = dispatch(&ctx, Profile::Read, method.name, Value::Null)
                .await
                .unwrap_err();
            assert_eq!(
                (error.http_status(), error.rpc_code()),
                (403, -32003),
                "{}",
                method.name
            );
        }
    }
    assert_eq!(
        dispatch(&ctx, Profile::Edit, "session.delete", json!({}))
            .await
            .unwrap_err()
            .http_status(),
        403
    );
    assert_eq!(
        dispatch(
            &ctx,
            Profile::Edit,
            "host.command",
            json!({"text":"/reload"})
        )
        .await
        .unwrap_err()
        .http_status(),
        403
    );
    Ok(())
}

struct PendingProvider;
#[async_trait::async_trait]
impl bubblepaw_core::Provider for PendingProvider {
    async fn generate(
        &self,
        _request: bubblepaw_core::ModelRequest,
        _text: bubblepaw_core::StreamCallback,
        cancel: CancellationToken,
    ) -> Result<bubblepaw_core::ModelResponse> {
        cancel.cancelled().await;
        anyhow::bail!("cancelled fixture")
    }
}

#[tokio::test]
async fn session_lifecycle_subscriptions_and_cancel_cascade() -> Result<()> {
    let (_root, ctx, id) = fixture()?;
    call(&ctx, "run.start", json!({"session_id":id,"text":"hello"})).await?;
    assert_eq!(
        call(&ctx, "run.wait", json!({"session_id":id})).await?["status"],
        "completed"
    );
    let subscribed = events::subscribe(&ctx, Some(0), None)?;
    assert!(!subscribed.replay.is_empty());
    assert!(subscribed.replay.iter().all(|event| event.session_id == id));
    let mut other = ctx.clone();
    other.scope = crate::session_scope::SessionScope::default();
    assert!(events::subscribe(&other, Some(0), None)?.replay.is_empty());
    let foreign = tempfile::tempdir()?;
    let mut other = ctx.clone();
    other.read_scope = ReadScope::Workspace(foreign.path().into());
    assert_eq!(
        events::subscribe(&other, Some(0), Some(&id))
            .err()
            .unwrap()
            .http_status(),
        409
    );

    let opened = call(
        &ctx,
        "session.open",
        json!({"title":"primary","name":"ignored","parent_id":id}),
    )
    .await?;
    assert_eq!(opened["title"], "primary");
    assert_eq!(opened["parent_session_id"], id);
    let page = call(&ctx, "session.list", json!({"limit":1})).await?;
    assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
    assert!(page["next_cursor"].is_string());
    let history = call(&ctx, "session.history", json!({"session_id":id,"limit":1})).await?;
    assert_eq!(history["messages"].as_array().unwrap().len(), 1);
    assert!(history["next_seq"].is_number());
    let messages = call(&ctx, "history.messages", json!({"session_id":id,"limit":1})).await?;
    assert_eq!(messages["messages"].as_array().unwrap().len(), 1);
    assert_eq!(messages["has_more"], true);
    assert!(messages["messages"][0]["content"].is_array());
    assert!(
        call(&ctx, "context.structure", json!({"session_id":id}))
            .await?
            .is_object()
    );
    assert_eq!(
        call(&ctx, "todo.list", json!({"session_id":id})).await?,
        json!([])
    );
    let fork = call(
        &ctx,
        "session.fork",
        json!({"session_id":id,"title":"fork"}),
    )
    .await?;
    assert_ne!(fork["id"], id);
    assert_eq!(
        call(&ctx, "host.command", json!({"text":"ordinary input"})).await?,
        Value::Null
    );
    assert_eq!(
        call(&ctx, "host.command", json!({"text":"/rename title"})).await?,
        json!({"needs_session":true})
    );

    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let parent = store.create_session_with_workspace("parent", root.path())?;
    let provider = Arc::new(PendingProvider);
    let parent_harness = Arc::new(Harness::new(
        store.clone(),
        provider.clone(),
        Default::default(),
        Default::default(),
    ));
    let child_harness = Harness::new(
        store.clone(),
        provider,
        Default::default(),
        Default::default(),
    );
    let agents = Arc::new(crate::agents::AgentTools::new(
        store.clone(),
        child_harness,
        None,
    ));
    let wake = agents.wake_coordinator();
    let questions = Arc::new(crate::question::QuestionTools::new(
        store.clone(),
        wake.clone(),
        true,
    ));
    let mut pctx = HostCtx::new(parent_harness, store.clone(), root.path());
    pctx.agents = Some(agents.clone());
    pctx.questions = Some(questions);
    pctx.wake = Some(wake);
    let admitted = call(
        &pctx,
        "run.start",
        json!({"session_id":parent.id,"text":"wait"}),
    )
    .await?;
    let run = admitted["id"].as_str().unwrap();
    let child = agents.start(
        &ToolContext {
            session_id: parent.id.clone(),
            run_id: run.into(),
            invocation_id: "fixture-child".into(),
            cancellation: CancellationToken::new(),
            extensions: Default::default(),
        },
        json!({"task":"wait"}),
    )?;
    store.update_host_state(&parent.id, run, "question", |_| {
        Ok(json!({"id":"pending-question","status":"pending","text":"answer?","options":[],"run_id":run,"parent_session_id":null}))
    })?;
    assert_eq!(
        call(&pctx, "run.cancel", json!({"session_id":parent.id})).await?["requested"],
        true
    );
    assert_eq!(
        store.host_state(&parent.id, "question")?.unwrap()["status"],
        "cancelled"
    );
    let child_result = agents
        .wait(&parent.id, child["handle"].as_str().unwrap(), Some(2000))
        .await?;
    assert_eq!(child_result["status"], "cancelled");
    assert_eq!(
        call(&pctx, "run.wait", json!({"session_id":parent.id})).await?["status"],
        "cancelled"
    );
    agents.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn delete_cancels_owned_processes_and_preserves_another_sessions_job() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let session = store.create_session_with_workspace("delete", root.path())?;
    let other = store.create_session_with_workspace("other", root.path())?;
    let mut registry = ToolRegistry::new();
    let processes = crate::tools::register_native_tools(&mut registry, root.path(), false, &store)?;
    let harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(crate::provider::ScriptedProvider::new("")),
        registry,
        HarnessConfig {
            approval: bubblepaw_core::ApprovalPolicy {
                confirm: bubblepaw_core::ApprovalMode::Allow,
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    #[cfg(windows)]
    let command = "ping -n 31 127.0.0.1 >nul";
    #[cfg(not(windows))]
    let command = "sleep 30";
    for id in [&session.id, &other.id] {
        let reply = harness
            .call_tool(
                id,
                "exec",
                json!({"command":command,"yieldMs":0,"timeoutMs":60000}),
                RunOptions::default(),
                CancellationToken::new(),
            )
            .await?;
        assert!(!reply.is_error, "{}", reply.body());
    }
    let receipt = store
        .runs(&session.id)?
        .last()
        .cloned()
        .expect("completed tool run");
    let mut ctx = HostCtx::new(harness, store.clone(), root.path());
    ctx.processes = Some(processes.clone());
    assert_eq!(
        processes.jobs(&session.id)?["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    call(&ctx, "session.delete", json!({"session_id":session.id})).await?;
    assert!(store.session(&session.id).is_err());
    assert!(
        processes.jobs(&session.id)?["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        processes.jobs(&other.id)?["jobs"].as_array().unwrap().len(),
        1
    );

    // Observe the same coordinator that the table reaches through ProcessTools.
    // The callback records delivery without trying to recreate the deleted chat.
    let wake = processes.wake_coordinator();
    wake.configure(true, std::time::Duration::ZERO);
    let (delivered, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
    let registration = wake.register_reminders(
        session.id.clone(),
        Arc::new(move |reminders| {
            delivered
                .send(reminders)
                .map_err(|_| anyhow::anyhow!("wake fixture receiver closed"))?;
            Ok(receipt.clone())
        }),
    );
    let driver = wake.start_driver();
    wake.publish(
        &session.id,
        "fixture:completion",
        "synthetic completion after delete".into(),
    );
    let suppressed =
        tokio::time::timeout(std::time::Duration::from_millis(100), deliveries.recv()).await;
    wake.user_input(&session.id);
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(2), deliveries.recv()).await;
    driver.shutdown().await;
    drop(registration);
    processes.shutdown().await;
    assert!(
        suppressed.is_err(),
        "deleted session received a completion wake"
    );
    let reminders = resumed?.expect("registered wake callback remains alive");
    assert!(
        reminders
            .iter()
            .any(|reminder| reminder.text == "synthetic completion after delete")
    );
    Ok(())
}
