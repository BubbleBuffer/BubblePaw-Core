//! CLI argument parsing, configuration override layering, and early commands.
use anyhow::Result;
use bubblepaw_runner::cli::Cli;
use clap::{CommandFactory, FromArgMatches};

pub(crate) mod commands;
pub(crate) mod overrides;

pub(crate) use commands::handle_early_command;
#[cfg(test)]
pub(crate) use overrides::config_overrides;
pub(crate) use overrides::load_config;

pub(crate) fn print_json(value: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

pub(crate) fn parse_cli(arguments: &[String]) -> Result<Cli> {
    let command = Cli::command();
    // Optional values must yield to subcommands, but required global values
    // such as `--base-url https://example.test` must remain values. Keep the original
    // arguments for the ordered configuration overrides below.
    let required_values: std::collections::HashSet<_> = command
        .get_arguments()
        .filter(|arg| {
            arg.get_action().takes_values()
                && arg
                    .get_num_args()
                    .is_none_or(|range| range.min_values() > 0)
        })
        .filter_map(|arg| arg.get_long().map(|name| format!("--{name}")))
        .collect();
    let mut parse_arguments = Vec::with_capacity(arguments.len());
    let mut argument_iter = arguments.iter().peekable();
    while let Some(argument) = argument_iter.next() {
        if required_values.contains(argument)
            && argument_iter
                .peek()
                .is_some_and(|value| !value.starts_with('-'))
        {
            parse_arguments.push(format!("{argument}={}", argument_iter.next().unwrap()));
        } else {
            parse_arguments.push(argument.clone());
        }
    }
    let matches = command.get_matches_from(parse_arguments);
    Ok(Cli::from_arg_matches(&matches)?)
}
