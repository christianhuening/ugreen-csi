use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ugreen_csi::agent::fence::EXIT_CODE_NOT_WRITTEN_BACK;
use ugreen_csi::agent::nvmet;
use ugreen_csi::agent::target::TargetError;
use ugreen_csi::controller;
use ugreen_csi::names::{ExportName, VolumeId};
use ugreen_csi::node::{self, NodeSettings, abandon, helper};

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
    /// Brings volumes to the pods of one node. Runs on every node of the cluster.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Node {
        #[command(flatten)]
        settings: Option<NodeSettings>,
        #[command(subcommand)]
        command: Option<NodeCommand>,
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

#[derive(Subcommand)]
enum NodeCommand {
    /// Gives a volume on this node up. WHAT HAS NOT REACHED THE NAS YET IS LOST.
    ///
    /// Run it in the node plugin's container if Kubernetes cannot take a volume off the node, because the NAS does
    /// not come back or because the file system has stopped after an error.
    Abandon {
        /// The volume's ID, `volumeHandle` in the PersistentVolume.
        volume: VolumeId,
        /// The volume's ID once more. Without this option, the command asks for it.
        #[arg(long, value_name = "VOLUME")]
        confirm: Option<VolumeId>,
        /// The directory that the running node plugin got under the same name.
        #[arg(long, value_name = "DIRECTORY", env = "UGREEN_CSI_STATE_DIRECTORY")]
        state_directory: PathBuf,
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
        } => controller::run(&csi_address, &agent_config)
            .await
            .map_err(|error| error.to_string()),
        Command::Node { settings, command } => run_node(settings, command).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run_node(
    settings: Option<NodeSettings>,
    command: Option<NodeCommand>,
) -> Result<(), String> {
    match (command, settings) {
        (
            Some(NodeCommand::Abandon {
                volume,
                confirm,
                state_directory,
            }),
            _,
        ) => abandon::run(volume, confirm, &state_directory)
            .await
            .map_err(|error| error.to_string()),
        (None, Some(settings)) => node::run(settings).await.map_err(|error| error.to_string()),
        (None, None) => Err("the options of `ugreen-csi node` are missing".to_string()),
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

    const NODE_OPTIONS: [&str; 5] = [
        "--csi-address=/csi/csi.sock",
        "--node-name=node-1",
        "--kubelet-directory=/var/lib/kubelet",
        "--storage-address=192.0.2.10",
        "--state-directory=/var/lib/kubelet/plugins/ugreen-csi.huenix.de",
    ];

    fn parse_node(arguments: &[&str]) -> Result<Command, String> {
        let arguments = ["ugreen-csi", "node"].iter().chain(arguments);
        CommandLine::try_parse_from(arguments)
            .map(|command_line| command_line.command)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn node_plugin_needs_all_its_options() {
        let Ok(Command::Node {
            settings: Some(settings),
            command: None,
        }) = parse_node(&NODE_OPTIONS)
        else {
            panic!("the options are complete");
        };
        assert_eq!(settings.storage_port, 4420);
        for left_out in NODE_OPTIONS {
            let mut arguments = NODE_OPTIONS.to_vec();
            arguments.retain(|argument| *argument != left_out);
            let (name, _value) = left_out.split_once('=').unwrap();
            let error = parse_node(&arguments).err().unwrap();
            assert!(error.contains(name), "{error}");
        }
        assert!(parse_node(&[]).is_err());

        let mut arguments = NODE_OPTIONS.to_vec();
        arguments[3] = "--storage-address=::ffff:192.0.2.10";
        let error = parse_node(&arguments).err().unwrap();
        assert!(error.contains("192.0.2.10"), "{error}");
    }

    #[test]
    fn abandoning_a_volume_needs_only_the_volume_and_the_state_directory() {
        let volume = "c49f7492-b056-5a64-bf87-0008eb674168";
        let directory = "--state-directory=/state";
        for arguments in [
            vec!["abandon", volume, directory],
            vec!["abandon", volume, directory, "--confirm", volume],
        ] {
            let Ok(Command::Node {
                command:
                    Some(NodeCommand::Abandon {
                        volume: parsed,
                        confirm,
                        state_directory,
                    }),
                ..
            }) = parse_node(&arguments)
            else {
                panic!("{arguments:?}");
            };
            assert_eq!(parsed.to_string(), volume);
            assert_eq!(confirm.is_some(), arguments.len() == 5);
            assert_eq!(state_directory, Path::new("/state"));
        }
        let error = parse_node(&["abandon", volume]).err().unwrap();
        assert!(error.contains("--state-directory"), "{error}");
        assert!(parse_node(&["abandon", directory]).is_err());
        assert!(parse_node(&["abandon", "pvc-1", directory]).is_err());
    }
}
