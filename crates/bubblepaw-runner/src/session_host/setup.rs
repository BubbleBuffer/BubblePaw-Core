//! Host session setup helpers: tracing, auto-approval, and episode/context services.
use super::*;
use crate::model_roles::ModelRole;

pub(super) fn open_trace(
    cli: &Cli,
    workspace: &std::path::Path,
    data_dir: &std::path::Path,
    settings: &Settings,
    input_limits: &InputLimits,
    output: &Output,
) -> Result<Option<JsonlTrace>> {
    let Some(path) = &cli.trace_file else {
        return Ok(None);
    };
    let path = if path.is_absolute() {
        path.clone()
    } else {
        workspace.join(path)
    };
    ensure!(
        cli.trace_max_mib > 0 && cli.trace_max_mib <= 1024,
        "trace-max-mib must be between 1 and 1024"
    );
    validate_trace_path(&path, data_dir)?;
    let trace = JsonlTrace::open_with_output(
        TraceConfig {
            path: path.clone(),
            mode: match cli.trace_mode {
                TraceMode::Metadata => bubblepaw_core::ObservationMode::Metadata,
                TraceMode::Contents => bubblepaw_core::ObservationMode::Contents,
            },
            label: cli.trace_label.clone().unwrap_or_default(),
            max_file_bytes: cli.trace_max_mib * 1024 * 1024,
            ..TraceConfig::default()
        },
        output.clone(),
    )?;
    trace.runtime_info(json!({
        "package_version":env!("CARGO_PKG_VERSION"),
        "source_fingerprint":crate::source_fingerprint::source_fingerprint(),
        "source_fingerprint_scope":"main,source_fingerprint,root_prompt,host_attach,host_attach_io,host_lifetime,session_host,cli_output,session_scope,host_transport,config,codemode,input_files,agents,agent_handles,episodes,episode_models,episode_fork,history_snapshot,model_roles,registry,live_provider,images,retry,endpoints,decisions,chat,episode_worker,episode_background,summary_prompt_txt,summarization,summary_prompt,runtime_note,command_template,trace,todo,question,process,core_lib,runtime,dispatch,decision,approvals,observation,host_state",
        "model":settings.main_model,
        "provider":selected_main_provider(settings),
        "platform":std::env::consts::OS,
        "shell":bubblepaw_runner::command_template::shell_name(),
        "read_only":settings.approvals.read_only,
        "input_limits":input_limits
    }));
    output.stderr(format!(
        "Experimental behavior tracing enabled: {} ({})\n",
        path.display(),
        match cli.trace_mode {
            TraceMode::Metadata => "metadata",
            TraceMode::Contents => "contents; bounded local prompts and tool contents",
        }
    ))?;
    Ok(Some(trace))
}

pub(super) fn build_auto_approval(
    approver: ModelRole,
    approvals: &crate::config::ApprovalSettings,
    workspace: &std::path::Path,
    model_provider: &Arc<LiveProviderConfig>,
) -> AutoApprovalConfig {
    let directory = workspace.to_string_lossy().into_owned();
    AutoApprovalConfig {
        model: approver.models.first().cloned().unwrap_or_default(),
        prompt: approver_prompt(approvals),
        working_directory: directory.clone(),
        resolve: Some({
            let live = model_provider.clone();
            Arc::new(move || {
                let generation = live.snapshot();
                let role = generation.settings.roles.approver.clone();
                AutoApprovalConfig {
                    model: role.models.first().cloned().unwrap_or_default(),
                    prompt: approver_prompt(&generation.settings.approvals),
                    working_directory: directory.clone(),
                    provider: Arc::new(RoleDecisionProvider {
                        registry: generation.registry.clone(),
                        role,
                    }),
                    resolve: None,
                }
            })
        }),
        provider: Arc::new(RoleDecisionProvider {
            registry: model_provider.snapshot().registry.clone(),
            role: approver,
        }),
    }
}

pub(super) struct ContextServices {
    pub(super) context: Arc<dyn bubblepaw_core::ContextPreparation>,
    pub(super) background: Option<(Arc<SummarizingContext>, Arc<EpisodeWorker>)>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn init_episode_services(
    store: &Store,
    model_provider: &Arc<LiveProviderConfig>,
    live_config: &Arc<LiveConfig>,
    notes: &Arc<RuntimeNotes>,
    settings: &Settings,
    max_request_bytes: usize,
    episode_config: EpisodeModelConfig,
    trace: Option<JsonlTrace>,
    output: &Output,
) -> Result<ContextServices> {
    let generation = model_provider.snapshot();
    let window = generation.context_window(&generation.settings.main_model);
    let mut summary_config = SummaryConfig {
        context_window: window,
        threshold_cap: settings.compact_threshold_tokens,
        max_request_bytes,
        lcm: settings.lcm.clone(),
        ..SummaryConfig::default()
    };
    let history_tools_live = live_config.clone();
    let models = HttpEpisodeModels::from_live(episode_config, model_provider.clone(), trace)?
        .with_history_tools_resolver(Arc::new(move |_| {
            crate::toolsets::has_history_tools(&history_tools_live.main_registry())
        }));
    let models = if settings.lcm.compactor == LcmCompactor::Episodes {
        Arc::new(models.with_episode_config(settings.lcm.episodes.clone())?)
    } else {
        Arc::new(models)
    };
    match settings.lcm.compactor {
        LcmCompactor::Basic => {
            if live_config
                .accepted()
                .source("context.lcm.summary_target_tokens")
                == Some("default")
            {
                summary_config.lcm.episodes.summary_target_tokens = 0;
            }
            output.stderr(format!(
                "Context compaction: automatic={}, compactor=basic, threshold={} tokens, model window={}; estimates calibrated by per-request usage\n",
                settings.auto_summarize,
                summary_config.threshold(),
                window
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown; set --context-window-tokens".into())
            ))?;
            let catalog_live = model_provider.clone();
            let basic = BasicLcmContext::new(
                store.clone(),
                model_provider.clone(),
                models,
                summary_config,
                Some(notes.clone() as _),
            )?
            .with_live_context(
                model_provider.hub().context(),
                Arc::new(move |model| catalog_live.snapshot().catalog_window(model)),
            )
            .with_surface_refresh(live_config.surface_refresh());
            Ok(ContextServices {
                context: Arc::new(basic),
                background: None,
            })
        }
        LcmCompactor::Episodes => {
            output.stderr(format!(
                "Context compaction: automatic={}, threshold={} tokens, model window={}; estimates calibrated by per-request usage\n",
                settings.auto_summarize,
                summary_config.threshold(),
                window
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown; set --context-window-tokens".into())
            ))?;
            let summary = SummarizingContext::new(
                store.clone(),
                model_provider.clone(),
                summary_config,
                Some(notes.clone() as _),
            )?;
            let summary = crate::with_live_config(summary, model_provider.clone());
            let summary = Arc::new(summary.with_surface_refresh(live_config.surface_refresh()));
            let worker = EpisodeWorker::new_with_config(
                store.clone(),
                models,
                summary.clone(),
                settings.lcm.episodes.clone(),
            )?;
            summary.set_episode_worker(&worker);
            Ok(ContextServices {
                context: summary.clone(),
                background: Some((summary, worker)),
            })
        }
    }
}
