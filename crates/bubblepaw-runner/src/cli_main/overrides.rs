//! Ordered CLI override extraction and layered config resolution.
use anyhow::{Context, Result, ensure};
use bubblepaw_runner::{
    cli::{Cli, ProviderChoice},
    config::{EffectiveConfig, Override},
    host_config::{self, ConfigOptions},
};
use serde_json::Value;

pub(crate) fn config_overrides(
    cli: &Cli,
    arguments: &[String],
    selected_provider: &str,
) -> Result<Vec<Override>> {
    use toml::Value as T;
    let mut overrides = Vec::new();
    let mut args = arguments.iter().skip(1).peekable();
    while let Some(argument) = args.next() {
        if argument == "--" {
            break;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        let mut value = || -> Result<String> {
            inline
                .map(str::to_owned)
                .or_else(|| args.next().cloned())
                .context("Missing CLI value")
        };
        let entry = match flag {
            "--set" => Some(Override::set(&value()?)?),
            "--data-dir" => Some(Override::value("storage.data_dir", T::String(value()?))),
            "--trust-workspace" => Some(Override::value(
                "workspace_trust.trust_workspace",
                T::Boolean(true),
            )),
            "--model" => Some(Override::value("model.main", T::String(value()?))),
            "--provider" => Some(Override::value("model.provider", T::String(value()?))),
            "--base-url" => Some(Override::value(
                format!("providers.{selected_provider}.base_url"),
                T::String(value()?),
            )),
            "--auth-file" => Some(Override::value(
                format!("providers.{selected_provider}.auth_file"),
                T::String(value()?),
            )),
            "--compact-threshold-tokens"
            | "--context-window-tokens"
            | "--episode-retry-base-ms" => {
                let key = match flag {
                    "--compact-threshold-tokens" => "context.compact_threshold_tokens",
                    "--context-window-tokens" => "context.window_tokens",
                    _ => "context.retry_base_ms",
                };
                Some(Override::value(
                    key,
                    T::Integer(value()?.parse().context("Invalid integer CLI setting")?),
                ))
            }
            "--no-auto-summarize" => {
                Some(Override::value("context.auto_summarize", T::Boolean(false)))
            }
            "--web" => Some(Override::value("web.enabled", T::Boolean(true))),
            "--web-search" => Some(Override::value("web.search", T::String(value()?))),
            "--web-expose" => {
                let methods: Vec<String> =
                    value()?.split(',').map(|s| s.trim().to_owned()).collect();
                ensure!(
                    methods
                        .iter()
                        .all(|m| matches!(m.as_str(), "fetch" | "search")),
                    "web-expose accepts fetch and search"
                );
                for method in ["fetch", "search"] {
                    overrides.push(Override::value(
                        format!("web.expose.{method}"),
                        T::Boolean(methods.iter().any(|m| m == method)),
                    ));
                }
                None
            }
            "--read-only" => Some(Override::value("approvals.read_only", T::Boolean(true))),
            "--approve-all" => Some(Override::value(
                "approvals.confirm",
                T::String("allow".into()),
            )),
            "--auto-approve" => {
                let model = inline.map(str::to_owned).or_else(|| {
                    let has_model = args.peek().is_some_and(|next| {
                        !next.starts_with('-')
                            && !matches!(
                                next.as_str(),
                                "run"
                                    | "script"
                                    | "resume"
                                    | "stdio"
                                    | "sessions"
                                    | "history"
                                    | "stats"
                                    | "trace-report"
                                    | "config"
                                    | "export"
                                    | "usage"
                                    | "delete"
                                    | "catalog"
                                    | "serving"
                            )
                    });
                    has_model.then(|| args.next().unwrap().clone())
                });
                if let Some(model) = model.filter(|model| !model.is_empty()) {
                    overrides.push(decision_override("approver", model));
                }
                Some(Override::value(
                    "approvals.confirm",
                    T::String("auto".into()),
                ))
            }
            "--confirm" | "--confirm-auto" => {
                let mode = if flag == "--confirm" { "ask" } else { "auto" };
                for name in value()?.split(',') {
                    overrides.push(Override::value(
                        format!("approvals.tools.{}", name.trim()),
                        T::String(mode.into()),
                    ));
                }
                None
            }
            "--summary-model" | "--episode-summary-model" => {
                let model = value()?;
                let model = if model.contains('/') {
                    model
                } else {
                    format!("opencode/{model}")
                };
                Some(Override::value(
                    "roles.summary",
                    T::Array(vec![T::String(model)]),
                ))
            }
            "--approver" => Some(decision_override("approver", value()?)),
            "--episode-summary-base-url" => Some(Override::value(
                "providers.opencode.base_url",
                T::String(value()?),
            )),
            "--episode-summary-key-env" => Some(Override::value(
                "providers.opencode.key_env",
                T::String(value()?),
            )),
            "--episode-summary-reasoning-fields" => {
                let fields: Value = serde_json::from_str(&value()?).map_err(|_| {
                    anyhow::anyhow!("Provider reasoning fields must be a JSON object")
                })?;
                Some(Override::replace(
                    "providers.opencode.reasoning",
                    T::try_from(fields).map_err(|_| {
                        anyhow::anyhow!("Provider reasoning fields must be a JSON object")
                    })?,
                ))
            }
            "--extensions" => Some(Override::extensions_json(value()?)?),
            // Consume other option values, so their contents cannot become config flags.
            "--config"
            | "--workspace"
            | "--db"
            | "--max-prompt-chars"
            | "--max-attachment-bytes"
            | "--max-attachment-total-bytes"
            | "--attachment-inline-tokens"
            | "--trace-file"
            | "--trace-mode"
            | "--trace-label"
            | "--trace-max-mib"
            | "--session"
            | "--since"
            | "--name"
            | "--chat"
            | "--out"
            | "--gold"
            | "--arm"
            | "--max-cost-usd"
            | "--threshold"
            | "--port" => {
                value()?;
                None
            }
            _ => None,
        };
        if let Some(entry) = entry {
            overrides.push(entry);
        }
    }
    let _ = cli; // The parsed CLI already checked flag syntax and value bounds.
    Ok(overrides)
}

fn decision_override(role: &str, model: String) -> Override {
    Override::value(
        format!("roles.{role}"),
        toml::Value::Array(
            [model, "llm/summary".into(), "llm/main".into()]
                .into_iter()
                .map(toml::Value::String)
                .collect(),
        ),
    )
}

/// The same layering as `HostConfig::load`, with the CLI's flags as overrides.
pub(crate) fn load_config(cli: &Cli, arguments: &[String]) -> Result<EffectiveConfig> {
    let load = |provider: &str| -> Result<EffectiveConfig> {
        Ok(host_config::layer(&ConfigOptions {
            workspace: Some(cli.workspace.clone()),
            config_file: cli.config.clone(),
            overrides: config_overrides(cli, arguments, provider)?,
            ..ConfigOptions::default()
        })?)
    };
    let config = load(match cli.provider {
        ProviderChoice::Codex => "codex",
        ProviderChoice::Api => "api",
        ProviderChoice::Demo => "demo",
    })?;
    let config = if cli.base_url.is_some() || cli.auth_file.is_some() {
        let provider = config
            .value("model.provider")
            .and_then(toml::Value::as_str)
            .context("model.provider must be a string")?;
        load(provider)?
    } else {
        config
    };
    Ok(config)
}
