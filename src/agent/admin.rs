//! The owner's commands: `agent status`, `volumes`, `detach`, `delete` and `accept-write-loss`. They run inside the
//! agent's container, and the running agent carries them out.

use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use thiserror::Error;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint};
use tonic::{Response, Status};

use crate::names::VolumeId;
use crate::proto::agent::agent_admin_client::AgentAdminClient;
use crate::proto::agent::{
    AcceptWriteLossRequest, Check, DeleteVolumeRequest, DetachVolumeRequest, GetStatusRequest,
    GetStatusResponse, ListVolumesRequest, Volume, VolumeState,
};

/// Where the running agent listens for these commands.
pub const SOCKET: &str = "/run/ugreen-csi/agent.sock";

/// The agent answers after 60 seconds at the latest, also if a disk of the NAS hangs. It then goes on by itself.
const ANSWER_LIMIT: Duration = Duration::from_secs(110);

#[derive(Debug, Error)]
pub enum AdminError {
    #[error(
        "cannot reach the agent at {SOCKET}: {0}. Run this in the agent's container. If the agent does not start, \
         its log says why"
    )]
    NoAgent(io::Error),
    #[error("{0}")]
    Refused(String),
    #[error(
        "the agent has not answered in time. It may still be working on it, `agent status` shows that"
    )]
    NoAnswer,
    #[error("the volume ID was not repeated, so nothing was deleted")]
    NotConfirmed,
    #[error("not everything is as it should be, see above")]
    ChecksFailed,
    #[error("cannot use the terminal: {0}")]
    Terminal(#[from] io::Error),
}

/// Shows the checks of the NAS and all volumes. Fails if a check has failed.
pub async fn status() -> Result<(), AdminError> {
    let mut agent = connect().await?;
    let status = answer(agent.get_status(GetStatusRequest {})).await?;
    print(&describe_status(&status))?;
    let volumes = answer(agent.list_volumes(ListVolumesRequest {})).await?;
    print(&format!("\n{}", describe_volumes(&volumes.volumes)))?;
    if status.checks.iter().all(|check| check.passed) {
        Ok(())
    } else {
        Err(AdminError::ChecksFailed)
    }
}

pub async fn volumes() -> Result<(), AdminError> {
    let mut agent = connect().await?;
    let volumes = answer(agent.list_volumes(ListVolumesRequest {})).await?;
    print(&describe_volumes(&volumes.volumes))
}

/// Cuts off whichever node holds the volume.
pub async fn detach(volume: VolumeId) -> Result<(), AdminError> {
    let mut agent = connect().await?;
    let request = DetachVolumeRequest {
        volume_id: volume.to_string(),
    };
    answer(agent.detach_volume(request)).await?;
    print(&format!(
        "Volume {volume} is detached. If the cluster still uses it, Kubernetes attaches it again within about a \
         minute.\n"
    ))
}

/// Deletes a volume with its data. Asks for the ID once more if `confirmation` does not contain it.
pub async fn delete(volume: VolumeId, confirmation: Option<VolumeId>) -> Result<(), AdminError> {
    let mut agent = connect().await?;
    let confirmation = match confirmation {
        Some(confirmation) => confirmation.to_string(),
        None => {
            let volumes = answer(agent.list_volumes(ListVolumesRequest {})).await?;
            let mut volumes = volumes.volumes;
            volumes.retain(|candidate| candidate.volume_id == volume.to_string());
            if volumes.is_empty() {
                return Err(AdminError::Refused(format!("there is no volume {volume}")));
            }
            print(&format!(
                "{}\nThis deletes the volume and all of its data for good. Type its ID again to go on: ",
                describe_volumes(&volumes)
            ))?;
            read_line().await?
        }
    };
    if confirmation != volume.to_string() {
        return Err(AdminError::NotConfirmed);
    }
    let request = DeleteVolumeRequest {
        volume_id: volume.to_string(),
    };
    answer(agent.delete_volume(request)).await?;
    print(&format!("Volume {volume} is deleted.\n"))
}

/// Unlocks a volume that the NAS could not write back to its disks.
pub async fn accept_write_loss(volume: VolumeId) -> Result<(), AdminError> {
    let mut agent = connect().await?;
    let request = AcceptWriteLossRequest {
        volume_id: volume.to_string(),
    };
    answer(agent.accept_write_loss(request)).await?;
    print(&format!(
        "Volume {volume} can be attached again, with what is on the disk of the NAS.\n"
    ))
}

async fn connect() -> Result<AgentAdminClient<Channel>, AdminError> {
    // The library's own error does not say what is wrong with the socket.
    UnixStream::connect(Path::new(SOCKET))
        .await
        .map(drop)
        .map_err(AdminError::NoAgent)?;
    let no_agent = |error| AdminError::NoAgent(io::Error::other(error));
    let channel = Endpoint::from_shared(format!("unix://{SOCKET}")).map_err(no_agent)?;
    let channel = channel.connect().await.map_err(no_agent)?;
    Ok(AgentAdminClient::new(channel))
}

async fn answer<Answer>(
    call: impl Future<Output = Result<Response<Answer>, Status>>,
) -> Result<Answer, AdminError> {
    match tokio::time::timeout(ANSWER_LIMIT, call).await {
        Ok(Ok(response)) => Ok(response.into_inner()),
        Ok(Err(status)) => Err(AdminError::Refused(status.message().to_string())),
        Err(_elapsed) => Err(AdminError::NoAnswer),
    }
}

/// Not with `print!`, which would crash if nobody reads the output to its end.
fn print(text: &str) -> Result<(), AdminError> {
    let mut output = io::stdout().lock();
    output.write_all(text.as_bytes())?;
    output.flush()?;
    Ok(())
}

async fn read_line() -> Result<String, AdminError> {
    let reading = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map(|_length| line)
    });
    let line = reading.await.map_err(io::Error::from)??;
    Ok(line.trim().to_string())
}

fn describe_status(status: &GetStatusResponse) -> String {
    let mut text = format!(
        "ugreen-csi agent {}, instance {}\n\n",
        status.agent_version, status.instance_id
    );
    let width = column_width(status.checks.iter().map(|check| check.name.as_str()));
    for Check {
        name,
        passed,
        message,
        warning,
    } in &status.checks
    {
        let result = match (passed, warning) {
            (true, false) => "ok     ",
            (true, true) => "warning",
            (false, _) => "FAILED ",
        };
        text += &format!("{result}  {name:width$}  {message}\n");
    }
    if status.total_bytes > 0 {
        text += &format!(
            "\nThe NAS volume has {} free of {}.\n",
            size(status.free_bytes),
            size(status.total_bytes)
        );
    }
    text
}

fn describe_volumes(volumes: &[Volume]) -> String {
    describe_volumes_at(volumes, SystemTime::now())
}

fn describe_volumes_at(volumes: &[Volume], now: SystemTime) -> String {
    if volumes.is_empty() {
        return "There are no volumes.\n".to_string();
    }
    let mut rows = vec![["VOLUME", "SIZE", "CLAIM", "AGE", "STATE"].map(str::to_string)];
    rows.extend(volumes.iter().map(|volume| describe_volume(volume, now)));
    let widths: [usize; 5] =
        std::array::from_fn(|column| column_width(rows.iter().map(|row| row[column].as_str())));
    let lines = rows.iter().map(|row| {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        format!("{}\n", cells.join("  ").trim_end())
    });
    lines.collect()
}

fn describe_volume(volume: &Volume, now: SystemTime) -> [String; 5] {
    let id = volume.volume_id.clone();
    if !volume.error.is_empty() {
        let unknown = || "?".to_string();
        let state = format!("UNUSABLE: {}", volume.error);
        return [id, unknown(), unknown(), unknown(), state];
    }
    let claim = if volume.claim_name.is_empty() {
        volume.name.clone()
    } else {
        format!("{}/{}", volume.claim_namespace, volume.claim_name)
    };
    [
        id,
        size(volume.size_bytes),
        claim,
        age(volume, now),
        state(volume),
    ]
}

fn state(volume: &Volume) -> String {
    let node = &volume.attached_node;
    let mut text = match volume.state() {
        VolumeState::Unspecified => "unknown".to_string(),
        VolumeState::Detached if volume.interrupted_node.is_empty() => "detached".to_string(),
        VolumeState::Detached => format!(
            "detached, was attached to {} until the NAS or the agent restarted",
            volume.interrupted_node
        ),
        VolumeState::Attaching => format!("attaching to {node}"),
        VolumeState::Attached => format!("attached to {node}"),
        VolumeState::Detaching => {
            format!("NOT FENCED: detaching from {node}, which may still write")
        }
        VolumeState::Deleting => "deleting, not finished: delete it again".to_string(),
    };
    if volume.write_back_failed {
        text += &format!(
            "; LOCKED: the NAS could not write it to its disks. Check them, then run \
             `ugreen-csi agent accept-write-loss {}`",
            volume.volume_id
        );
    }
    text
}

/// The time since the volume was created, in its largest unit. The clock of the NAS may have been wrong.
fn age(volume: &Volume, now: SystemTime) -> String {
    let created_at = volume
        .created_at
        .and_then(|created_at| SystemTime::try_from(created_at).ok());
    let Some(Ok(age)) = created_at.map(|created_at| now.duration_since(created_at)) else {
        return "?".to_string();
    };
    let minutes = age.as_secs() / 60;
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        1440.. => format!("{}d", minutes / 1440),
    }
}

/// Volumes have whole mebibytes. Everything larger is shown with one digit after the point.
fn size(bytes: u64) -> String {
    let mebibytes = bytes >> 20;
    let (unit, shift) = match mebibytes {
        0..1024 => return format!("{mebibytes} MiB"),
        1024..0x10_0000 => ("GiB", 10),
        0x10_0000.. => ("TiB", 20),
    };
    let tenths = (mebibytes * 10) >> shift;
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

fn column_width<'a>(cells: impl Iterator<Item = &'a str>) -> usize {
    cells.map(|cell| cell.chars().count()).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "c49f7492-b056-5a64-bf87-0008eb674168";

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn volume(state: VolumeState) -> Volume {
        Volume {
            volume_id: ID.to_string(),
            name: "pvc-1".to_string(),
            size_bytes: 10 << 30,
            claim_namespace: "databases".to_string(),
            claim_name: "postgres".to_string(),
            created_at: Some((now() - Duration::from_secs(3 * 24 * 60 * 60 + 5)).into()),
            state: state.into(),
            ..Volume::default()
        }
    }

    #[test]
    fn volumes_are_shown_as_a_table() {
        assert_eq!(describe_volumes_at(&[], now()), "There are no volumes.\n");

        let attached = Volume {
            attached_node: "node-1".to_string(),
            ..volume(VolumeState::Attached)
        };
        let without_claim = Volume {
            size_bytes: 16 << 20,
            claim_namespace: String::new(),
            claim_name: String::new(),
            ..volume(VolumeState::Detached)
        };
        let damaged = Volume {
            volume_id: ID.to_string(),
            error: "volume.json is missing".to_string(),
            ..Volume::default()
        };
        assert_eq!(
            describe_volumes_at(&[attached, without_claim, damaged], now()),
            format!(
                "\
VOLUME                                SIZE      CLAIM               AGE  STATE
{ID}  10.0 GiB  databases/postgres  3d   attached to node-1
{ID}  16 MiB    pvc-1               3d   detached
{ID}  ?         ?                   ?    UNUSABLE: volume.json is missing
"
            )
        );
    }

    #[test]
    fn everything_that_needs_the_owner_is_named() {
        let interrupted = Volume {
            interrupted_node: "node-1".to_string(),
            ..volume(VolumeState::Detached)
        };
        assert_eq!(
            state(&interrupted),
            "detached, was attached to node-1 until the NAS or the agent restarted"
        );
        let hanging = Volume {
            attached_node: "node-1".to_string(),
            ..volume(VolumeState::Detaching)
        };
        assert!(state(&hanging).starts_with("NOT FENCED: detaching from node-1"));
        let locked = Volume {
            write_back_failed: true,
            ..volume(VolumeState::Detached)
        };
        let command = format!("`ugreen-csi agent accept-write-loss {ID}`");
        assert!(state(&locked).contains(&command));
    }

    #[test]
    fn age_has_one_unit() {
        let with_age = |seconds| Volume {
            created_at: Some((now() - Duration::from_secs(seconds)).into()),
            ..Volume::default()
        };
        for (seconds, expected) in [
            (0, "0m"),
            (59 * 60 + 59, "59m"),
            (60 * 60, "1h"),
            (24 * 60 * 60 - 1, "23h"),
            (400 * 24 * 60 * 60, "400d"),
        ] {
            assert_eq!(age(&with_age(seconds), now()), expected);
        }
        // The clock was wrong when the volume was created, or is wrong now.
        assert_eq!(age(&with_age(0), now() - Duration::from_secs(1)), "?");
        assert_eq!(age(&Volume::default(), now()), "?");
    }

    #[test]
    fn sizes_have_a_fitting_unit() {
        for (bytes, expected) in [
            (0, "0 MiB"),
            (16 << 20, "16 MiB"),
            (1 << 30, "1.0 GiB"),
            ((1 << 40) - (1 << 20), "1023.9 GiB"),
            (3 << 39, "1.5 TiB"),
            (u64::MAX, "16777215.9 TiB"),
        ] {
            assert_eq!(size(bytes), expected);
        }
    }

    #[test]
    fn status_shows_every_check_with_its_message() {
        let check = |name: &str, passed, warning| Check {
            name: name.to_string(),
            passed,
            message: format!("about {name}"),
            warning,
        };
        let status = GetStatusResponse {
            agent_version: "0.1.0".to_string(),
            instance_id: ID.to_string(),
            checks: vec![
                check("kernel", true, false),
                check("firewall", true, true),
                check("volume", false, false),
            ],
            total_bytes: 4 << 40,
            free_bytes: 512 << 30,
        };
        assert_eq!(
            describe_status(&status),
            format!(
                "\
ugreen-csi agent 0.1.0, instance {ID}

ok       kernel    about kernel
warning  firewall  about firewall
FAILED   volume    about volume

The NAS volume has 512.0 GiB free of 4.0 TiB.
"
            )
        );
    }
}
