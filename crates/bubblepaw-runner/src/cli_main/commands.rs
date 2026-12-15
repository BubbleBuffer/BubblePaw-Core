//! Early CLI commands that run directly against data_dir without opening a host store.
use super::print_json;
use anyhow::{Context, Result, ensure};
use bubblepaw_core::Store;
use bubblepaw_runner::{
    cli::{Cli, Command, DelegationsCommand, LoginProvider, QuotaCommand, UsageCommand},
    config::Settings,
    pricing::PriceTable,
    usage_report,
};
use std::path::Path;

pub(crate) async fn handle_early_command(
    cli: &Cli,
    settings: &Settings,
    data_dir: &Path,
) -> Result<bool> {
    match &cli.command {
        Command::Login { provider, account } | Command::Logout { provider, account } => {
            use bubblepaw_runner::opencode_console;
            let LoginProvider::Opencode = provider;
            let account = account.clone().unwrap_or_else(|| {
                settings
                    .providers
                    .get("opencode")
                    .and_then(|provider| provider.account.clone())
                    .unwrap_or_else(|| "opencode".into())
            });
            let path = opencode_console::credential_path(data_dir, &account)?;
            if matches!(cli.command, Command::Logout { .. }) {
                let existed = opencode_console::delete_credential(&path)?;
                let _ = std::fs::remove_file(path.with_extension("lock"));
                println!(
                    "{}",
                    if existed {
                        format!("Signed out of OpenCode Console for account {account}.")
                    } else {
                        format!("No OpenCode Console login was stored for account {account}.")
                    }
                );
                return Ok(true);
            }
            let client = opencode_console::ConsoleClient::new()?;
            let credential = client
                .device_login(&mut std::io::stdout(), &opencode_console::tokio_sleeper())
                .await?;
            opencode_console::write_credential(&path, &credential)?;
            println!("Signed in to OpenCode Console for account {account}.");
            Ok(true)
        }
        Command::Delegations {
            command: DelegationsCommand::Report,
        } => {
            #[cfg(feature = "delegate")]
            {
                print_json(&bubblepaw_runner::delegate::report_json(data_dir)?)?;
                Ok(true)
            }
            #[cfg(not(feature = "delegate"))]
            anyhow::bail!("delegation support is not enabled (missing `delegate` feature)")
        }
        // Export opens only the authoritative chat read-only: no migration, cleanup,
        // workspace binding, credential access or provider registration.
        Command::Export { session, out } => {
            use std::io::Write;
            if let Some(path) = out {
                ensure!(
                    !path.exists(),
                    "export output {} must not already exist",
                    path.display()
                );
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let mut writer = tempfile::NamedTempFile::new_in(parent)?;
                Store::export_data_dir_jsonl(data_dir, session, &mut writer)?;
                writer.flush()?;
                writer.persist_noclobber(path).with_context(|| {
                    format!(
                        "create export {} (output must not already exist)",
                        path.display()
                    )
                })?;
            } else {
                let mut writer = std::io::stdout().lock();
                Store::export_data_dir_jsonl(data_dir, session, &mut writer)?;
                writer.flush()?;
            }
            Ok(true)
        }
        // Usage reads the authoritative records directly, like export: no migration,
        // cleanup, workspace binding, credential access or provider registration.
        Command::Usage {
            since,
            session,
            command,
        } => {
            let (since, session, export) = match command {
                Some(UsageCommand::Export { since }) => (since.as_deref(), None, true),
                None => (since.as_deref(), session.as_deref(), false),
            };
            let since = since.map(usage_report::since_rfc3339).transpose()?;
            let rows = usage_report::load(data_dir, session, since.as_deref())?;
            let prices = PriceTable::shared();
            if export {
                use std::io::Write;
                let mut writer = std::io::stdout().lock();
                usage_report::write_jsonl(&rows, prices, &mut writer)?;
                writer.flush()?;
            } else {
                print_json(&usage_report::report(
                    &rows,
                    prices,
                    since.as_deref(),
                    session,
                ))?;
            }
            Ok(true)
        }
        Command::Quota { command } => {
            use bubblepaw_runner::quota_report;
            use std::io::Write;
            let (latest, since) = match command {
                Some(QuotaCommand::Export { since }) => (false, since.as_deref()),
                None => (true, None),
            };
            let since = since.map(usage_report::since_rfc3339).transpose()?;
            let rows = quota_report::load(data_dir, latest, since.as_deref())?;
            let mut writer = std::io::stdout().lock();
            if latest {
                let balances = Store::read_quota_balances_data_dir(data_dir)?;
                quota_report::write_latest_with_balances(
                    &rows,
                    &balances,
                    chrono::Utc::now(),
                    &mut writer,
                )?;
            } else {
                quota_report::write_jsonl(&rows, &mut writer)?;
            }
            writer.flush()?;
            Ok(true)
        }
        _ => Ok(false),
    }
}
