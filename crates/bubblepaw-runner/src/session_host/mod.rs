use crate::cli_host::*;
use bubblepaw_runner::host_api::{
    HostCtx, Profile, ReadScope, approvals::deny_unattended, dispatch,
};
mod cli_run;
#[cfg(feature = "delegate")]
mod delegate;
mod dispatch_cmd;
pub mod host_context;
mod open;
#[path = "../session_prompts.rs"]
mod prompts;
mod setup;
use cli_run::{OneShot, run_session};
use dispatch_cmd::{CommandDispatch, cancel_owned_sessions, dispatch_command};
use host_context::{HostContextMode, host_context};
use open::{open_session, providers, workspace_roots};
use setup::{build_auto_approval, init_episode_services, open_trace};

/// Reason recorded on every approval a one-shot run denies without a client.
const UNATTENDED: &str = "no client to approve; use --approve-all";

pub(super) async fn execute(
    request: PreparedRequest,
    store: Store,
    host: HostLifetime,
    output: Output,
    cancellation: CancellationToken,
    mut host_mode: Option<HostContextMode>,
) -> Result<()> {
    let PreparedRequest {
        cli,
        effective,
        #[cfg(feature = "delegate")]
        delegation,
        task_prompt,
        workspace,
        data_dir,
        ..
    } = request;
    let settings = effective.settings()?;
    let usage_settings = UsageSettings::from_effective(&effective)?;
    let input_limits = InputLimits {
        prompt_chars: cli.max_prompt_chars,
        max_file_bytes: cli.max_attachment_bytes,
        max_total_bytes: cli.max_attachment_total_bytes,
        inline_tokens: cli.attachment_inline_tokens,
        ..Default::default()
    };
    input_limits.validate()?;
    if let Some(prompt) = task_prompt.as_deref() {
        input_limits.validate_prompt(prompt)?;
    }
    let scoped_request = matches!(
        cli.command,
        Command::Run { .. }
            | Command::Delegate { .. }
            | Command::Script { .. }
            | Command::Resume { .. }
    );
    let scope = host.new_scope();
    let _release_scope = scope.release_on_drop();
    if !scoped_request {
        for id in workspace_roots(&store, &workspace).await? {
            scope.adopt_idle_root(&id);
        }
    }
    let existing = match &cli.command {
        Command::Run { session, .. } | Command::Script { session, .. } => session.as_deref(),
        Command::Resume { session } => Some(session.as_str()),
        _ => None,
    };
    if let Some(session) = existing
        && let Some(bound) = store.session_workspace(session)?
    {
        ensure!(
            bound == workspace,
            "Session belongs to another workspace: {}",
            bound.display()
        );
    }
    macro_rules! diagnostic {
        ($($arg:tt)*) => { output.stderr(format!("{}\n", format_args!($($arg)*)))? };
    }
    #[cfg(feature = "net")]
    let web = settings
        .web
        .net_config_with_env(&|name| effective.environment(name))?;
    let mut tools = ToolRegistry::new();
    let processes = register_native_tools_with_exec(
        &mut tools,
        &workspace,
        false,
        settings.exec.clone(),
        &data_dir,
        &store,
    )?;
    processes.set_inherited_env(Some(effective.runtime_environment()));
    processes.set_diagnostics(output.clone());
    register_history_tools(&mut tools, store.clone())?;
    // Session commands only: the early returns above start no MCP servers.
    // Each request owns its configured servers; their tools are native capabilities.
    let options = crate::live_config::mcp_options(&effective, &data_dir);
    let mcp = Arc::new(McpHost::start_with_options(&settings.mcp, &workspace, options).await);
    for warning in mcp.warnings() {
        diagnostic!("MCP warning: {warning}");
    }
    let artifacts = Arc::new(ArtifactStore::new(&workspace, data_dir.join("artifacts"))?);
    let repl = Arc::new(CodeMode::new(workspace.clone(), artifacts.clone())?);
    let quota_host = host.quota_for(&store, &settings, &effective)?;
    let model_provider = Arc::new(
        LiveProviderConfig::new(effective.clone())?
            .with_image_store(store.clone())
            .with_quota_host(quota_host),
    );
    let settings = model_provider.snapshot().settings.clone();
    let trace = open_trace(
        &cli,
        &workspace,
        &data_dir,
        &settings,
        &input_limits,
        &output,
    )?;
    let live_config = LiveConfig::new(
        effective.clone(),
        model_provider.clone(),
        mcp.clone(),
        processes.clone(),
        store.clone(),
    )?;
    let settings = model_provider.snapshot().settings.clone();
    let roles = settings.roles.clone();
    let approval = approval_policy(&settings)?;
    // The approver stays lazy, but must also work after ask/allow -> auto edits.
    let episode_config = {
        let mut episode = episode_model_config(&settings);
        episode.roles = roles;
        episode
    };
    let notes = Arc::new(RuntimeNotes::new(repl.clone(), processes.clone()));
    // Delegate metrics read existing observation records; a user trace still gets every record.
    #[cfg(feature = "delegate")]
    let delegate_collector = delegation.is_some().then(|| {
        bubblepaw_runner::delegate::metrics::Collector::new(
            trace.as_ref().map(JsonlTrace::observation),
        )
    });
    let mut config = HarnessConfig {
        model: model_provider.main_model(),
        provider_resolver: Some({
            let live = model_provider.clone();
            Arc::new(move || live.request_binding())
        }),
        execution_mode: settings.agent.execution_mode,
        max_rounds: settings.agent.max_rounds,
        observation: {
            #[cfg(feature = "delegate")]
            {
                match &delegate_collector {
                    Some(collector) => Some(collector.observation()),
                    None => trace.as_ref().map(JsonlTrace::observation),
                }
            }
            #[cfg(not(feature = "delegate"))]
            {
                trace.as_ref().map(JsonlTrace::observation)
            }
        },
        approval,
        ..HarnessConfig::default()
    };
    config.auto_approval = Some(build_auto_approval(
        episode_config.roles.approver.clone(),
        &settings.approvals,
        &workspace,
        &model_provider,
    ));
    let context_services = init_episode_services(
        &store,
        &model_provider,
        &live_config,
        &notes,
        &settings,
        config.max_request_bytes,
        episode_config,
        trace.clone(),
        &output,
    )?;
    let episode_services = context_services.background;
    config.context = Arc::new(UsageContext::new(store.clone(), context_services.context));
    // One-shot runs have no client to answer. Children share the parent's
    // event stream (docs/session-api.md), so one subscription sees every request.
    let one_shot = scoped_request;
    live_config.configure_harness(&mut config);
    prompts::configure(&mut config, &store, &workspace, &data_dir, &settings)?;
    let wake = Arc::new(WakeCoordinator::new(
        settings.agents.auto_wake,
        Duration::from_millis(settings.agents.wake_debounce_ms),
    ));
    let questions = Arc::new(QuestionTools::new(store.clone(), wake.clone(), !one_shot));
    questions.register(&mut tools)?;
    bubblepaw_runner::todo::register(&mut tools, store.clone())?;
    processes.set_wake(wake.clone());
    let registry = Arc::new(
        AgentRegistry::default()
            .with_wake(wake)
            .with_scope(scope.clone())
            .with_output(output.clone()),
    );
    #[cfg(feature = "net")]
    let web_ref = web.as_ref();
    #[cfg(not(feature = "net"))]
    let web_ref = None;
    let agents = child_agent_host_live(
        store.clone(),
        model_provider.clone(),
        &tools,
        &repl,
        &live_config.child_harness_config(&config),
        &workspace,
        true,
        web_ref,
        settings.agents.clone(),
        registry.clone(),
        processes.clone(),
        model_provider.clone(),
    )?;
    agents.set_questions(questions.clone())?;
    notes.set_agents(&agents);
    if !scoped_request {
        agents.cleanup_workers()?;
    }
    agents.register(&mut tools)?;
    register_agent_handles(&mut tools, agents.clone())?;
    repl.register(&mut tools, &store)?;
    live_config.bind(tools, &agents)?;
    let tools = live_config.registry();
    bubblepaw_runner::execution_mode::validate_surface(&tools, config.execution_mode)?;
    let harness = Arc::new(Harness::new(
        store.clone(),
        model_provider.clone(),
        tools,
        config,
    ));
    host.register(harness.clone());
    // Attachments are one host capability: stdio, the CLI and the web share these files.
    let input_files = Arc::new(
        bubblepaw_runner::input_files::InputFiles::new(&workspace, input_limits)?
            .with_store(store.clone()),
    );
    // Preserve host metadata; config.get overlays accepted live settings.
    let launch = json!({
        "workspace": workspace.to_string_lossy(),
        "model": settings.main_model,
        "provider": selected_main_provider(&settings),
        "read_only": settings.approvals.read_only,
    });
    // One context per host: stdio, the web and the CLI all dispatch through it.
    let mut ctx = HostCtx::new(harness.clone(), store.clone(), workspace.clone());
    ctx.read_scope = ReadScope::Workspace(workspace.clone());
    ctx.scope = scope.clone();
    ctx.storage_policy = Some(settings.root_storage_policy());
    ctx.hold_admission = scoped_request;
    ctx.input_limits = input_limits;
    ctx.usage = usage_settings.clone();
    ctx.config = launch;
    ctx.providers = Some(providers(&effective, &model_provider, &live_config)?);
    ctx.provider_config = Some(model_provider.clone());
    ctx.live_config = Some(live_config.clone());
    ctx.agents = Some(agents.clone());
    ctx.repl = Some(repl.clone());
    ctx.artifacts = Some(artifacts.clone());
    ctx.input_files = Some(input_files.clone());
    ctx.processes = Some(processes.clone());
    ctx.questions = Some(questions.clone());
    // Resolved per trigger, so the episode worker sees the live prompt and tools.
    let weak_harness = Arc::downgrade(&harness);
    let episode_template: EpisodeTemplate = Arc::new(move |session: &str| {
        let harness = weak_harness.upgrade().context("Harness is shutting down")?;
        harness.request_template(session)
    });
    let episode_background = episode_services.map(|(summary, worker)| {
        let filter_store = store.clone();
        let filter_scope = scope.clone();
        EpisodeBackground::start_filtered(
            harness.subscribe(),
            store.clone(),
            summary,
            worker,
            episode_template,
            Arc::new(move |session| filter_scope.contains(&filter_store, session)),
        )
    });
    if !scoped_request {
        agents.recover_questions()?;
    }
    let unattended = one_shot
        .then(|| deny_unattended(ctx.clone(), UNATTENDED.to_owned()))
        .transpose()?;
    let resume_quota: bubblepaw_runner::quota_recovery::ResumeQuota = {
        let harness = harness.clone();
        let agents = agents.clone();
        let providers = model_provider.clone();
        let scope = scope.clone();
        Arc::new(move |wait| {
            if harness
                .store()
                .session(&wait.session_id)?
                .parent_session_id
                .is_some()
            {
                agents.resume_quota_wait(wait, approval_policy_for(&providers.hub().approvals())?)
            } else {
                bubblepaw_runner::quota_recovery::root_resume_scoped(harness.clone(), scope.clone())(
                    wait,
                )
            }
        })
    };
    let quota_recovery = if scoped_request {
        None
    } else {
        Some(
            bubblepaw_runner::quota_recovery::QuotaRecovery::start_scoped(
                harness.clone(),
                resume_quota,
                scope.clone(),
            )?,
        )
    };
    // Keep the large command variants out of the setup/cleanup future. This
    // also bounds debug-build stack moves on the Windows entry thread.
    let outcome = Box::pin(dispatch_command(CommandDispatch {
        cli: &cli,
        ctx: &ctx,
        settings: &settings,
        task_prompt: task_prompt.as_deref(),
        output: &output,
        cancellation: &cancellation,
        host_mode: &mut host_mode,
        #[cfg(feature = "delegate")]
        delegate: dispatch_cmd::DelegateDispatch {
            harness: harness.clone(),
            store: &store,
            data_dir: &data_dir,
            workspace: &workspace,
            scope: &scope,
            effective: &effective,
            delegation: delegation.clone(),
            collector: delegate_collector.clone(),
        },
    }))
    .await;
    if let Some(recovery) = quota_recovery {
        recovery.shutdown().await;
    }
    // This request may own children or stdio-started runs, but not another
    // request's sessions. Shared runtime shutdown belongs to HostLifetime.
    if !scoped_request {
        cancel_owned_sessions(&ctx, &store, &scope).await?;
    }
    let children_stopped = agents.shutdown().await;
    if let Some(background) = episode_background {
        background
            .shutdown(if one_shot && !cancellation.is_cancelled() {
                EpisodeBackground::ONE_SHOT_DRAIN
            } else {
                EpisodeBackground::HOST_DRAIN
            })
            .await;
    }
    repl.shutdown().await;
    processes.shutdown().await;
    mcp.shutdown(Duration::from_secs(2)).await;
    scope.release();
    if let Some(task) = unattended {
        task.abort();
        let _ = task.await;
    }
    if let Some(trace) = &trace {
        if let Err(error) = trace.finish(Duration::from_secs(5)) {
            diagnostic!("Trace flush incomplete: {error}");
        }
        diagnostic!("Trace status: {}", serde_json::to_string(&trace.status())?);
    }
    outcome?;
    children_stopped?;
    Ok(())
}
