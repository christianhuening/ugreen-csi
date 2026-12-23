//! `agent run`: starts the agent in the only safe order, and keeps firewall and storage port in place.
//!
//! 1. The marker says that the NAS volume is mounted and which agent owns it.
//! 2. The lock says that no other agent works in the directory. Nothing has been changed until here.
//! 3. The start checks also load the kernel modules and mount configfs.
//! 4. [`Volumes::start`] compares records and kernel. It comes before the firewall, because it refuses to start if
//!    the kernel exports volumes of another agent, and then that agent's table must stay as well.
//! 5. The storage port of older settings is closed. If that is not possible, the agent ends here, so that the old
//!    port also keeps the old firewall table.
//! 6. The firewall table is applied and read back, or removed if the owner takes care of the firewall, and only then
//! 7. the storage port is opened and the controller is served.
//!
//! The agent can end at any point, also in the middle of an operation. The kernel goes on exporting, and the next
//! agent carries on from the records.

use std::convert::Infallible;
use std::fs;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

use super::admin::SOCKET;
use super::fence::WorkerFencer;
use super::files::{self, FilesError, VolumeFiles};
use super::lock::{DirectoryLock, LockError};
use super::nvmet::NvmetTarget;
use super::preflight::{Finding, Level, check_nas};
use super::server::{self, AdminService, AgentService, Certificates, ServerError};
use super::settings::{AgentSettings, Firewall, SettingsError};
use super::setup::TLS_DIRECTORY;
use super::target::{Target, TargetError};
use super::volumes::{AgentError, Volumes, VolumesSettings};
use crate::names::InstanceId;
use crate::nft::{self, NftError};
use crate::serve::{self, ServeError};

/// How long to wait for the NAS volume. A mount that comes later than the container is not visible in it, so the
/// agent then has to end and Docker has to start it again.
const MARKER_WAIT: Duration = Duration::from_secs(30);

/// How often to look at the firewall table and the storage port.
const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// This very program, even if its file has been replaced since it was started.
const OWN_PROGRAM: &str = "/proc/self/exe";

const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

#[derive(Debug, Error)]
pub enum RunError {
    #[error("cannot watch for signals: {0}")]
    Signals(io::Error),
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("cannot read the boot ID of the NAS from {BOOT_ID}: {0}")]
    BootId(io::Error),
    #[error("the NAS does not have what the agent needs. These checks have failed: {}", .0.join(", "))]
    ChecksFailed(Vec<&'static str>),
    #[error(transparent)]
    Volumes(#[from] AgentError),
    #[error(
        "{0}. After such a change, these nodes could not find their volumes any more. Put the old storage_address and \
         nvme_port back into agent.toml, start the agent, and detach all volumes before you change them. Or \
         restart the NAS: that ends all attachments"
    )]
    OutdatedPortInUse(TargetError),
    #[error(transparent)]
    Target(TargetError),
    #[error("cannot apply the firewall table: {0}")]
    Firewall(#[from] NftError),
    #[error(
        "the firewall table {0} was applied, but the kernel shows another one. Perhaps other software on the NAS \
         changes it"
    )]
    FirewallDiffers(&'static str),
    #[error(transparent)]
    Server(#[from] ServerError),
    #[error(transparent)]
    AdminSocket(#[from] ServeError),
    #[error("the agent has crashed: {0}")]
    Crashed(#[from] JoinError),
    #[error("the agent does not get any calls any more")]
    NoMoreCalls,
}

impl RunError {
    /// 2 stands for wrong arguments, as in every other command.
    pub fn exit_code(&self) -> u8 {
        if matches!(self, Self::Files(FilesError::MarkerMissing { .. })) {
            return 3;
        }
        if matches!(self, Self::Lock(LockError::Held { .. })) {
            return 4;
        }
        1
    }
}

impl From<TargetError> for RunError {
    fn from(error: TargetError) -> Self {
        if matches!(error, TargetError::OutdatedPortInUse { .. }) {
            Self::OutdatedPortInUse(error)
        } else {
            Self::Target(error)
        }
    }
}

/// Runs the agent until it is told to end. It then ends at once and changes nothing in the kernel.
///
/// Whoever calls this has to end the process afterwards without waiting for its threads: one of them may be waiting
/// for a disk that hangs.
pub async fn run(directory: &Path) -> Result<(), RunError> {
    if let Err(error) = allow_more_open_files() {
        tracing::warn!("cannot raise the limit of open files: {error}");
    }
    let stop = serve::stop_signal().map_err(RunError::Signals)?;
    tokio::select! {
        ended = start_and_serve(directory) => ended.map(|never| match never {}),
        () = stop => {
            tracing::info!("told to end. Attached volumes keep working without the agent");
            Ok(())
        }
    }
}

/// Raises the soft limit, usually 1024, to the hard one. The low value only protects programs that use `select`. The
/// agent needs some files for every program that it runs, also for every fence worker that hangs.
fn allow_more_open_files() -> io::Result<()> {
    let Rlimit { maximum, .. } = getrlimit(Resource::Nofile);
    let raised = Rlimit {
        current: maximum,
        maximum,
    };
    Ok(setrlimit(Resource::Nofile, raised)?)
}

async fn start_and_serve(directory: &Path) -> Result<Infallible, RunError> {
    let OpenDirectory {
        lock,
        settings,
        certificates,
        files,
        instance,
    } = open_when_mounted(directory, MARKER_WAIT).await?;
    // Operations can still be running when this function is dropped, so only the end of the process may end it.
    mem::forget(lock);
    tracing::info!(
        "version {}, instance {instance}, volumes in {}",
        env!("CARGO_PKG_VERSION"),
        directory.display()
    );
    let boot_id = read_boot_id().map_err(RunError::BootId)?;
    judge(&check_nas(&settings).await)?;

    let storage = SocketAddr::new(settings.storage_address, settings.nvme_port);
    let target = NvmetTarget::new(instance, storage.ip(), storage.port());
    let fencer = WorkerFencer::new(OWN_PROGRAM);
    let (obstacle_sender, obstacle) = watch::channel(Some("it is just starting".to_string()));
    let volumes = Volumes::start(VolumesSettings::new(
        files, instance, target, fencer, boot_id, obstacle,
    ))
    .await?;

    let guard = Guard {
        settings: settings.clone(),
        volumes: volumes.clone(),
        obstacle: obstacle_sender,
    };
    guard.with_target(Target::close_outdated_port).await?;
    guard.remove_unused_table().await;
    for repaired in guard.put_in_place().await? {
        tracing::info!("{repaired} is in place now");
    }
    guard.obstacle.send_replace(None);

    let controller_address = SocketAddr::new(settings.storage_address, settings.agent_port);
    let serve_controller = server::serve_controller(
        server::listen(controller_address)?,
        certificates,
        AgentService {
            volumes: volumes.clone(),
            instance,
            storage,
        },
    );
    let admin_routes = AdminService::new(volumes, instance, settings).into_routes();
    let serve_owner =
        serve::on_private_unix_socket(Path::new(SOCKET), admin_routes, std::future::pending());
    tracing::info!("ready. The controller reaches the agent at {controller_address}");
    tokio::select! {
        ended = serve_controller => ended?,
        ended = serve_owner => ended?,
        never = guard.keep_in_place() => match never {},
    }
    Err(RunError::NoMoreCalls)
}

/// What the agent needs from its volume directory.
#[derive(Debug)]
struct OpenDirectory {
    lock: DirectoryLock,
    settings: AgentSettings,
    certificates: Certificates,
    files: VolumeFiles,
    instance: InstanceId,
}

/// Waits for the marker for a while, because Docker can be faster than the NAS volume.
async fn open_when_mounted(directory: &Path, wait: Duration) -> Result<OpenDirectory, RunError> {
    let deadline = Instant::now() + wait;
    let mut is_waiting = false;
    loop {
        let path = directory.to_path_buf();
        let opened = tokio::task::spawn_blocking(move || open(&path)).await?;
        let marker_is_missing = matches!(
            opened,
            Err(RunError::Files(FilesError::MarkerMissing { .. }))
        );
        // `agent init` keeps the lock for a moment after it has written the marker.
        let init_is_finishing =
            is_waiting && matches!(opened, Err(RunError::Lock(LockError::Held { .. })));
        if !(marker_is_missing || init_is_finishing) || Instant::now() >= deadline {
            return opened;
        }
        if !is_waiting {
            tracing::warn!(
                "there is no marker in {} yet, waiting for the NAS volume",
                directory.display()
            );
        }
        is_waiting = true;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn open(directory: &Path) -> Result<OpenDirectory, RunError> {
    // First, so that no lock file appears where the NAS volume is not mounted.
    VolumeFiles::instance(directory)?;
    // Whoever can replace the certificates controls an agent that is as powerful as root.
    for private_directory in [directory, &directory.join(TLS_DIRECTORY)] {
        files::require_own_directory(private_directory)?;
    }
    let lock = DirectoryLock::take(directory)?;
    let settings = AgentSettings::load(directory)?;
    let certificates = Certificates::load(directory)?;
    let (files, instance) = VolumeFiles::open(directory)?;
    Ok(OpenDirectory {
        lock,
        settings,
        certificates,
        files,
        instance,
    })
}

fn read_boot_id() -> io::Result<Uuid> {
    let text = fs::read_to_string(BOOT_ID)?;
    text.trim().parse().map_err(io::Error::other)
}

/// Reports all findings, also the good ones: they name for example the clients that the firewall ignores.
fn judge(findings: &[Finding]) -> Result<(), RunError> {
    let mut failed = Vec::new();
    for Finding {
        name,
        level,
        message,
    } in findings
    {
        match level {
            Level::Pass => tracing::info!("check {name}: {message}"),
            Level::Warn => tracing::warn!("check {name}: {message}"),
            Level::Fail => {
                tracing::error!("check {name}: {message}");
                failed.push(*name);
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(RunError::ChecksFailed(failed))
    }
}

/// Keeps strangers away from the storage port, and the port open.
struct Guard {
    settings: AgentSettings,
    volumes: Arc<Volumes<NvmetTarget, WorkerFencer>>,
    /// Tells [`Volumes`] why no volume may be attached at the moment.
    obstacle: watch::Sender<Option<String>>,
}

impl Guard {
    /// Checks everything again and again, repairs it, and allows new attachments only while it is in place.
    async fn keep_in_place(&self) -> Infallible {
        let mut checks = tokio::time::interval_at(Instant::now() + CHECK_INTERVAL, CHECK_INTERVAL);
        checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut reported_problem = None;
        loop {
            checks.tick().await;
            let problem = match self.put_in_place().await {
                Ok(repaired) => {
                    for name in repaired {
                        tracing::warn!("{name} was missing or changed. The agent has put it back");
                    }
                    None
                }
                Err(error) => Some(error.to_string()),
            };
            // Once, and not every 30 seconds.
            if problem != reported_problem {
                match &problem {
                    Some(problem) => {
                        tracing::error!(
                            "no volume can be attached until this is solved: {problem}"
                        );
                    }
                    None => tracing::info!("volumes can be attached again"),
                }
            }
            reported_problem.clone_from(&problem);
            self.obstacle.send_replace(problem);
        }
    }

    /// If the owner takes care of the firewall, removes the table that the agent has applied before the owner has changed
    /// that. Otherwise it would go on dropping what comes from every new node, whatever the owner's own rules say.
    async fn remove_unused_table(&self) {
        match self.settings.firewall {
            Firewall::Managed => return,
            Firewall::External => {}
        }
        let table = self.settings.firewall_table();
        match nft::remove(&table).await {
            Ok(true) => tracing::info!(
                "removed the agent's own firewall table {}, because agent.toml says firewall = \"external\"",
                table.name
            ),
            Ok(false) => {}
            // No reason to stop: the owner may have chosen this because nft does not work here.
            Err(error) => tracing::warn!(
                "cannot find out whether the agent's own firewall table is still there from earlier settings: {error}. \
                 If it is, new nodes do not reach the ports. Remove it with: nft delete table inet {}",
                table.name
            ),
        }
    }

    /// Makes sure of the firewall table first and then of the port, and returns what was not in place.
    async fn put_in_place(&self) -> Result<Vec<&'static str>, RunError> {
        let mut repaired = Vec::new();
        let is_managed = match self.settings.firewall {
            Firewall::Managed => true,
            Firewall::External => false,
        };
        let table = self.settings.firewall_table();
        if is_managed && !nft::is_applied(&table).await? {
            // Already now, because nft may take its time.
            let obstacle = "the firewall table is not in place".to_string();
            self.obstacle.send_replace(Some(obstacle));
            nft::apply(&table).await?;
            if !nft::is_applied(&table).await? {
                return Err(RunError::FirewallDiffers(table.name));
            }
            repaired.push("the firewall table");
        }
        if !self.with_target(Target::port_is_open).await? {
            self.with_target(Target::open_port).await?;
            repaired.push("the storage port");
        }
        Ok(repaired)
    }

    /// Calls the kernel's target on a thread of its own, because that blocks.
    async fn with_target<R: Send + 'static>(
        &self,
        call: fn(&NvmetTarget) -> Result<R, TargetError>,
    ) -> Result<R, RunError> {
        let volumes = self.volumes.clone();
        let called = tokio::task::spawn_blocking(move || call(volumes.target()));
        Ok(called.await??)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::agent::lock::tests::take_after_release;
    use crate::agent::setup::init;
    use crate::test_log;

    fn initialise(directory: &Path) {
        let clients = ["192.0.2.11/32".parse().unwrap()];
        init(directory, "192.0.2.10".parse().unwrap(), &clients).unwrap();
        drop(take_after_release(directory).unwrap());
    }

    #[tokio::test]
    async fn without_a_marker_the_agent_gives_up_and_leaves_nothing_behind() {
        test_log::start();
        let directory = tempfile::tempdir().unwrap();
        let wait = Duration::from_millis(1);
        let error = open_when_mounted(directory.path(), wait).await.unwrap_err();
        assert_eq!(error.exit_code(), 3, "{error}");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn agent_waits_for_a_nas_volume_that_is_mounted_late() {
        test_log::start();
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("ugreen-csi");
        let mounting = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            initialise(&directory);
        };
        let opening = open_when_mounted(&directory, Duration::from_secs(60));
        let (opened, ()) = tokio::join!(opening, mounting);
        assert_eq!(opened.unwrap().settings.directory, directory);
    }

    #[tokio::test]
    async fn waiting_agent_lets_init_finish() {
        test_log::start();
        let directory = tempfile::tempdir().unwrap();
        initialise(directory.path());
        let marker = directory.path().join("marker.json");
        let hidden_marker = directory.path().join("marker.away");
        fs::rename(&marker, &hidden_marker).unwrap();
        let lock_of_init = DirectoryLock::take(directory.path()).unwrap();
        let finishing_init = async {
            while test_log::lines_with(directory.path().to_str().unwrap()).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            fs::rename(&hidden_marker, &marker).unwrap();
            // Long enough for the agent to look again.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            drop(lock_of_init);
        };
        let opening = open_when_mounted(directory.path(), Duration::from_secs(60));
        let (opened, ()) = tokio::join!(opening, finishing_init);
        opened.unwrap();
    }

    #[tokio::test]
    async fn directory_that_others_can_change_stops_the_agent() {
        test_log::start();
        let inside = |directory: &Path| directory.join(TLS_DIRECTORY);
        for changed_directory in [Path::to_path_buf, inside] {
            let directory = tempfile::tempdir().unwrap();
            initialise(directory.path());
            let changed_directory = changed_directory(directory.path());
            fs::set_permissions(&changed_directory, Permissions::from_mode(0o777)).unwrap();
            let opened = open_when_mounted(directory.path(), MARKER_WAIT).await;
            let error = opened.unwrap_err().to_string();
            let remedy = format!("chmod 700 {}", changed_directory.display());
            assert!(error.ends_with(&remedy), "{error}");
        }
    }

    #[test]
    fn soft_limit_of_open_files_becomes_the_hard_one() {
        let Rlimit { maximum, .. } = getrlimit(Resource::Nofile);
        // Only one less, because the other tests of this process open files at the same time.
        let current = Some(maximum.unwrap_or(1 << 20) - 1);
        setrlimit(Resource::Nofile, Rlimit { current, maximum }).unwrap();
        allow_more_open_files().unwrap();
        let limit = getrlimit(Resource::Nofile);
        assert_eq!((limit.current, limit.maximum), (maximum, maximum));
    }

    #[tokio::test]
    async fn second_agent_in_a_directory_gives_up_at_once() {
        test_log::start();
        let directory = tempfile::tempdir().unwrap();
        initialise(directory.path());
        let _first = open_when_mounted(directory.path(), MARKER_WAIT)
            .await
            .unwrap();
        let started = Instant::now();
        let error = open_when_mounted(directory.path(), MARKER_WAIT)
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(error.exit_code(), 4, "{error}");
        assert!(
            error
                .to_string()
                .contains(directory.path().to_str().unwrap())
        );
    }

    #[test]
    fn only_failed_checks_stop_the_agent() {
        test_log::start();
        let passed = Finding::pass("kernel", "6.18.15");
        let warning = Finding::warn("firewall", "missing");
        judge(&[passed.clone(), warning.clone()]).unwrap();
        let failures = ["volume", "nvmet"].map(|name| Finding::fail(name, "missing"));
        let findings = [&[passed, warning], &failures[..]].concat();
        let error = judge(&findings).unwrap_err();
        assert!(error.to_string().ends_with(": volume, nvmet"), "{error}");
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn boot_id_can_be_read() {
        assert_eq!(read_boot_id().unwrap(), read_boot_id().unwrap());
    }
}
