use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ugreen_csi::agent::fence::EXIT_CODE_NOT_WRITTEN_BACK;
use ugreen_csi::agent::nvmet;
use ugreen_csi::agent::target::TargetError;
use ugreen_csi::controller;
use ugreen_csi::names::ExportName;
use ugreen_csi::node::helper;

/// Block volumes from a UGREEN NAS for Kubernetes (unofficial).
#[derive(Parser)]
#[command(version, disable_help_subcommand = true)]
struct CommandLine {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The agent on the NAS.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Answers the Kubernetes sidecars of the controller.
    Controller {
        /// The unix socket on which the sidecars call.
        #[arg(long, value_name = "SOCKET")]
        csi_address: PathBuf,
        /// The directory with the files `address`, `ca.crt`, `tls.crt` and `tls.key`.
        #[arg(long, value_name = "DIRECTORY")]
        agent_config: PathBuf,
    },
    /// Work that can wait for the NAS. Only the node plugin itself runs this, see src/node/helper.rs.
    #[command(name = helper::SUBCOMMAND, hide = true)]
    NodeHelper {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Cuts one export off. Only the agent itself runs this, see src/agent/fence.rs.
    #[command(hide = true)]
    FenceWorker {
        #[arg(long)]
        name: ExportName,
        #[arg(long)]
        file: PathBuf,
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
        Command::Agent(AgentCommand::FenceWorker { name, file }) => {
            return run_fence_worker(&name, &file);
        }
        Command::NodeHelper { arguments } => return helper::main(arguments.into_iter()),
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

/// The agent reads the exit code and what is written to standard error.
fn run_fence_worker(name: &ExportName, backing_file: &Path) -> ExitCode {
    let Err(error) = nvmet::withdraw(name, backing_file) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{error}");
    if matches!(error, TargetError::NotWrittenBack { .. }) {
        ExitCode::from(EXIT_CODE_NOT_WRITTEN_BACK)
    } else {
        ExitCode::FAILURE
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
