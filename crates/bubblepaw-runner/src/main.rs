mod cli_main;
mod cli_store;
mod ephemeral_dir;
use anyhow::{Context, Result, ensure};
use bubblepaw_runner::{
    cli,
    host_attach::{self, PreparedRequest},
    host_config,
    input_files::InputLimits,
    remote::cli as remote_cli,
    trace::read_report,
    usage::UsageSettings,
};
#[cfg(test)]
use clap::Parser;
use cli::Command;
#[cfg(test)]
use cli::{Cli, LoginProvider};
#[cfg(test)]
use cli_main::config_overrides;
use cli_main::{handle_early_command, load_config, parse_cli, print_json};
use std::time::Duration;

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    {
        // Heap-pinning bounds future moves, but MSVC debug poll frames can
        // still exceed the Windows entry thread's 1 MiB stack. Match the
        // ordinary Linux main-stack allowance without changing worker tasks.
        match std::thread::Builder::new()
            .name("bubblepaw-runtime".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(run_runtime)
        {
            Ok(thread) => match thread.join() {
                Ok(code) => code,
                Err(panic) => std::panic::resume_unwind(panic),
            },
            Err(error) => {
                eprintln!("Error: cannot start runtime thread: {error}");
                std::process::ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(windows))]
    run_runtime()
}

#[tokio::main]
async fn run_runtime() -> std::process::ExitCode {
    bubblepaw_runner::logging::install();
    // The Windows entry thread has a 1 MiB stack, including debug-mode
    // temporaries created while constructing and polling the CLI future.
    match Box::pin(run_cli()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if error.downcast_ref::<host_attach::RemoteFailure>().is_none() {
                eprintln!("Error: {error:?}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<()> {
    let arguments: Vec<String> = std::env::args().collect();
    let cli = parse_cli(&arguments)?;
    if let Command::Trust(args) = &cli.command {
        return bubblepaw_runner::trust_cli::run(args, &cli.workspace);
    }
    let effective = load_config(&cli, &arguments)?;
    // A delegation picks its model before anything else reads the configuration;
    // the choice is applied as the last CLI override so every role follows it.
    #[cfg(feature = "delegate")]
    let (effective, delegation) = if let Command::Delegate {
        assignment, seed, ..
    } = &cli.command
    {
        let (assignment, route) = bubblepaw_runner::delegate::prepare_assignment(
            assignment,
            *seed,
            &effective.settings()?.delegate,
        )?;
        let mut routed = arguments.clone();
        let at = routed
            .iter()
            .position(|a| a == "--")
            .unwrap_or(routed.len());
        routed.insert(
            at,
            format!(
                "--set=model.main={}",
                toml::Value::String(route.model.clone())
            ),
        );
        // The route override must be layered on the same config, not replace it.
        (load_config(&cli, &routed)?, Some((assignment, route)))
    } else {
        (effective, None)
    };
    #[cfg(not(feature = "delegate"))]
    if matches!(&cli.command, Command::Delegate { .. }) {
        anyhow::bail!("delegation support is not enabled (missing `delegate` feature)");
    }
    if matches!(cli.command, Command::Config) {
        use std::io::Write;
        std::io::stdout()
            .lock()
            .write_all(effective.render()?.as_bytes())?;
        return Ok(());
    }
    if let Command::TraceReport { path } = &cli.command {
        return print_json(&read_report(path)?);
    }
    let settings = effective.settings()?;
    // Resolve once before creating storage or registering providers. Both inputs
    // follow the same ordinary prompt limits and command handling below.
    let task_prompt = match &cli.command {
        Command::Run {
            prompt,
            prompt_file,
            ..
        } => Some(cli::run_prompt(prompt.as_deref(), prompt_file.as_deref())?),
        _ => None,
    };
    let workspace = cli
        .workspace
        .canonicalize()
        .context("workspace must exist")?;
    ensure!(workspace.is_dir(), "workspace must be a directory");
    let usage_settings = UsageSettings::from_effective(&effective)?;
    // Choose isolation before migration, opening, or touching the real store.
    // Declared before all store handles so normal/error returns drop them first.
    let ephemeral = matches!(
        &cli.command,
        Command::Run {
            no_session: true,
            ..
        } | Command::Script {
            no_session: true,
            ..
        }
    )
    .then(ephemeral_dir::EphemeralDir::new)
    .transpose()?;
    let data_dir = if let Some(directory) = &ephemeral {
        directory.path().join("data")
    } else {
        cli_store::storage_paths(&cli, &settings)?
    };
    let data_dir = std::path::absolute(data_dir)?;
    if let Some(done) = remote_cli::early(&cli, &settings, &data_dir).await {
        return done;
    }
    if handle_early_command(&cli, &settings, &data_dir).await? {
        return Ok(());
    }
    let input_limits = InputLimits {
        prompt_chars: cli.max_prompt_chars,
        max_file_bytes: cli.max_attachment_bytes,
        max_total_bytes: cli.max_attachment_total_bytes,
        inline_tokens: cli.attachment_inline_tokens,
        ..Default::default()
    };
    let one_shot = matches!(
        cli.command,
        Command::Sessions
            | Command::History { .. }
            | Command::Stats
            | Command::Catalog { .. }
            | Command::Serving { .. }
            | Command::Delete { .. }
            | Command::Archive { .. }
            | Command::Unarchive { .. }
            | Command::Search { .. }
    );
    if !one_shot {
        input_limits.validate()?;
        if let Some(prompt) = task_prompt.as_deref() {
            input_limits.validate_prompt(prompt)?;
        }
    }
    let make_request = |dir| PreparedRequest {
        cli: cli.clone(),
        effective: effective.clone(),
        #[cfg(feature = "delegate")]
        delegation: delegation.clone(),
        task_prompt: task_prompt.clone(),
        workspace: workspace.clone(),
        data_dir: dir,
    };
    let election_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let store = loop {
        match host_config::open_store(&data_dir, &settings) {
            Ok(store) => break store,
            Err(error) if host_attach::is_owned(&error) => {
                if matches!(cli.command, Command::Run { .. } | Command::Delegate { .. }) {
                    match bubblepaw_runner::host_transport::connect(
                        &data_dir,
                        Duration::from_millis(100),
                    )
                    .await
                    {
                        Ok(connection) => {
                            return host_attach::attach(make_request(data_dir.clone()), connection)
                                .await;
                        }
                        Err(error) if tokio::time::Instant::now() >= election_deadline => {
                            return Err(error.context(
                                "could not attach to owning host; request was not submitted",
                            ));
                        }
                        Err(_) => continue,
                    }
                }
                return Err(host_attach::ownership_error(&data_dir, error));
            }
            Err(error) => return Err(error),
        }
    };
    let data_dir = store
        .data_dir()
        .context("host has no data directory")?
        .to_owned();
    for report in host_config::prepare_store(&store, &data_dir, &settings)? {
        eprintln!("Child worktree {}: {}", report.session_id, report.note);
    }
    if one_shot {
        return cli_store::run(&cli.command, store, &workspace, usage_settings).await;
    }
    Box::pin(host_attach::serve(make_request(data_dir), store)).await
}

#[cfg(test)]
mod role_cli_tests;
