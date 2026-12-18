#![forbid(unsafe_code)]

use clap::{CommandFactory, FromArgMatches};
use std::process::ExitCode;
use teams_cli::{cli, formatters};

fn main() -> ExitCode {
    let command = cli::Cli::command();
    let stats = teams_cli::stats::Invocation::start(&command);
    let parse_error = |e: clap::Error| -> ! {
        if let Some(invocation) = &stats {
            invocation.parse_error(&e);
        }
        e.exit()
    };
    let mut matches = command.try_get_matches().unwrap_or_else(|e| parse_error(e));
    let has_skill = matches.get_flag("skill");
    if has_skill && matches.subcommand_name().is_some() {
        let mut cmd = cli::Cli::command();
        let err = cmd.error(
            clap::error::ErrorKind::ArgumentConflict,
            "`--skill` cannot be combined with a subcommand",
        );
        parse_error(err);
    }
    if !has_skill && matches.subcommand_name().is_none() {
        let mut cmd = cli::Cli::command();
        let err = cmd.error(
            clap::error::ErrorKind::MissingSubcommand,
            "a subcommand is required (try `teams --help`, `teams docs`, or `teams --skill`)",
        );
        parse_error(err);
    }
    let trace = teams_cli::trace::CommandTrace::start(&matches);
    let parsed = cli::Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|e| parse_error(e));
    let notice_mode = if parsed.skill {
        cli::UpdateNoticeMode::None
    } else {
        parsed
            .command
            .as_ref()
            .map_or(cli::UpdateNoticeMode::None, cli::Commands::update_notice_mode)
    };
    let result = cli::run(parsed);
    trace.finish(&result);
    if let Some(invocation) = stats {
        invocation.finish(&result);
    }
    match result {
        Ok(code) => {
            match notice_mode {
                cli::UpdateNoticeMode::Full => teams_cli::update::maybe_print_update_notice(true),
                cli::UpdateNoticeMode::CheckOnly => teams_cli::update::maybe_print_update_notice(false),
                cli::UpdateNoticeMode::None => {}
            }
            ExitCode::from(code as u8)
        }
        Err(cli::CliError::Api(e)) => {
            eprintln!("teams: {}", e.message);
            if let Some(ref d) = e.details {
                formatters::print_error_details(d);
            }
            ExitCode::from(2)
        }
        Err(cli::CliError::Live(e)) => {
            eprintln!("teams: {}", e.message);
            ExitCode::from(e.cli_exit_code() as u8)
        }
        Err(cli::CliError::Runtime(msg)) => {
            eprintln!("teams: {msg}");
            ExitCode::from(1)
        }
    }
}
