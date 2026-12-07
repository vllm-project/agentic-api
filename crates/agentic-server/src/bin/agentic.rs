use std::{
    io::IsTerminal,
    process::{ExitCode, ExitStatus},
};

use agentic_core::error::Error;
use agentic_server::{
    agentic_cli::{
        AttachedHarnessCommand, Cli, Command, CommonOptions, Harness, HarnessCommand, SourceOptions, ValidateOptions,
    },
    agentic_output::{colorize_help, redact_url, redact_urls, render_banner, render_help},
    agentic_process::{ensure_server_binary, run_attached_harness, run_server, run_session, validate_harness_binary},
};
use clap::{Parser, error::ErrorKind};

#[tokio::main]
async fn main() -> Result<ExitCode, Error> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
            let help = colorize_help(&error.render().to_string(), color);
            println!("{}", render_help(&help, color));
            return Ok(ExitCode::SUCCESS);
        }
        Err(error) if error.kind() == ErrorKind::DisplayVersion => {
            print!("{}", error.render());
            return Ok(ExitCode::SUCCESS);
        }
        Err(error) => {
            eprint!("{}", redact_urls(&error.render().to_string()));
            return Ok(ExitCode::from(2));
        }
    };
    match cli.command {
        Command::Run { harness } => run_harness(harness).await,
        Command::Harness { harness } => attach_harness(harness).await,
        Command::Serve(options) => serve(options.source, options.common).await,
        Command::Validate(options) => validate(options).await,
    }
}

fn print_harness_banner(selected: Harness, gateway_url: &str, quiet: bool, no_color: bool) {
    if quiet {
        return;
    }
    println!("{}", render_banner(!no_color));
    if no_color {
        println!("Starting {selected:?} via {}", redact_url(gateway_url));
    } else {
        println!("\u{1b}[35mStarting {selected:?}\u{1b}[0m");
    }
}

fn exit_code(status: ExitStatus) -> ExitCode {
    ExitCode::from(status.code().unwrap_or(1).try_into().unwrap_or(1))
}

async fn attach_harness(harness: AttachedHarnessCommand) -> Result<ExitCode, Error> {
    let (selected, options) = match harness {
        AttachedHarnessCommand::Codex(options) => (Harness::Codex, options),
        AttachedHarnessCommand::Claude(options) => (Harness::Claude, options),
    };
    print_harness_banner(selected, &options.gateway_url, options.quiet, options.no_color);
    let status = run_attached_harness(selected, options).await?;
    Ok(exit_code(status))
}

async fn run_harness(harness: HarnessCommand) -> Result<ExitCode, Error> {
    let selected = harness.harness();
    let options = harness.options().clone();
    let current_exe = std::env::current_exe()?;
    let gateway = format!("http://{}:{}", options.common.gateway_host, options.common.gateway_port);
    print_harness_banner(selected, &gateway, options.common.quiet, options.common.no_color);
    let status = run_session(&current_exe, selected, options).await?;
    Ok(exit_code(status))
}

async fn serve(source: SourceOptions, common: CommonOptions) -> Result<ExitCode, Error> {
    let current_exe = std::env::current_exe()?;
    let status = run_server(&current_exe, &source, &common).await?;
    Ok(exit_code(status))
}

async fn validate(options: ValidateOptions) -> Result<ExitCode, Error> {
    let current_exe = std::env::current_exe()?;
    ensure_server_binary(&current_exe, &options.source)?;
    let address = format!("{}:{}", options.common.gateway_host, options.common.gateway_port);
    let listener = tokio::net::TcpListener::bind(&address).await?;
    drop(listener);
    if !(options.common.database_url.starts_with("sqlite:") || options.common.database_url.starts_with("postgres")) {
        return Err(Error::Config(format!(
            "unsupported database URL {}; use sqlite:// or postgresql://",
            redact_url(&options.common.database_url)
        )));
    }
    agentic_core::storage::create_pool_with_schema(Some(&options.common.database_url))
        .await
        .map_err(|error| Error::Config(format!("database validation failed: {error}")))?;
    if let Some(harness) = options.harness {
        validate_harness_binary(harness)?;
    }
    if !options.common.quiet {
        println!("Gateway and harness prerequisites look valid.");
        if options.source.upstream.is_none() {
            println!("The native model recipe and engine are checked at startup.");
        }
    }
    Ok(ExitCode::SUCCESS)
}
