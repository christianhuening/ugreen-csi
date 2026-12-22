//! Calls the kernel target and the fence from the command line. For the VM tests only.
//!
//! ```text
//! target-tool ADDRESS open-port | port-is-open | list
//! target-tool ADDRESS names VOLUME GENERATION NODE
//! target-tool ADDRESS export | status VOLUME GENERATION NODE FILE
//! target-tool ADDRESS withdraw VOLUME GENERATION FILE
//! target-tool ADDRESS announce-new-size VOLUME GENERATION
//! target-tool ADDRESS fence VOLUME GENERATION FILE SECONDS PROGRAM
//! ```
//!
//! `names` prints subsystem name, volume ID, host name and host ID in one line. `fence` calls the fencer again
//! and again until the volume is fenced, waits for so many seconds in each call, and prints every outcome.
//! PROGRAM is the ugreen-csi program that runs as the worker.

use std::error::Error;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use ugreen_csi::agent::fence::WorkerFencer;
use ugreen_csi::agent::nvmet::NvmetTarget;
use ugreen_csi::agent::target::{ExportSpec, FenceOutcome, Fencer, Target};
use ugreen_csi::names::{ExportName, Generation, InstanceId, host_identity, volume_id};
use uuid::Uuid;

const INSTANCE: InstanceId = InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));
const PORT: u16 = 4420;

#[tokio::main]
async fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match run(&arguments).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("target-tool: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    let [address, command, arguments @ ..] = arguments else {
        return Err("too few arguments".into());
    };
    let target = NvmetTarget::new(INSTANCE, address.parse::<IpAddr>()?, PORT);
    match (*command, arguments) {
        ("open-port", []) => target.open_port()?,
        ("port-is-open", []) => println!("{}", target.port_is_open()?),
        ("list", []) => {
            for export in target.list()? {
                println!("{} {:?}", export.name, export.status);
            }
        }
        ("names", [volume, generation, node]) => {
            let name = export_name(volume, generation)?;
            let host = host_identity(INSTANCE, node);
            println!("{name} {} {} {}", name.volume, host.nqn, host.id);
        }
        ("export", [volume, generation, node, file]) => {
            target.export(&export_spec(volume, generation, node, file)?)?;
        }
        ("status", [volume, generation, node, file]) => {
            let spec = export_spec(volume, generation, node, file)?;
            println!("{:?}", target.status(&spec)?);
        }
        ("withdraw", [volume, generation, file]) => {
            target.withdraw(&export_name(volume, generation)?, file.as_ref())?;
        }
        ("announce-new-size", [volume, generation]) => {
            target.announce_new_size(&export_name(volume, generation)?)?;
        }
        ("fence", [volume, generation, file, seconds, program]) => {
            let name = export_name(volume, generation)?;
            let wait = Duration::from_secs(seconds.parse()?);
            let fencer = WorkerFencer::new(*program);
            loop {
                let outcome = fencer.fence(&name, file.as_ref(), wait).await?;
                println!("{outcome:?}");
                if outcome == FenceOutcome::Fenced {
                    break;
                }
            }
        }
        _ => return Err("unknown command, or a wrong number of arguments".into()),
    }
    Ok(())
}

fn export_name(volume: &str, generation: &str) -> Result<ExportName, Box<dyn Error>> {
    Ok(ExportName {
        instance: INSTANCE,
        volume: volume_id(INSTANCE, volume),
        generation: Generation(generation.parse()?),
        // The tests use every generation only once.
        nonce: 0,
    })
}

fn export_spec(
    volume: &str,
    generation: &str,
    node: &str,
    file: &str,
) -> Result<ExportSpec, Box<dyn Error>> {
    Ok(ExportSpec {
        name: export_name(volume, generation)?,
        backing_file: PathBuf::from(file),
        host: host_identity(INSTANCE, node),
    })
}
