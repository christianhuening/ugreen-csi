//! Runs single building blocks of the node plugin from the command line. Only for the VM tests.

use std::error::Error;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use ugreen_csi::names::{ExportName, Generation, VolumeId, host_identity};
use ugreen_csi::node::check::decide;
use ugreen_csi::node::filesystem::{self, CheckResult};
use ugreen_csi::node::helper;
use ugreen_csi::node::mounts::{self, MountOptions};
use ugreen_csi::node::nvme::{ConnectRequest, Disk, NvmeHost, TunedDisk};
use ugreen_csi::node::stage_record::StageRecords;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some(helper::SUBCOMMAND) {
        return helper::main(std::env::args_os().skip(2));
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let host = NvmeHost::default();
    match arguments.as_slice() {
        ["host-name", export, node_name] => {
            let export: ExportName = export.parse()?;
            println!("{}", host_identity(export.instance, node_name).nqn);
        }
        ["connect", export, node_name, address, port] => {
            let export: ExportName = export.parse()?;
            let request = ConnectRequest {
                export,
                address: address.parse()?,
                port: port.parse()?,
                host: host_identity(export.instance, node_name),
            };
            println!("{}", host.connect(&request).await?.controller);
        }
        ["connections", volume] => {
            for connection in host.connections_of(volume.parse()?)? {
                println!("{connection}");
            }
        }
        ["delete", volume, seconds] => {
            for connection in host.connections_of(volume.parse()?)? {
                host.delete_and_wait(&connection, wait(seconds)?).await?;
            }
        }
        ["rescan", volume] => {
            for connection in host.connections_of(volume.parse()?)? {
                host.rescan(&connection)?;
            }
        }
        ["find", export, seconds] => {
            let export: ExportName = export.parse()?;
            let disk = host
                .find_disk(&export, export.volume, wait(seconds)?)
                .await?;
            println!("{}", disk.name);
        }
        ["disk-use", export, name, device, seconds] => {
            let disk = Disk {
                name: (*name).to_string(),
                device: device.parse()?,
                export: export.parse()?,
            };
            println!("{:?}", host.disk_use(&disk, wait(seconds)?).await?);
        }
        ["tune", export] => {
            find_and_tune(&host, export).await?;
        }
        ["check", export] => {
            let disk = find_and_tune(&host, export).await?;
            match filesystem::check(disk).await? {
                CheckResult::Checked(_) => println!("checked"),
                CheckResult::NoFileSystem => println!("no file system"),
                CheckResult::Damaged(report) => println!("damaged: {report}"),
            }
        }
        ["stage", export, staging, plugin_directory, options @ ..] => {
            let options = MountOptions::parse(options)?;
            let records = StageRecords::open(Path::new(plugin_directory))?;
            let disk = find_and_tune(&host, export).await?;
            match filesystem::check(disk).await? {
                CheckResult::Checked(disk) => {
                    let staging = Path::new(staging);
                    let mount = mounts::mount_ext4(disk, &records, staging, &options).await?;
                    println!("{}", mount.device);
                }
                CheckResult::NoFileSystem => return Err("no file system".into()),
                CheckResult::Damaged(report) => return Err(format!("damaged: {report}").into()),
            }
        }
        ["decide", volume, generation, staging, plugin_directory] => {
            let volume: VolumeId = volume.parse()?;
            let records = StageRecords::open(Path::new(plugin_directory))?;
            let mount = mounts::top_mount(Path::new(staging))?;
            let found = host.staged_disk(volume, mount.as_ref(), &records)?;
            let action = decide(&found, Generation(generation.parse()?));
            println!("{action:?}");
        }
        [
            "clone",
            staging,
            target,
            access @ ("read-write" | "read-only"),
        ] => {
            let staging = mounts::top_mount(Path::new(staging))?.ok_or("nothing is staged")?;
            mounts::place_private_clone(&staging, Path::new(target), *access == "read-only")?;
        }
        ["unmount", path, seconds] => {
            mounts::unmount_all(Path::new(path), wait(seconds)?).await?;
        }
        ["sync", path, seconds] => {
            filesystem::sync(Path::new(path), wait(seconds)?, |_reason| {}).await?;
        }
        ["grow", volume, required_bytes, seconds] => {
            let required_bytes = Some(required_bytes.parse()?).filter(|bytes| *bytes != 0);
            for disk in host.disks_of(volume.parse()?)? {
                filesystem::grow_if_smaller(&host, &disk, required_bytes, wait(seconds)?).await?;
            }
        }
        ["apply-group", root, group] => {
            filesystem::apply_group(Path::new(root), group.parse()?).await?;
        }
        unknown => return Err(format!("unknown command {unknown:?}").into()),
    }
    Ok(())
}

fn wait(seconds: &str) -> Result<Duration, Box<dyn Error>> {
    Ok(Duration::from_secs(seconds.parse()?))
}

async fn find_and_tune(host: &NvmeHost, export: &str) -> Result<TunedDisk, Box<dyn Error>> {
    let export: ExportName = export.parse()?;
    let disk = host
        .find_disk(&export, export.volume, Duration::from_secs(10))
        .await?;
    Ok(host.tune(&disk).await?)
}
