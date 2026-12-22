use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ugreen_csi::controller;

/// Block volumes from a UGREEN NAS for Kubernetes (unofficial).
#[derive(Parser)]
#[command(version, disable_help_subcommand = true)]
struct CommandLine {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Answers the Kubernetes sidecars of the controller.
    Controller {
        /// The unix socket on which the sidecars call.
        #[arg(long, value_name = "SOCKET")]
        csi_address: PathBuf,
        /// The directory with the files `address`, `ca.crt`, `tls.crt` and `tls.key`.
        #[arg(long, value_name = "DIRECTORY")]
        agent_config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let command_line = CommandLine::parse();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_target(false)
        .init();
    let result = match command_line.command {
        Command::Controller {
            csi_address,
            agent_config,
        } => controller::run(&csi_address, &agent_config).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_line_is_consistent() {
        CommandLine::command().debug_assert();
    }
}
