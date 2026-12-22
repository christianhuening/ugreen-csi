//! Lets the VM test `firewall` call the firewall and the start checks. Not part of the default package.

use std::path::Path;
use std::process::ExitCode;

use ugreen_csi::agent::preflight::check_nas;
use ugreen_csi::agent::settings::AgentSettings;
use ugreen_csi::nft::{self, TableSpec};

const USAGE: &str = "usage: firewall-tool check-nas <directory>
       firewall-tool apply|is-applied agent <directory>
       firewall-tool apply|is-applied node <storage address> <port>";

#[tokio::main]
async fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match run(&arguments).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run(arguments: &[&str]) -> Result<(), String> {
    match arguments {
        ["check-nas", directory] => {
            for finding in check_nas(&load_settings(directory)?).await {
                println!("{:?} {}: {}", finding.level, finding.name, finding.message);
            }
            Ok(())
        }
        ["apply", table @ ..] => nft::apply(&read_table(table)?)
            .await
            .map_err(|error| error.to_string()),
        ["is-applied", table @ ..] => {
            let is_applied = nft::is_applied(&read_table(table)?)
                .await
                .map_err(|error| error.to_string())?;
            println!("{is_applied}");
            Ok(())
        }
        _ => Err(USAGE.to_string()),
    }
}

fn read_table(arguments: &[&str]) -> Result<TableSpec, String> {
    match arguments {
        ["agent", directory] => {
            let settings = load_settings(directory)?;
            Ok(nft::agent_table(
                settings.storage_address,
                settings.nvme_port,
                settings.agent_port,
                &settings.allowed_clients,
            ))
        }
        ["node", storage_address, port] => {
            let storage_address = storage_address.parse().map_err(|_| USAGE)?;
            Ok(nft::node_table(
                storage_address,
                port.parse().map_err(|_| USAGE)?,
            ))
        }
        _ => Err(USAGE.to_string()),
    }
}

fn load_settings(directory: &str) -> Result<AgentSettings, String> {
    AgentSettings::load(Path::new(directory)).map_err(|error| error.to_string())
}
