//! Host command execution dispatch and owned session cleanup.
use super::*;
#[cfg(feature = "delegate")]
use bubblepaw_runner::delegate::{
    assignment::Assignment, metrics::Collector, routing::RouteChoice,
};

#[cfg(feature = "delegate")]
pub(super) struct DelegateDispatch<'a> {
    pub(super) harness: Arc<Harness>,
    pub(super) store: &'a Store,
    pub(super) data_dir: &'a std::path::Path,
    pub(super) workspace: &'a std::path::Path,
    pub(super) scope: &'a SessionScope,
    pub(super) effective: &'a EffectiveConfig,
    pub(super) delegation: Option<(Assignment, RouteChoice)>,
    pub(super) collector: Option<Arc<Collector>>,
}

pub(super) struct CommandDispatch<'a> {
    pub(super) cli: &'a Cli,
    pub(super) ctx: &'a HostCtx,
    pub(super) settings: &'a Settings,
    pub(super) task_prompt: Option<&'a str>,
    pub(super) output: &'a Output,
    pub(super) cancellation: &'a CancellationToken,
    pub(super) host_mode: &'a mut Option<HostContextMode>,
    #[cfg(feature = "delegate")]
    pub(super) delegate: DelegateDispatch<'a>,
}

pub(super) async fn dispatch_command(input: CommandDispatch<'_>) -> Result<()> {
    let CommandDispatch {
        cli,
        ctx,
        settings,
        task_prompt,
        output,
        cancellation,
        host_mode,
        #[cfg(feature = "delegate")]
        delegate,
    } = input;
    match &cli.command {
        Command::Stdio => host_context(ctx.clone(), host_mode.take(), cancellation).await,
        Command::Remote { .. } => remote::cli::serve(ctx, settings, cancellation).await,
        Command::Run { session, name, .. } => {
            let prompt = task_prompt.expect("run prompt resolved before startup");
            let direct =
                dispatch(ctx, Profile::Full, "host.command", json!({"text": prompt})).await?;
            if !direct.is_null() && direct["needs_session"] != true {
                // /reload needs no session, so none is created for it.
                output.json(&direct)
            } else {
                let id =
                    open_session(ctx, session.as_deref(), name.as_deref(), "New session").await?;
                if direct.is_null() {
                    let request = OneShot::Prompt(prompt);
                    run_session(
                        ctx,
                        &id,
                        request,
                        cli.json,
                        output.clone(),
                        cancellation.clone(),
                    )
                    .await
                } else {
                    let params = json!({"session_id": id, "text": prompt});
                    let result = dispatch(ctx, Profile::Full, "host.command", params).await?;
                    output.json(&result)
                }
            }
        }
        #[cfg(feature = "delegate")]
        Command::Delegate { name, .. } => {
            delegate::execute(
                delegate.harness,
                delegate.store,
                delegate.data_dir,
                delegate.workspace,
                name.as_deref(),
                cli.json,
                output,
                cancellation,
                delegate.scope,
                delegate.effective,
                delegate.delegation,
                delegate.collector,
            )
            .await
        }
        #[cfg(not(feature = "delegate"))]
        Command::Delegate { .. } => {
            bail!("delegation support is not enabled (missing `delegate` feature)")
        }
        Command::Script {
            file,
            session,
            name,
            ..
        } => {
            let body = std::fs::read_to_string(file)
                .with_context(|| format!("read {}", file.display()))?;
            let id = open_session(ctx, session.as_deref(), name.as_deref(), "Script").await?;
            let label = format!("[script] {}", file.display());
            let request = OneShot::Script {
                label: &label,
                body,
            };
            run_session(
                ctx,
                &id,
                request,
                cli.json,
                output.clone(),
                cancellation.clone(),
            )
            .await
        }
        Command::Resume { session } => {
            run_session(
                ctx,
                session,
                OneShot::Resume,
                cli.json,
                output.clone(),
                cancellation.clone(),
            )
            .await
        }
        _ => unreachable!(),
    }
}

pub(super) async fn cancel_owned_sessions(
    ctx: &HostCtx,
    store: &Store,
    scope: &SessionScope,
) -> Result<()> {
    for session in store.list_sessions()? {
        if scope.hold_owned_for_cleanup(store, &session.id)? {
            let cancelled = dispatch(
                ctx,
                Profile::Full,
                "run.cancel",
                json!({"session_id": session.id}),
            )
            .await;
            if cancelled.is_ok_and(|reply| reply["requested"] == true) {
                let waited = dispatch(
                    ctx,
                    Profile::Full,
                    "run.wait",
                    json!({"session_id": session.id}),
                );
                let _ = tokio::time::timeout(Duration::from_secs(5), waited).await;
            }
        }
    }
    Ok(())
}
