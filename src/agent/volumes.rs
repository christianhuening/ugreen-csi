//! The state machine of the volumes: it brings files, records and exports together, and makes sure that a volume
//! never has two writers.
//!
//! ```text
//!  detached --> attaching --> attached
//!      ^            |             |
//!      |            v             |
//!      +------- detaching <-------+
//!  detached --> deleting --> (gone)
//! ```
//!
//! # The rules that everything here follows
//!
//! - **The record comes first.** A new state is safely on disk before the agent acts on it, and before it reports
//!   success. So whatever the kernel exports, a record on the disk names it, and an agent that starts after a crash
//!   knows what to look for. The other way round, `detached` is stored only after the fence.
//! - **A new export always comes after the fence of the old one**, also if the old one was never finished.
//! - **Nothing is ordered by the clock.** Generations say what is newer, and the boot ID says whether the NAS has
//!   restarted since.
//! - **One operation at a time for each volume**, in a task of its own that holds the volume's lock until its work
//!   has really ended, whatever its caller does. A disk that hangs can hold up an export for hours. If the lock were
//!   free meanwhile, a fence would find nothing to do, and the export would appear after it.
//!
//! # What the agent keeps in memory
//!
//! The last record that was stored for each volume. So listing the volumes never waits for a disk.
//!
//! After an error the disk may hold either the old record or the new one. Then the agent keeps the old one and
//! stores it again before the next operation does anything.
//!
//! In the same way it remembers that the NAS could not write a volume back to its disk, until it has made sure of the
//! note about that. Linux reports such an error only once, so nothing else is done with the volume before.

use std::collections::BTreeMap;
use std::panic;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use thiserror::Error;
use tokio::sync::{OwnedMutexGuard, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;
use uuid::Uuid;

use super::files::{FilesError, FreeSpaceMargin, Space, VolumeFiles};
use super::record::{
    AgentDetachReason, Attachment, ClaimReference, FORMAT_VERSION, Interrupted, RecordError,
    VolumeRecord, VolumeState,
};
use super::step_hook::StepHook;
use super::target::{
    ExportSpec, ExportStatus, FenceError, FenceOutcome, Fencer, Target, TargetError,
};
use crate::names::{
    ExportName, Generation, HostIdentity, InstanceId, VolumeId, host_identity, volume_id,
};
use crate::volume_size::rounded_size;

/// How long a caller waits for an operation before it gets an answer. The controller itself gives up after 110
/// seconds, and the answer "not fenced" has to reach it before.
const ANSWER_LIMIT: Duration = Duration::from_secs(60);

/// How often `Attach` has to be answered for a generation before the volume is reported as attached. Until then
/// Kubernetes asks again. Otherwise it would never do so if the first answer got lost.
const ANSWERS_BEFORE_REPORT: u8 = 3;

/// Why no volume may be attached at the moment, or `None` if nothing speaks against it.
pub type Obstacle = watch::Receiver<Option<String>>;

/// What the agent needs to manage its volumes.
pub struct VolumesSettings<T, F> {
    files: VolumeFiles,
    instance: InstanceId,
    target: T,
    fencer: F,
    boot_id: Uuid,
    obstacle: Obstacle,
    answer_limit: Duration,
    now: fn() -> SystemTime,
    steps: StepHook,
}

impl<T: Target, F: Fencer> VolumesSettings<T, F> {
    /// `files` and `instance` are what [`VolumeFiles::open`] returns. `boot_id` identifies the current boot of the
    /// NAS and comes from `/proc/sys/kernel/random/boot_id`.
    pub fn new(
        files: VolumeFiles,
        instance: InstanceId,
        target: T,
        fencer: F,
        boot_id: Uuid,
        obstacle: Obstacle,
    ) -> Self {
        Self {
            files,
            instance,
            target,
            fencer,
            boot_id,
            obstacle,
            answer_limit: ANSWER_LIMIT,
            now: SystemTime::now,
            steps: StepHook::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateRequest {
    /// The name that Kubernetes chose. The volume's ID is derived from it.
    pub csi_name: String,
    pub size_bytes: u64,
    pub claim: Option<ClaimReference>,
}

/// What a node needs to connect, apart from the address of the NAS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentView {
    /// Contains the volume and the generation.
    pub export: ExportName,
    /// The identity with which the node has to connect.
    pub host: HostIdentity,
}

/// A volume as the agent shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeView {
    pub id: VolumeId,
    /// Or why the record cannot be used. Everything but the ID is unknown then.
    pub record: Result<VolumeRecord, String>,
    /// The NAS could not write the volume to its disk, and nobody has accepted that yet.
    pub write_back_failed: bool,
}

impl VolumeView {
    /// The node of the attachment, also while it is attaching or detaching.
    pub fn attached_node(&self) -> Option<&str> {
        let attachment = self.record.as_ref().ok()?.state.attachment()?;
        Some(&attachment.node)
    }

    /// The node to which the volume is attached as far as Kubernetes may know.
    pub fn reported_node(&self) -> Option<&str> {
        match &self.record.as_ref().ok()?.state {
            VolumeState::Attached {
                attachment,
                answers,
            } if *answers >= ANSWERS_BEFORE_REPORT => Some(&attachment.node),
            VolumeState::Detached
            | VolumeState::Attaching(_)
            | VolumeState::Attached { .. }
            | VolumeState::Detaching(_)
            | VolumeState::Deleting => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AgentError {
    #[error("there is no such volume")]
    NotFound,
    #[error("the volume exists already with another size")]
    AlreadyExists,
    #[error("the volume is attached to node {node}")]
    AttachedElsewhere { node: String },
    /// Also for a volume that lost its node at a restart of the NAS, and will be attached there again.
    #[error("the volume belongs to node {node} and has to be detached first")]
    InUse { node: String },
    #[error("an earlier operation on the volume has not finished yet")]
    Busy,
    #[error(
        "the NAS volume is too full: volumes can take only {available} more bytes, because {} have to stay free",
        FreeSpaceMargin::STANDARD
    )]
    NoSpace { available: u64 },
    /// Not even a record fits. The text comes from [`FilesError::NoSpaceForRecord`].
    #[error("{0}")]
    NoSpaceForRecord(String),
    /// See [`Obstacle`].
    #[error("the agent attaches no volumes at the moment: {0}")]
    Obstacle(String),
    #[error(
        "the volume is not fenced: a disk of the NAS does not answer, and the node may still write. It stays \
         locked until the disk answers or the NAS restarts"
    )]
    NotFenced,
    #[error(
        "the NAS reported an error when it wrote volume {0} to its disks, so the last writes may be lost. Check \
         the disks of the NAS. To use the volume as it is, run this in the agent's container: \
         ugreen-csi agent accept-write-loss {0}"
    )]
    WriteBackFailed(VolumeId),
    /// Only from [`Volumes::accept_write_loss`].
    #[error("volume {0} is not locked, so nothing was changed")]
    NotLocked(VolumeId),
    #[error("cannot use the volume's data: {0}")]
    BackingFile(String),
    #[error("cannot use the volume's record: {0}")]
    DamagedRecord(String),
    #[error(
        "the kernel exports volumes of another agent, with the instance ID {0}. Only one agent can run on a NAS. \
         Remove this one to keep the other one. Or stop the other one and restart the NAS, which ends its exports"
    )]
    ForeignInstance(InstanceId),
    #[error("{0}")]
    Internal(String),
}

impl From<FilesError> for AgentError {
    fn from(error: FilesError) -> Self {
        if let FilesError::NoSpace {
            available_bytes, ..
        } = error
        {
            return Self::NoSpace {
                available: available_bytes,
            };
        }
        if matches!(error, FilesError::NoSpaceForRecord { .. }) {
            return Self::NoSpaceForRecord(error.to_string());
        }
        if matches!(error, FilesError::DataFile { .. }) {
            return Self::BackingFile(error.to_string());
        }
        Self::Internal(error.to_string())
    }
}

impl From<TargetError> for AgentError {
    fn from(error: TargetError) -> Self {
        if matches!(error, TargetError::BackingFile { .. }) {
            return Self::BackingFile(error.to_string());
        }
        Self::Internal(error.to_string())
    }
}

/// The volumes of one agent. Everything that changes a volume goes through here.
pub struct Volumes<T, F> {
    files: VolumeFiles,
    target: T,
    fencer: F,
    instance: InstanceId,
    boot_id: Uuid,
    obstacle: Obstacle,
    answer_limit: Duration,
    now: fn() -> SystemTime,
    steps: StepHook,
    /// Held by the check of the spare file, until it has really ended.
    spare_check: Arc<tokio::sync::Mutex<()>>,
    /// An entry is never removed, also when its volume is deleted. Otherwise a call that still waits for the old
    /// entry's lock and a call that finds a new entry could work on one volume at the same time.
    volumes: Mutex<BTreeMap<VolumeId, Arc<Volume>>>,
}

struct Volume {
    id: VolumeId,
    /// Held by the operation that is running, until its work has really ended.
    lock: Arc<tokio::sync::Mutex<()>>,
    knowledge: Mutex<Knowledge>,
}

/// What the agent knows about a volume. Only the operation that holds the volume's lock changes it.
#[derive(Clone, Default)]
struct Knowledge {
    /// `None` if only a look at the disk can tell, because an operation ended without saying how.
    stored: Option<Stored>,
    /// Storing the record has failed, so the disk may hold another one.
    store_again: bool,
    /// Exports of this volume that its record does not name. Every operation fences them first.
    stray_exports: Vec<ExportName>,
    /// The NAS could not write the volume to its disk, and nobody has accepted that yet.
    write_back_failed: bool,
    /// The note about that may be missing on the disk.
    note_again: bool,
    is_being_fenced: bool,
}

/// What is on the disk under a volume's ID.
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every volume has a record"
)]
#[derive(Clone)]
enum Stored {
    Nothing,
    Record(VolumeRecord),
    /// There is a volume, but nobody can read its record. Never the same as `Nothing`.
    Unusable(String),
}

type Lock = OwnedMutexGuard<()>;

impl<T: Target, F: Fencer> Volumes<T, F> {
    /// Compares the records with the kernel. A complete export is left alone, and everything unfinished is ended by
    /// a fence. This does not wait for the fences, because one can hang for ever: that volume then stays
    /// `detaching`, and all others can be used.
    ///
    /// Refuses, and changes nothing, if the kernel has exports of another agent.
    pub async fn start(settings: VolumesSettings<T, F>) -> Result<Arc<Self>, AgentError> {
        let mut files = settings.files;
        files.steps = settings.steps.clone();
        let agent = Arc::new(Self {
            files,
            target: settings.target,
            fencer: settings.fencer,
            instance: settings.instance,
            boot_id: settings.boot_id,
            obstacle: settings.obstacle,
            answer_limit: settings.answer_limit,
            now: settings.now,
            steps: settings.steps,
            spare_check: Arc::default(),
            volumes: Mutex::default(),
        });
        let starting = agent.clone();
        let unfinished = on_blocking_thread(move || starting.load_volumes()).await?;
        for volume in unfinished {
            // Nobody else knows this agent yet, so the lock is free.
            let lock = volume.lock(Instant::now()).await?;
            agent.spawn(volume, lock, Operation::finish_detaching);
        }
        Ok(agent)
    }

    /// Creates a volume. If there is one of this name with the same size, returns that.
    pub async fn create(
        self: &Arc<Self>,
        request: CreateRequest,
    ) -> Result<VolumeView, AgentError> {
        let id = volume_id(self.instance, &request.csi_name);
        self.run(self.any_volume(id), |operation| operation.create(request))
            .await
    }

    /// Deletes a volume with its data. Refuses while it is attached, and also after the agent itself has detached it:
    /// then somebody has to call [`Self::detach`] first.
    ///
    /// Like a success, the answer [`AgentError::NotFound`] means that the volume is safely gone, also if an earlier
    /// call or an earlier agent could not finish the deletion.
    pub async fn delete(self: &Arc<Self>, id: VolumeId) -> Result<(), AgentError> {
        self.run(self.any_volume(id), Operation::delete).await
    }

    /// Makes a volume larger, also while it is attached. Succeeds if it has the size already or is larger. The
    /// returned view has the real size.
    pub async fn expand(
        self: &Arc<Self>,
        id: VolumeId,
        size_bytes: u64,
    ) -> Result<VolumeView, AgentError> {
        self.run(self.known_volume(id)?, move |operation| {
            operation.expand(size_bytes)
        })
        .await
    }

    /// Exports a volume for one node, or returns the data of the existing export for this node. `node` must not be
    /// empty. Refuses while there is an [`Obstacle`].
    pub async fn attach(
        self: &Arc<Self>,
        id: VolumeId,
        node: &str,
    ) -> Result<AttachmentView, AgentError> {
        self.require_no_obstacle()?;
        let node = node.to_string();
        self.run(self.known_volume(id)?, |operation| operation.attach(node))
            .await
    }

    /// Cuts the node off that holds the volume. When this succeeds, no write of that node reaches the volume any
    /// more. If `node` is given and does not hold the volume, nothing changes, and that is a success too.
    pub async fn detach(
        self: &Arc<Self>,
        id: VolumeId,
        node: Option<&str>,
    ) -> Result<(), AgentError> {
        let node = node.map(str::to_string);
        self.run(self.known_volume(id)?, |operation| operation.detach(node))
            .await
    }

    /// Unlocks a volume after [`AgentError::WriteBackFailed`], for the owner. The volume then holds what is on the
    /// NAS's disk. Changes nothing and fails with [`AgentError::NotLocked`] if it is not locked.
    pub async fn accept_write_loss(self: &Arc<Self>, id: VolumeId) -> Result<(), AgentError> {
        self.run(self.known_volume(id)?, Operation::accept_write_loss)
            .await
    }

    /// All volumes, sorted by ID. Never a part of them: if the agent does not know what has become of a volume, this is
    /// an error, and the agent looks again, so that a later call succeeds. Does not wait for any disk.
    pub async fn list(self: &Arc<Self>) -> Result<Vec<VolumeView>, AgentError> {
        let volumes: Vec<_> = self.volumes().values().cloned().collect();
        let views = volumes
            .iter()
            .filter_map(|volume| volume.view().transpose())
            .collect();
        for volume in volumes {
            // Perhaps nobody ever calls an operation on it, and all others would have to wait for that.
            if volume.knowledge().stored.is_none()
                && let Ok(lock) = volume.lock.clone().try_lock_owned()
            {
                self.spawn(volume, lock, Operation::finish_detaching);
            }
        }
        views
    }

    /// Whether the agent has the spare space with which it can change records on a full NAS volume. If not, tries to
    /// get it, and the error says what is in the way.
    pub async fn check_spare(self: &Arc<Self>) -> Result<(), AgentError> {
        let deadline = Instant::now() + self.answer_limit;
        let no_answer = |_elapsed| {
            let reason = "a disk of the NAS does not answer, so the spare file cannot be checked";
            AgentError::Internal(reason.to_string())
        };
        // One at a time, because each of them keeps a thread for as long as the disk hangs.
        let lock = tokio::time::timeout_at(deadline, self.spare_check.clone().lock_owned())
            .await
            .map_err(no_answer)?;
        let agent = self.clone();
        let check = on_blocking_thread(move || {
            let _lock = lock;
            if agent.files.spare_is_present() {
                return Ok(());
            }
            Ok(agent.files.restore_spare()?)
        });
        tokio::time::timeout_at(deadline, check)
            .await
            .map_err(no_answer)?
    }

    /// How much space the NAS volume has. Blocks, and can wait for a disk.
    pub fn space(&self) -> Result<Space, AgentError> {
        Ok(self.files.space()?)
    }

    /// For opening the port and looking at it. Exports belong to the volumes, so nobody else may change them. All
    /// calls block.
    pub fn target(&self) -> &T {
        &self.target
    }

    fn volumes(&self) -> MutexGuard<'_, BTreeMap<VolumeId, Arc<Volume>>> {
        self.volumes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn known_volume(&self, id: VolumeId) -> Result<Arc<Volume>, AgentError> {
        self.volumes().get(&id).cloned().ok_or(AgentError::NotFound)
    }

    /// Also for an ID under which the agent knows no volume.
    fn any_volume(&self, id: VolumeId) -> Arc<Volume> {
        let unknown = || {
            let knowledge = Knowledge {
                stored: Some(Stored::Nothing),
                ..Knowledge::default()
            };
            Arc::new(Volume::new(id, knowledge))
        };
        self.volumes().entry(id).or_insert_with(unknown).clone()
    }

    /// Runs an operation and waits for its result, but not longer than the limit. The operation goes on when the
    /// caller gets an answer before its end, or does not wait at all.
    async fn run<R, Work>(
        self: &Arc<Self>,
        volume: Arc<Volume>,
        operation: impl FnOnce(Arc<Operation<T, F>>) -> Work,
    ) -> Result<R, AgentError>
    where
        R: Send + 'static,
        Work: Future<Output = Result<R, AgentError>> + Send + 'static,
    {
        let deadline = Instant::now() + self.answer_limit;
        let lock = volume.lock(deadline).await?;
        let running = self.spawn(volume.clone(), lock, operation);
        match tokio::time::timeout_at(deadline, running).await {
            Ok(Ok(result)) => result,
            Ok(Err(stopped)) => Err(AgentError::Internal(stopped.to_string())),
            Err(_elapsed) => Err(volume.not_finished()),
        }
    }

    /// Starts an operation in a task that holds the volume's lock until the end.
    fn spawn<R, Work>(
        self: &Arc<Self>,
        volume: Arc<Volume>,
        lock: Lock,
        operation: impl FnOnce(Arc<Operation<T, F>>) -> Work,
    ) -> JoinHandle<Result<R, AgentError>>
    where
        R: Send + 'static,
        Work: Future<Output = Result<R, AgentError>> + Send + 'static,
    {
        let work = operation(Arc::new(Operation {
            agent: self.clone(),
            volume: volume.clone(),
        }));
        let agent = self.clone();
        tokio::spawn(async move {
            // One more task, so that a panic in it does not free the lock.
            let finished = tokio::spawn(work).await;
            let result = match finished {
                Ok(result) => result,
                Err(crash) => Err(agent.look_again_after_crash(&volume, &crash).await),
            };
            if let Err(error) = &result {
                tracing::warn!("volume {}: {error}", volume.id);
            }
            drop(lock);
            result
        })
    }

    async fn look_again_after_crash(
        self: &Arc<Self>,
        volume: &Arc<Volume>,
        crash: &JoinError,
    ) -> AgentError {
        {
            let mut knowledge = volume.knowledge();
            knowledge.stored = None;
            knowledge.is_being_fenced = false;
        }
        let agent = self.clone();
        let crashed = volume.clone();
        // At once, because without this volume there is no list of the others either.
        let looked = on_blocking_thread(move || agent.load_again(&crashed)).await;
        if let Err(error) = looked {
            // The next operation tries it again, and so does the next `list`.
            tracing::error!("volume {}: {error}", volume.id);
        }
        AgentError::Internal(format!("the operation has crashed: {crash}"))
    }

    fn require_no_obstacle(&self) -> Result<(), AgentError> {
        match &*self.obstacle.borrow() {
            Some(obstacle) => Err(AgentError::Obstacle(obstacle.clone())),
            None => Ok(()),
        }
    }

    fn export_name(&self, volume: VolumeId, attachment: &Attachment) -> ExportName {
        ExportName {
            instance: self.instance,
            volume,
            generation: attachment.generation,
            nonce: attachment.nonce,
        }
    }

    fn export_spec(&self, volume: VolumeId, attachment: &Attachment) -> ExportSpec {
        ExportSpec {
            name: self.export_name(volume, attachment),
            backing_file: self.files.data_path(volume),
            host: host_identity(self.instance, &attachment.node),
        }
    }

    /// The names of all exports in the kernel. An error if one of them belongs to another agent.
    fn own_exports(&self) -> Result<Vec<ExportName>, AgentError> {
        let exports = self
            .steps
            .around("list the exports", || self.target.list())?;
        let names: Vec<_> = exports.into_iter().map(|export| export.name).collect();
        match names.iter().find(|name| name.instance != self.instance) {
            Some(foreign) => Err(AgentError::ForeignInstance(foreign.instance)),
            None => Ok(names),
        }
    }

    /// Loads all volumes and stores their new states. Returns those that have something to fence.
    fn load_volumes(&self) -> Result<Vec<Arc<Volume>>, AgentError> {
        // Up to the end of the loop nothing is changed, so that every error leaves everything as it was.
        let mut exports = self.own_exports()?;
        let mut volumes = Vec::new();
        for (id, loaded) in self.files.load_all()? {
            let of_this_volume = |name: &mut ExportName| name.volume == id;
            let exports = exports.extract_if(.., of_this_volume).collect();
            let knowledge = self.knowledge_at_start(id, Some(loaded), exports)?;
            volumes.push(Volume::new(id, knowledge));
        }
        // Whatever is left belongs to no volume.
        while let Some(ExportName { volume: id, .. }) = exports.first().copied() {
            let of_this_volume = |name: &mut ExportName| name.volume == id;
            let exports = exports.extract_if(.., of_this_volume).collect();
            let knowledge = self.knowledge_at_start(id, None, exports)?;
            volumes.push(Volume::new(id, knowledge));
        }

        if let Err(error) = self.files.remove_unfinished() {
            tracing::warn!("{error}");
        }
        let mut unfinished = Vec::new();
        for volume in volumes {
            // If this fails, the next operation tries it again, and does nothing before it has worked.
            if let Err(error) = self.settle(&volume) {
                tracing::warn!("volume {}: {error}", volume.id);
            }
            let volume = Arc::new(volume);
            self.volumes().insert(volume.id, volume.clone());
            if volume.knowledge().has_something_to_fence() {
                unfinished.push(volume);
            }
        }
        Ok(unfinished)
    }

    /// What an agent knows about a volume when it starts, from what it finds on the disk and in the kernel:
    ///
    /// - No attachment outlives a restart of the NAS, because the kernel has forgotten every export and connection.
    /// - A complete export that matches its record is left alone. The node may be writing.
    /// - Every other attachment goes forward through the fence. An unfinished one is never completed.
    /// - An export that no record names is fenced as well.
    /// - If a record cannot be used, nothing is touched, also not its export. Nobody can attach the volume anyway.
    ///
    /// Whoever loses a volume here did not ask for it, so the record notes that.
    fn knowledge_at_start(
        &self,
        id: VolumeId,
        loaded: Option<Result<VolumeRecord, RecordError>>,
        mut exports: Vec<ExportName>,
    ) -> Result<Knowledge, AgentError> {
        let write_back_failed = self
            .files
            .write_back_has_failed(id)
            .unwrap_or_else(|error| {
                // Before the next attachment this is looked up again, and then it is an error.
                tracing::warn!("{error}");
                false
            });
        let old_record = match loaded {
            Some(Ok(record)) => record,
            Some(Err(error)) => {
                return Ok(Knowledge {
                    stored: Some(Stored::Unusable(error.to_string())),
                    write_back_failed,
                    ..Knowledge::default()
                });
            }
            None => {
                return Ok(Knowledge {
                    stored: Some(Stored::Nothing),
                    stray_exports: exports,
                    ..Knowledge::default()
                });
            }
        };
        let record = self.record_at_start(old_record.clone())?;
        if let Some(attachment) = record.state.attachment() {
            let name = self.export_name(id, attachment);
            exports.retain(|export| *export != name);
        }
        Ok(Knowledge {
            store_again: record != old_record,
            stored: Some(Stored::Record(record)),
            stray_exports: exports,
            write_back_failed,
            note_again: false,
            is_being_fenced: false,
        })
    }

    fn record_at_start(&self, record: VolumeRecord) -> Result<VolumeRecord, AgentError> {
        let Some(attachment) = record.state.attachment().cloned() else {
            return Ok(record);
        };
        let (state, reason) = if attachment.boot_id != self.boot_id {
            (VolumeState::Detached, AgentDetachReason::NasRestart)
        } else {
            let status = self.steps.around("compare the export", || {
                self.target
                    .status(&self.export_spec(record.id, &attachment))
            })?;
            let is_attached = matches!(record.state, VolumeState::Attached { .. });
            if is_attached && status == ExportStatus::Complete {
                return Ok(record);
            }
            (
                VolumeState::Detaching(attachment.clone()),
                AgentDetachReason::IncompleteExport,
            )
        };
        tracing::warn!(
            "volume {} loses node {}: {reason:?}",
            record.id,
            attachment.node
        );
        Ok(VolumeRecord {
            state,
            interrupted: Some(Interrupted {
                node: attachment.node,
                reason,
            }),
            ..record
        })
    }

    /// Looks at the disk and the kernel again if necessary, and stores the record and the note about a write error
    /// again if that is necessary. Afterwards the agent knows what is on the disk. Returns the record, or `None` if
    /// there is no volume.
    fn settle(&self, volume: &Volume) -> Result<Option<VolumeRecord>, AgentError> {
        let is_settled = match &volume.knowledge().stored {
            Some(Stored::Record(_) | Stored::Nothing) => true,
            // Perhaps it was only one read error, or the owner has repaired the record.
            Some(Stored::Unusable(_)) | None => false,
        };
        if !is_settled {
            self.load_again(volume)?;
        }
        let known = volume.knowledge().clone();
        let record = match known.stored {
            Some(Stored::Record(record)) => record,
            Some(Stored::Unusable(error)) => return Err(AgentError::DamagedRecord(error)),
            Some(Stored::Nothing) => return Ok(None),
            None => return Err(volume.not_known()),
        };
        self.note_write_error(volume)?;
        if known.store_again {
            self.store(volume, record).map(Some)
        } else {
            Ok(Some(record))
        }
    }

    /// Makes sure that a write error that this agent has learned of is noted on the disk. Nothing may write the volume
    /// back again before this has succeeded: that could work, or hang for ever, and if the agent then ended, nobody
    /// would know of the error any more.
    fn note_write_error(&self, volume: &Volume) -> Result<(), AgentError> {
        if volume.knowledge().note_again {
            self.files.note_failed_write_back(volume.id)?;
            volume.knowledge().note_again = false;
        }
        Ok(())
    }

    /// Finds out what has become of a volume, in the same way as at the start.
    fn load_again(&self, volume: &Volume) -> Result<(), AgentError> {
        let id = volume.id;
        let loaded = self.files.load_all()?;
        let loaded = loaded.into_iter().find(|(found, _)| *found == id);
        let mut exports = self.own_exports()?;
        exports.retain(|name| name.volume == id);
        let mut knowledge =
            self.knowledge_at_start(id, loaded.map(|(_, record)| record), exports)?;
        // The disk may still lose what it shows. When the record has been stored again, it cannot. If there is no
        // volume, `delete` makes sure of that.
        knowledge.store_again = true;

        let mut known = volume.knowledge();
        // The disk need not know this yet.
        knowledge.write_back_failed |= known.write_back_failed;
        knowledge.note_again = known.note_again;
        *known = knowledge;
        Ok(())
    }

    /// Replaces a volume's record. Nothing may be done in a new state before this has succeeded.
    fn store(&self, volume: &Volume, record: VolumeRecord) -> Result<VolumeRecord, AgentError> {
        let stored = self.files.store(&record);
        let mut knowledge = volume.knowledge();
        knowledge.store_again = stored.is_err();
        stored?;
        knowledge.stored = Some(Stored::Record(record.clone()));
        Ok(record)
    }
}

impl Volume {
    fn new(id: VolumeId, knowledge: Knowledge) -> Self {
        Self {
            id,
            lock: Arc::default(),
            knowledge: Mutex::new(knowledge),
        }
    }

    fn knowledge(&self) -> MutexGuard<'_, Knowledge> {
        self.knowledge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the volume's lock. Waits for it only while the volume is being fenced, because then a repeated call
    /// has nothing better to do.
    async fn lock(&self, deadline: Instant) -> Result<Lock, AgentError> {
        if let Ok(lock) = self.lock.clone().try_lock_owned() {
            return Ok(lock);
        }
        if !self.knowledge().is_being_fenced {
            return Err(AgentError::Busy);
        }
        tokio::time::timeout_at(deadline, self.lock.clone().lock_owned())
            .await
            .map_err(|_elapsed| self.not_finished())
    }

    /// The NAS could not write the volume to its disk. Whether there is a note about it is not known.
    fn remember_write_error(&self) {
        let mut knowledge = self.knowledge();
        // Of a volume that is gone, nobody misses a write.
        let exists = matches!(knowledge.stored, Some(Stored::Record(_)));
        if exists && !knowledge.write_back_failed {
            knowledge.write_back_failed = true;
            knowledge.note_again = true;
        }
    }

    /// The answer for a caller who has waited long enough.
    fn not_finished(&self) -> AgentError {
        if self.knowledge().is_being_fenced {
            AgentError::NotFenced
        } else {
            AgentError::Busy
        }
    }

    /// Not the same as `NotFound`, which Kubernetes takes for a finished deletion.
    fn not_known(&self) -> AgentError {
        AgentError::Internal(format!(
            "it is not known what has become of volume {}",
            self.id
        ))
    }

    /// `None` if there is no such volume.
    fn view(&self) -> Result<Option<VolumeView>, AgentError> {
        let knowledge = self.knowledge();
        let record = match &knowledge.stored {
            Some(Stored::Record(record)) => Ok(record.clone()),
            Some(Stored::Unusable(error)) => Err(error.clone()),
            Some(Stored::Nothing) => return Ok(None),
            None => return Err(self.not_known()),
        };
        Ok(Some(VolumeView {
            id: self.id,
            record,
            write_back_failed: knowledge.write_back_failed,
        }))
    }
}

impl Knowledge {
    fn has_something_to_fence(&self) -> bool {
        let state = match &self.stored {
            Some(Stored::Record(record)) => Some(&record.state),
            Some(Stored::Nothing | Stored::Unusable(_)) | None => None,
        };
        !self.stray_exports.is_empty() || matches!(state, Some(VolumeState::Detaching(_)))
    }
}

/// One operation on a volume, whose lock is held until it ends.
///
/// The functions without `async` block, so they run on a thread of their own.
struct Operation<T, F> {
    agent: Arc<Volumes<T, F>>,
    volume: Arc<Volume>,
}

impl<T: Target, F: Fencer> Operation<T, F> {
    async fn create(self: Arc<Self>, request: CreateRequest) -> Result<VolumeView, AgentError> {
        let existing = self.begin().await?;
        self.blocking(move |operation| operation.create_files(existing, request))
            .await
    }

    async fn delete(self: Arc<Self>) -> Result<(), AgentError> {
        let record = self.begin().await?;
        self.blocking(move |operation| match record {
            Some(record) => operation.delete_files(record),
            None => operation.finish_deletion(),
        })
        .await
    }

    async fn expand(self: Arc<Self>, size_bytes: u64) -> Result<VolumeView, AgentError> {
        let record = self.begin_with_record().await?;
        self.blocking(move |operation| operation.grow(record, size_bytes))
            .await
    }

    async fn attach(self: Arc<Self>, node: String) -> Result<AttachmentView, AgentError> {
        let record = self.begin_with_record().await?;
        let record = match &record.state {
            VolumeState::Detached => record,
            VolumeState::Deleting => return Err(AgentError::Busy),
            VolumeState::Attached { attachment, .. } | VolumeState::Attaching(attachment)
                if attachment.node != node =>
            {
                return Err(AgentError::AttachedElsewhere {
                    node: attachment.node.clone(),
                });
            }
            VolumeState::Attached {
                attachment,
                answers,
            } => {
                let (attachment, answers) = (attachment.clone(), *answers);
                return self
                    .blocking(move |operation| Ok(operation.answer(record, attachment, answers)))
                    .await;
            }
            // An attach that has failed, or a detach. Whatever it has left in the kernel has to go first.
            VolumeState::Attaching(attachment) | VolumeState::Detaching(attachment) => {
                let attachment = attachment.clone();
                let note = record.interrupted.clone();
                self.cut_off(record, attachment, note).await?
            }
        };
        self.blocking(move |operation| operation.export(record, node))
            .await
    }

    async fn detach(self: Arc<Self>, node: Option<String>) -> Result<(), AgentError> {
        let record = self.begin_with_record().await?;
        let is_meant = |holder: &str| node.as_deref().is_none_or(|node| node == holder);
        match record.state.attachment().cloned() {
            Some(attachment) if is_meant(&attachment.node) => {
                self.cut_off(record, attachment, None).await?;
            }
            None if (record.interrupted.as_ref()).is_some_and(|note| is_meant(&note.node)) => {
                self.store(VolumeRecord {
                    interrupted: None,
                    ..record
                })
                .await?;
            }
            Some(_) | None => {}
        }
        Ok(())
    }

    async fn accept_write_loss(self: Arc<Self>) -> Result<(), AgentError> {
        let record = self.begin_with_record().await?;
        self.blocking(move |operation| {
            // First, so that nobody detaches a healthy volume because of this command.
            if !operation.look_for_write_error()? {
                return Err(AgentError::NotLocked(operation.volume.id));
            }
            require_detached(&record)?;
            operation
                .agent
                .files
                .accept_write_loss(operation.volume.id)?;
            operation.volume.knowledge().write_back_failed = false;
            Ok(())
        })
        .await
    }

    /// Carries on what the start rules have begun.
    async fn finish_detaching(self: Arc<Self>) -> Result<(), AgentError> {
        let Some(record) = self.begin().await? else {
            return Ok(());
        };
        if let VolumeState::Detaching(attachment) = &record.state {
            let attachment = attachment.clone();
            let note = record.interrupted.clone();
            self.cut_off(record, attachment, note).await?;
        }
        Ok(())
    }

    /// The first step of every operation. Afterwards everything that the agent knows of the volume is on the disk, and
    /// the kernel has no export of it that the record does not name. Returns `None` if there is no volume.
    async fn begin(self: &Arc<Self>) -> Result<Option<VolumeRecord>, AgentError> {
        let record = self
            .blocking(|operation| operation.agent.settle(&operation.volume))
            .await?;
        let stray_exports = self.volume.knowledge().stray_exports.clone();
        for name in stray_exports {
            tracing::warn!("removing the export {name}, which belongs to no attachment");
            self.fence(name).await?;
            let mut knowledge = self.volume.knowledge();
            knowledge.stray_exports.retain(|stray| *stray != name);
        }
        Ok(record)
    }

    async fn begin_with_record(self: &Arc<Self>) -> Result<VolumeRecord, AgentError> {
        self.begin().await?.ok_or(AgentError::NotFound)
    }

    /// Ends an attachment through the fence. `note` stays in the record as the reason why the volume has no node.
    async fn cut_off(
        self: &Arc<Self>,
        mut record: VolumeRecord,
        attachment: Attachment,
        note: Option<Interrupted>,
    ) -> Result<VolumeRecord, AgentError> {
        let name = self.agent.export_name(self.volume.id, &attachment);
        let detaching = VolumeState::Detaching(attachment);
        if record.state != detaching {
            record.state = detaching;
            record = self.store(record).await?;
        }
        self.fence(name).await?;
        self.store(VolumeRecord {
            state: VolumeState::Detached,
            interrupted: note,
            ..record
        })
        .await
    }

    /// Returns when no write of the node can reach the volume's file any more. There is no time limit.
    async fn fence(self: &Arc<Self>, name: ExportName) -> Result<(), AgentError> {
        self.volume.knowledge().is_being_fenced = true;
        let fenced = self.wait_for_fence(name).await;
        self.volume.knowledge().is_being_fenced = false;
        fenced?;
        self.blocking(|operation| operation.look_for_write_error().map(drop))
            .await
    }

    async fn wait_for_fence(self: &Arc<Self>, name: ExportName) -> Result<(), AgentError> {
        let agent = &self.agent;
        let id = self.volume.id;
        let backing_file = agent.files.data_path(id);
        let mut is_known_to_hang = false;
        let mut has_failed_to_write_back = false;
        loop {
            let fence = agent.fencer.fence(&name, &backing_file, agent.answer_limit);
            match agent.steps.around_waiting("fence", fence).await {
                Ok(FenceOutcome::Fenced) => return Ok(()),
                Ok(FenceOutcome::StillRunning) => {
                    if !is_known_to_hang {
                        tracing::warn!("volume {id} is not fenced yet, a disk of the NAS hangs");
                    }
                    is_known_to_hang = true;
                }
                Err(error @ FenceError::NotWrittenBack(_)) => {
                    tracing::error!("volume {id}: {error}");
                    self.volume.remember_write_error();
                    self.blocking(|operation| operation.agent.note_write_error(&operation.volume))
                        .await?;
                    // The node is cut off. A second call only removes what is left of the export. If the disk still
                    // reports errors, this waits for the next start of the agent, and does no harm until then.
                    if has_failed_to_write_back {
                        return Ok(());
                    }
                    has_failed_to_write_back = true;
                }
                Err(error @ (FenceError::NotRun(_) | FenceError::Failed(_))) => {
                    return Err(AgentError::Internal(error.to_string()));
                }
            }
        }
    }

    async fn store(self: &Arc<Self>, record: VolumeRecord) -> Result<VolumeRecord, AgentError> {
        self.blocking(move |operation| operation.agent.store(&operation.volume, record))
            .await
    }

    async fn blocking<R: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<R, AgentError> + Send + 'static,
    ) -> Result<R, AgentError> {
        let operation = self.clone();
        on_blocking_thread(move || work(&operation)).await
    }

    fn create_files(
        &self,
        existing: Option<VolumeRecord>,
        request: CreateRequest,
    ) -> Result<VolumeView, AgentError> {
        let CreateRequest {
            csi_name,
            size_bytes: requested_bytes,
            claim,
        } = request;
        let size_bytes =
            rounded_size(requested_bytes).ok_or(FilesError::InvalidSize(requested_bytes))?;
        let existing = if existing.is_some() {
            existing
        } else {
            self.create_new_files(VolumeRecord {
                format_version: FORMAT_VERSION,
                id: self.volume.id,
                csi_name,
                claim,
                size_bytes,
                growing_to: None,
                created_at: prost_types::Timestamp::from((self.agent.now)()).to_string(),
                last_generation: Generation(0),
                state: VolumeState::Detached,
                interrupted: None,
            })?
        };
        match existing {
            Some(record) if record.state == VolumeState::Deleting => Err(AgentError::Busy),
            Some(record) if record.size_bytes != size_bytes => Err(AgentError::AlreadyExists),
            Some(_) | None => self.view(),
        }
    }

    /// Returns the record of a volume that turns out to exist already.
    fn create_new_files(&self, record: VolumeRecord) -> Result<Option<VolumeRecord>, AgentError> {
        match self.agent.files.create(&record) {
            Ok(()) => {
                *self.volume.knowledge() = Knowledge {
                    stored: Some(Stored::Record(record)),
                    ..Knowledge::default()
                };
                Ok(None)
            }
            // For example because an earlier call could not say whether it had worked.
            Err(FilesError::VolumeExists(_)) => {
                self.agent.load_again(&self.volume)?;
                self.agent.settle(&self.volume)
            }
            Err(error) => Err(self.after_files_error(error)),
        }
    }

    fn delete_files(&self, record: VolumeRecord) -> Result<(), AgentError> {
        if record.state != VolumeState::Deleting {
            require_detached(&record)?;
            if let Some(Interrupted { node, .. }) = record.interrupted {
                return Err(AgentError::InUse { node });
            }
            self.agent.files.check_deletable(record.id)?;
            self.agent.store(
                &self.volume,
                VolumeRecord {
                    state: VolumeState::Deleting,
                    ..record
                },
            )?;
        }
        (self.agent.files.delete(self.volume.id)).map_err(|error| self.after_files_error(error))?;
        *self.volume.knowledge() = Knowledge {
            stored: Some(Stored::Nothing),
            ..Knowledge::default()
        };
        Ok(())
    }

    /// The agent knows no volume under this ID. But that may only be because an earlier deletion could not be finished,
    /// and then the volume could come back when the NAS restarts, after Kubernetes has forgotten it.
    fn finish_deletion(&self) -> Result<(), AgentError> {
        (self.agent.files.finish_deletion(self.volume.id))
            .map_err(|error| self.after_files_error(error))?;
        Err(AgentError::NotFound)
    }

    /// After most errors of the files everything is as before. After two of them only the disk knows.
    fn after_files_error(&self, error: FilesError) -> AgentError {
        if matches!(
            error,
            FilesError::StateUnknown { .. } | FilesError::VolumeExists(_)
        ) {
            self.volume.knowledge().stored = None;
            if let Err(load_error) = self.agent.load_again(&self.volume) {
                // The next operation tries it again, and so does the next `list`.
                tracing::error!("volume {}: {load_error}", self.volume.id);
            }
        }
        error.into()
    }

    fn grow(&self, mut record: VolumeRecord, size_bytes: u64) -> Result<VolumeView, AgentError> {
        if record.state == VolumeState::Deleting {
            return Err(AgentError::Busy);
        }
        let new_size = rounded_size(size_bytes).ok_or(FilesError::InvalidSize(size_bytes))?;
        let files = &self.agent.files;
        self.change_size(&mut record, |record| files.finish_or_undo_growth(record))?;
        if new_size > record.size_bytes {
            self.change_size(&mut record, |record| files.grow(record, new_size))?;
        }
        // Also if the volume had this size already. An earlier call may have come no further than that.
        if let VolumeState::Attached { attachment, .. } = &record.state {
            let name = self.agent.export_name(record.id, attachment);
            self.agent.steps.around("announce the new size", || {
                self.agent.target.announce_new_size(&name)
            })?;
        }
        self.view()
    }

    /// Runs a change that stores the record itself, in several steps. It may have come a part of the way.
    fn change_size(
        &self,
        record: &mut VolumeRecord,
        change: impl FnOnce(&mut VolumeRecord) -> Result<(), FilesError>,
    ) -> Result<(), AgentError> {
        let changed = change(record);
        if matches!(changed, Err(FilesError::NotWrittenBack { .. })) {
            self.volume.remember_write_error();
        }
        let mut knowledge = self.volume.knowledge();
        knowledge.stored = Some(Stored::Record(record.clone()));
        knowledge.store_again = changed.is_err();
        Ok(changed?)
    }

    /// Attaches a detached volume to a node, as a new generation.
    fn export(&self, mut record: VolumeRecord, node: String) -> Result<AttachmentView, AgentError> {
        let Volumes {
            files,
            target,
            steps,
            ..
        } = &*self.agent;
        let id = record.id;
        if self.look_for_write_error()? {
            return Err(AgentError::WriteBackFailed(id));
        }
        self.change_size(&mut record, |record| files.finish_or_undo_growth(record))?;
        match files.restore_reservation(id) {
            Err(error @ FilesError::NoSpace { .. }) => {
                tracing::warn!("volume {id} has lost a part of its reserved space: {error}");
            }
            result => result?,
        }
        files.verify(&record)?;
        // Once more, because the fence before this may have waited for hours. The volume is still `detached`.
        self.agent.require_no_obstacle()?;

        // The halves of a random UUID have fixed bits in different places.
        let (high, low) = Uuid::new_v4().as_u64_pair();
        let attachment = Attachment {
            node,
            generation: record.last_generation.next(),
            nonce: high ^ low,
            boot_id: self.agent.boot_id,
        };
        let record = self.agent.store(
            &self.volume,
            VolumeRecord {
                last_generation: attachment.generation,
                state: VolumeState::Attaching(attachment.clone()),
                ..record
            },
        )?;
        let spec = self.agent.export_spec(id, &attachment);
        steps.around("export", || target.export(&spec))?;
        let record = self.agent.store(
            &self.volume,
            VolumeRecord {
                state: VolumeState::Attached {
                    attachment: attachment.clone(),
                    answers: 0,
                },
                ..record
            },
        )?;
        Ok(self.answer(record, attachment, 0))
    }

    /// The answer to an `Attach` for an attached volume. Counts it, until it no longer matters.
    fn answer(&self, record: VolumeRecord, attachment: Attachment, answers: u8) -> AttachmentView {
        let answer = AttachmentView {
            export: self.agent.export_name(record.id, &attachment),
            host: host_identity(self.agent.instance, &attachment.node),
        };
        if answers < ANSWERS_BEFORE_REPORT {
            let counted = VolumeRecord {
                state: VolumeState::Attached {
                    attachment,
                    answers: answers + 1,
                },
                ..record
            };
            if let Err(error) = self.agent.store(&self.volume, counted) {
                // The volume is attached all the same. Kubernetes only asks once more.
                tracing::warn!("volume {}: {error}", self.volume.id);
            }
        }
        answer
    }

    /// Looks for the note that the NAS could not write the volume back. The worker process of an earlier agent may
    /// have left it only now. If it is this agent that knows of the error, makes sure that there is a note.
    fn look_for_write_error(&self) -> Result<bool, AgentError> {
        let known = self.volume.knowledge().clone();
        if known.write_back_failed {
            self.agent.note_write_error(&self.volume)?;
            return Ok(true);
        }
        if !matches!(known.stored, Some(Stored::Record(_))) {
            return Ok(false);
        }
        let has_failed = self.agent.files.write_back_has_failed(self.volume.id)?;
        self.volume.knowledge().write_back_failed = has_failed;
        Ok(has_failed)
    }

    fn view(&self) -> Result<VolumeView, AgentError> {
        self.volume.view()?.ok_or(AgentError::NotFound)
    }
}

fn require_detached(record: &VolumeRecord) -> Result<(), AgentError> {
    match &record.state {
        VolumeState::Detached => Ok(()),
        VolumeState::Attaching(attachment)
        | VolumeState::Attached { attachment, .. }
        | VolumeState::Detaching(attachment) => Err(AgentError::InUse {
            node: attachment.node.clone(),
        }),
        VolumeState::Deleting => Err(AgentError::Busy),
    }
}

/// Runs work that can wait for a disk. It goes on when nobody waits for its result any more.
async fn on_blocking_thread<R: Send + 'static>(
    work: impl FnOnce() -> Result<R, AgentError> + Send + 'static,
) -> Result<R, AgentError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => match error.try_into_panic() {
            // A crash must end the whole operation, and not look like an ordinary error.
            Ok(reason) => panic::resume_unwind(reason),
            Err(cancelled) => Err(AgentError::Internal(cancelled.to_string())),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use rustix::io::Errno;
    use tempfile::TempDir;
    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;

    use super::*;
    use crate::agent::record;
    use crate::agent::step_hook::Moment;
    use crate::agent::target::{FakeFencer, FakeTarget, Interruption, WriteBackFailure};
    use crate::test_log;

    const MEBIBYTE: u64 = 1 << 20;
    const SIZE: u64 = 16 * MEBIBYTE;
    const LARGER_SIZE: u64 = 20 * MEBIBYTE;
    /// For tests in which a caller does not get the result in time.
    const SHORT: Duration = Duration::from_millis(100);
    const LONG: Duration = Duration::from_secs(60);

    type TestAgent = Arc<Volumes<FakeTarget, FakeFencer>>;

    /// A NAS with its disk and its kernel. Agents come and go on it.
    struct TestNas {
        directory: TempDir,
        target: FakeTarget,
        fencer: FakeFencer,
        boot_id: Uuid,
        obstacle: watch::Sender<Option<String>>,
        observer: Observer,
        answer_limit: Duration,
        now: fn() -> SystemTime,
        change_files: fn(&mut VolumeFiles),
    }

    impl TestNas {
        fn new() -> Self {
            Self::inside(tempfile::tempdir().unwrap())
        }

        /// For tests that need hundreds of them. Nothing here waits for a disk.
        fn in_memory() -> Self {
            Self::inside(tempfile::tempdir_in("/dev/shm").unwrap())
        }

        fn inside(directory: TempDir) -> Self {
            test_log::start();
            VolumeFiles::initialise(directory.path()).unwrap();
            let target = FakeTarget::default();
            Self {
                directory,
                fencer: FakeFencer::new(target.clone()),
                target,
                boot_id: Uuid::new_v4(),
                obstacle: watch::Sender::new(None),
                observer: Observer::default(),
                answer_limit: LONG,
                now: SystemTime::now,
                change_files: |_| {},
            }
        }

        fn reboot(&mut self) {
            self.target.reboot();
            self.boot_id = Uuid::new_v4();
        }

        fn files(&self) -> (VolumeFiles, InstanceId) {
            VolumeFiles::open(self.directory.path()).unwrap()
        }

        /// Makes the kernel and the observer ready for the next agent, after one was stopped.
        fn forget_stopped_agent(&self) {
            self.target.restart();
            let mut observation = self.observer.observation();
            observation.moments_until_stop = None;
            observation.agent_is_stopped = false;
        }

        async fn try_start_agent(&self) -> Result<TestAgent, AgentError> {
            let (mut files, instance) = self.files();
            files.margin = FreeSpaceMargin {
                percent: 0,
                bytes: 0,
            };
            files.store_record = store_as_ordered;
            (self.change_files)(&mut files);
            let start = Volumes::start(VolumesSettings {
                answer_limit: self.answer_limit,
                now: self.now,
                steps: self.observer.hook(self),
                ..VolumesSettings::new(
                    files,
                    instance,
                    self.target.clone(),
                    self.fencer.clone(),
                    self.boot_id,
                    self.obstacle.subscribe(),
                )
            });
            // In a task of its own, because the observer may end the agent.
            let agent = tokio::spawn(start)
                .await
                .map_err(|stopped| AgentError::Internal(stopped.to_string()))??;
            if let Err(error) = self.target.open_port() {
                // It is stopped, and no fence of it may go on beside the next agent.
                wait_until_idle(&agent).await;
                return Err(AgentError::Internal(error.to_string()));
            }
            Ok(agent)
        }

        async fn start_agent(&self) -> TestAgent {
            self.try_start_agent().await.unwrap()
        }

        /// A new agent that has done everything that it had to do at its start.
        async fn started_agent(&self) -> TestAgent {
            let agent = self.start_agent().await;
            wait_until_idle(&agent).await;
            agent
        }

        fn volume_directory(&self, id: VolumeId) -> PathBuf {
            let volumes = self.directory.path().join("volumes");
            volumes.join(id.to_string())
        }

        fn data_path(&self, id: VolumeId) -> PathBuf {
            self.volume_directory(id).join("data.img")
        }

        fn note_path(&self, id: VolumeId) -> PathBuf {
            self.volume_directory(id).join("write-back-failed")
        }

        /// The record on the disk.
        fn record(&self, id: VolumeId) -> VolumeRecord {
            record::load(&self.volume_directory(id), id).unwrap()
        }

        /// The names of all exports in the kernel.
        fn exports(&self) -> Vec<ExportName> {
            let exports = self.target.exports();
            exports.into_iter().map(|(spec, _)| spec.name).collect()
        }

        /// Takes away the link of an export to the port, and nothing else.
        fn break_export(&self, name: &ExportName) {
            self.target.interrupt_after(1, Interruption::Fail);
            let backing_file = self.data_path(name.volume);
            self.target.withdraw(name, &backing_file).unwrap_err();
        }

        /// Exports a volume behind the agent's back.
        fn export_directly(&self, name: ExportName) {
            let backing_file = self.data_path(name.volume);
            if !backing_file.exists() {
                fs::create_dir_all(backing_file.parent().unwrap()).unwrap();
                fs::write(&backing_file, "").unwrap();
            }
            let spec = ExportSpec {
                name,
                backing_file,
                host: host_identity(name.instance, "node-9"),
            };
            self.target.export(&spec).unwrap();
        }

        /// Checks that the agent reports the records that are on the disk.
        async fn assert_records_are_known(&self, agent: &TestAgent) {
            let stored = self.files().0.load_all().unwrap();
            let stored: Vec<_> = stored
                .into_iter()
                .map(|(id, record)| (id, record.unwrap()))
                .collect();
            let views = agent.list().await.unwrap();
            let known: Vec<_> = views
                .into_iter()
                .map(|view| (view.id, view.record.unwrap()))
                .collect();
            assert_eq!(known, stored);
        }

        /// Everything that has to be true whenever no operation is running.
        async fn assert_consistent(&self, agent: &TestAgent) {
            self.observer.assert_no_violation();
            let (files, instance) = self.files();
            let stored: Vec<_> = files.load_all().unwrap();
            let volumes_directory = self.directory.path().join("volumes");
            assert_eq!(
                fs::read_dir(volumes_directory).unwrap().count(),
                stored.len(),
                "an interrupted operation has left files"
            );

            let exports = self.target.exports();
            let mut expected_exports = Vec::new();
            let mut expected_views = Vec::new();
            for (id, record) in stored {
                let record = record.unwrap();
                if let VolumeState::Attached { attachment, .. } = &record.state {
                    assert_eq!(attachment.boot_id, self.boot_id);
                    let spec = ExportSpec {
                        name: agent.export_name(id, attachment),
                        backing_file: self.data_path(id),
                        host: host_identity(instance, &attachment.node),
                    };
                    expected_exports.push((spec, ExportStatus::Complete));
                } else {
                    // Nothing is left half done, except a deletion, which somebody has to repeat.
                    assert_eq!(record.state.attachment(), None);
                }
                let data = fs::metadata(self.data_path(id)).unwrap();
                match record.growing_to {
                    Some(new_size) => assert!([record.size_bytes, new_size].contains(&data.len())),
                    None => assert_eq!(data.len(), record.size_bytes),
                }
                assert!(data.blocks() * 512 >= data.len(), "space is not reserved");
                expected_views.push(VolumeView {
                    id,
                    record: Ok(record),
                    write_back_failed: self.note_path(id).exists(),
                });
            }
            expected_exports.sort_by_key(|(spec, _)| spec.name.to_string());
            assert_eq!(exports, expected_exports);
            assert_eq!(agent.list().await.unwrap(), expected_views);
        }
    }

    /// Follows the agents of a NAS from step to step. Checks at each of them that the kernel exports nothing without
    /// a record on the disk that says so. Can end an agent there, or hold it up.
    #[derive(Clone, Default)]
    struct Observer(Arc<Mutex<Observation>>);

    #[derive(Default)]
    struct Observation {
        moments: Vec<Moment>,
        violations: Vec<String>,
        /// After how many more moments the agent ends.
        moments_until_stop: Option<usize>,
        /// One operation crashes there, and the agent goes on.
        crash: Option<Moment>,
        agent_is_stopped: bool,
        held_moment: Option<Moment>,
        /// Whether an operation has come to that moment.
        is_holding: bool,
        /// Exports that the test has made itself.
        strays: BTreeSet<String>,
    }

    impl Observer {
        fn observation(&self) -> MutexGuard<'_, Observation> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn hook(&self, nas: &TestNas) -> StepHook {
            let observer = self.clone();
            let target = nas.target.clone();
            let boot_id = nas.boot_id;
            StepHook::new(move |moment| observer.observe(moment, &target, boot_id))
        }

        fn observe(&self, moment: Moment, target: &FakeTarget, boot_id: Uuid) {
            let deadline = Instant::now() + LONG;
            while self.holds(moment) {
                // Otherwise a test that fails before the release would never end.
                assert!(Instant::now() < deadline, "held too long: {moment:?}");
                thread::sleep(Duration::from_millis(1));
            }
            let mut observation = self.observation();
            if !observation.agent_is_stopped {
                let violations = violations(target, boot_id, &observation.strays);
                let messages = violations.iter().map(|text| format!("{moment:?}: {text}"));
                observation.violations.extend(messages);
                observation.moments.push(moment);
                observation.agent_is_stopped = target.agent_is_stopped()
                    || match &mut observation.moments_until_stop {
                        Some(0) => true,
                        Some(moments) => {
                            *moments -= 1;
                            false
                        }
                        None => false,
                    };
            }
            let is_crash = observation.crash == Some(moment);
            if is_crash {
                observation.crash = None;
            }
            if observation.agent_is_stopped || is_crash {
                drop(observation);
                // Ends the operation without running anything more of it, and without a message.
                panic::resume_unwind(Box::new("ended by the test"));
            }
        }

        fn stop_after(&self, moments: usize) {
            self.observation().moments_until_stop = Some(moments);
        }

        fn agent_is_stopped(&self) -> bool {
            self.observation().agent_is_stopped
        }

        /// The next operation that comes to this moment stays there until `release`.
        fn hold(&self, moment: Moment) {
            self.observation().held_moment = Some(moment);
        }

        fn holds(&self, moment: Moment) -> bool {
            let mut observation = self.observation();
            observation.is_holding |= observation.held_moment == Some(moment);
            observation.held_moment == Some(moment)
        }

        async fn wait_until_holding(&self) {
            wait_until("an operation has come to the held moment", || {
                self.observation().is_holding
            })
            .await;
        }

        fn release(&self) {
            let mut observation = self.observation();
            observation.held_moment = None;
            observation.is_holding = false;
        }

        /// The moments since the last call of this or of `take_steps`.
        fn take_moments(&self) -> Vec<Moment> {
            std::mem::take(&mut self.observation().moments)
        }

        /// The steps since the last call of this or of `take_moments`.
        fn take_steps(&self) -> Vec<&'static str> {
            self.take_moments()
                .into_iter()
                .filter_map(|moment| match moment {
                    Moment::Before(step) => Some(step),
                    Moment::After(_) => None,
                })
                .collect()
        }

        fn assert_no_violation(&self) {
            assert_eq!(self.observation().violations, Vec::<String>::new());
        }
    }

    /// What must not be at any moment, whatever is running: a file that is exported twice, or an export that its
    /// volume's record does not name. The next agent would not find it, and could give the volume to another node.
    fn violations(target: &FakeTarget, boot_id: Uuid, strays: &BTreeSet<String>) -> Vec<String> {
        let mut exports = target.exports();
        exports.retain(|(spec, _)| !strays.contains(&spec.name.to_string()));
        let files: BTreeSet<_> = exports.iter().map(|(spec, _)| &spec.backing_file).collect();
        let mut violations = Vec::new();
        if files.len() < exports.len() {
            violations.push(format!("a file is exported twice: {exports:?}"));
        }
        for export in exports {
            let (ExportSpec { name, host, .. }, _) = &export;
            let directory = export.0.backing_file.parent().unwrap();
            let record = record::load(directory, name.volume);
            let is_named = record.as_ref().is_ok_and(|record| {
                record.state.attachment().is_some_and(|attachment| {
                    attachment.boot_id == boot_id
                        && attachment.generation == name.generation
                        && attachment.nonce == name.nonce
                        && host_identity(name.instance, &attachment.node) == *host
                })
            });
            // Another volume's operation may have gone on since the list was made.
            if !is_named && target.exports().contains(&export) {
                violations.push(format!("{name} is exported, but the record is {record:?}"));
            }
        }
        violations
    }

    /// How a record write fails that a test has ordered with [`fail_store_after`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum StoreFailure {
        /// The disk keeps the old record.
        Lost,
        /// The disk has the new record all the same.
        Stored,
    }

    /// The ordered failures, by the directory of all volumes, with the number of writes that still work. Global,
    /// because the function that stores records cannot carry anything with it.
    static STORE_FAILURES: Mutex<BTreeMap<PathBuf, (usize, StoreFailure)>> =
        Mutex::new(BTreeMap::new());

    fn fail_store_after(nas: &TestNas, writes: usize, failure: StoreFailure) {
        let volumes_directory = nas.directory.path().join("volumes");
        let mut failures = STORE_FAILURES.lock().unwrap();
        failures.insert(volumes_directory, (writes, failure));
    }

    fn store_failure_is_pending(nas: &TestNas) -> bool {
        let volumes_directory = nas.directory.path().join("volumes");
        let failures = STORE_FAILURES.lock().unwrap();
        failures.contains_key(&volumes_directory)
    }

    fn store_as_ordered(directory: &Path, record: &VolumeRecord) -> io::Result<()> {
        let volumes_directory = directory.parent().unwrap();
        let mut failures = STORE_FAILURES.lock().unwrap();
        let failure = match failures.get_mut(volumes_directory) {
            Some((0, failure)) => Some(*failure),
            Some((writes, _)) => {
                *writes -= 1;
                None
            }
            None => None,
        };
        if failure.is_some() {
            failures.remove(volumes_directory);
        }
        drop(failures);
        if failure != Some(StoreFailure::Lost) {
            record::store(directory, record)?;
        }
        match failure {
            Some(_) => Err(Errno::IO.into()),
            None => Ok(()),
        }
    }

    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + LONG;
        while !condition() {
            assert!(Instant::now() < deadline, "waited too long until {what}");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn wait_until_idle(agent: &TestAgent) {
        let volumes: Vec<_> = agent.volumes().values().cloned().collect();
        for volume in volumes {
            let lock = tokio::time::timeout(LONG, volume.lock.clone().lock_owned()).await;
            drop(lock.expect("an operation does not end"));
        }
    }

    async fn wait_until_being_fenced(agent: &TestAgent, id: VolumeId) {
        let volume = agent.known_volume(id).unwrap();
        wait_until("the fence is running", || {
            volume.knowledge().is_being_fenced
        })
        .await;
    }

    /// Makes a call that starts a fence, which hangs. On a busy computer, the caller's time can be up before that.
    async fn start_to_fence<Answer>(
        agent: &TestAgent,
        id: VolumeId,
        call: impl Future<Output = Result<Answer, AgentError>>,
    ) {
        let error = call.await.map(drop).unwrap_err();
        let expected = [AgentError::NotFenced, AgentError::Busy];
        assert!(expected.contains(&error), "{error}");
        wait_until_being_fenced(agent, id).await;
    }

    fn request(csi_name: &str) -> CreateRequest {
        CreateRequest {
            csi_name: csi_name.to_string(),
            size_bytes: SIZE,
            claim: Some(ClaimReference {
                namespace: "default".to_string(),
                name: "data".to_string(),
            }),
        }
    }

    async fn created(agent: &TestAgent, csi_name: &str) -> VolumeId {
        agent.create(request(csi_name)).await.unwrap().id
    }

    async fn view(agent: &TestAgent, id: VolumeId) -> VolumeView {
        let mut views = agent.list().await.unwrap();
        views.retain(|view| view.id == id);
        assert_eq!(views.len(), 1);
        views.remove(0)
    }

    fn note(node: &str, reason: AgentDetachReason) -> Option<Interrupted> {
        Some(Interrupted {
            node: node.to_string(),
            reason,
        })
    }

    /// A state of the NAS and an operation that starts there, for the tests that interrupt it.
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Create,
        Attach,
        AttachAgain,
        AttachAfterFailedExport,
        AttachAfterReboot,
        Detach,
        DetachAfterFailedExport,
        DetachAfterReboot,
        DetachWithWriteError,
        /// The worker cannot leave the note, so only the agent knows of the error.
        DetachWithUnnotedWriteError,
        ExpandDetached,
        ExpandAttached,
        ExpandAfterFailedGrowth,
        Delete,
        AcceptWriteLoss,
        Start,
        StartAfterReboot,
    }

    impl Scenario {
        const ALL: [Self; 17] = [
            Self::Create,
            Self::Attach,
            Self::AttachAgain,
            Self::AttachAfterFailedExport,
            Self::AttachAfterReboot,
            Self::Detach,
            Self::DetachAfterFailedExport,
            Self::DetachAfterReboot,
            Self::DetachWithWriteError,
            Self::DetachWithUnnotedWriteError,
            Self::ExpandDetached,
            Self::ExpandAttached,
            Self::ExpandAfterFailedGrowth,
            Self::Delete,
            Self::AcceptWriteLoss,
            Self::Start,
            Self::StartAfterReboot,
        ];

        fn is_start(self) -> bool {
            matches!(self, Self::Start | Self::StartAfterReboot)
        }

        fn calls_target(self) -> bool {
            match self {
                Self::Create
                | Self::AttachAgain
                | Self::DetachAfterReboot
                | Self::ExpandDetached
                | Self::Delete
                | Self::AcceptWriteLoss => false,
                Self::Attach
                | Self::AttachAfterFailedExport
                | Self::AttachAfterReboot
                | Self::Detach
                | Self::DetachAfterFailedExport
                | Self::DetachWithWriteError
                | Self::DetachWithUnnotedWriteError
                | Self::ExpandAttached
                | Self::ExpandAfterFailedGrowth
                | Self::Start
                | Self::StartAfterReboot => true,
            }
        }

        /// Whether it replaces a record. The record of a new volume is written before there is a volume.
        fn replaces_record(self) -> bool {
            match self {
                Self::Create | Self::AcceptWriteLoss => false,
                Self::Attach
                | Self::AttachAgain
                | Self::AttachAfterFailedExport
                | Self::AttachAfterReboot
                | Self::Detach
                | Self::DetachAfterFailedExport
                | Self::DetachAfterReboot
                | Self::DetachWithWriteError
                | Self::DetachWithUnnotedWriteError
                | Self::ExpandDetached
                | Self::ExpandAttached
                | Self::ExpandAfterFailedGrowth
                | Self::Delete
                | Self::Start
                | Self::StartAfterReboot => true,
            }
        }

        /// How the disk fails when the operation cuts the node off.
        fn write_back_failure(self) -> Option<WriteBackFailure> {
            match self {
                Self::DetachWithWriteError => Some(WriteBackFailure::Noted),
                Self::DetachWithUnnotedWriteError => Some(WriteBackFailure::NotNoted),
                Self::Create
                | Self::Attach
                | Self::AttachAgain
                | Self::AttachAfterFailedExport
                | Self::AttachAfterReboot
                | Self::Detach
                | Self::DetachAfterFailedExport
                | Self::DetachAfterReboot
                | Self::ExpandDetached
                | Self::ExpandAttached
                | Self::ExpandAfterFailedGrowth
                | Self::Delete
                | Self::AcceptWriteLoss
                | Self::Start
                | Self::StartAfterReboot => None,
            }
        }

        /// The agent was stopped, and the next one has not started. Returns whether that one has to find out that
        /// the disk has failed. `moments` are those of the stopped agent, `reboot` says whether the NAS restarts now.
        fn write_error_outlives_the_agent(
            failure: WriteBackFailure,
            nas: &TestNas,
            moments: Vec<Moment>,
            reboot: bool,
        ) -> bool {
            if nas.target.write_back_failure_is_pending() {
                // It is still to come. After a restart of the NAS there is nothing to fence.
                return !reboot;
            }
            let note = "note the write error";
            let mut moments = moments.into_iter();
            moments.find(|moment| *moment == Moment::After("fence"));
            // Before anything else, because the next step may never come to its end.
            let next = moments.next();
            assert!(
                next.is_none_or(|next| next == Moment::Before(note)),
                "{next:?} comes before the note"
            );
            failure == WriteBackFailure::Noted || moments.next() == Some(Moment::After(note))
        }

        /// Returns the agent and the volume on which the operation runs.
        async fn prepare(self, nas: &mut TestNas) -> (TestAgent, VolumeId) {
            let mut agent = nas.start_agent().await;
            let id = volume_id(agent.instance, "pvc-1");
            if !matches!(self, Self::Create) {
                created(&agent, "pvc-1").await;
            }
            match self {
                Self::Create | Self::Attach | Self::ExpandDetached | Self::Delete => {}
                Self::AttachAgain | Self::Detach | Self::ExpandAttached => {
                    agent.attach(id, "node-1").await.unwrap();
                }
                Self::AttachAfterFailedExport | Self::DetachAfterFailedExport => {
                    nas.target.interrupt_after(2, Interruption::Fail);
                    agent.attach(id, "node-1").await.unwrap_err();
                }
                Self::AttachAfterReboot | Self::DetachAfterReboot => {
                    agent.attach(id, "node-1").await.unwrap();
                    nas.reboot();
                    agent = nas.started_agent().await;
                }
                Self::ExpandAfterFailedGrowth => {
                    agent.attach(id, "node-1").await.unwrap();
                    // The last write, which would have stored the new size.
                    fail_store_after(nas, 1, StoreFailure::Lost);
                    agent.expand(id, LARGER_SIZE).await.unwrap_err();
                }
                Self::DetachWithWriteError | Self::DetachWithUnnotedWriteError => {
                    agent.attach(id, "node-1").await.unwrap();
                    let failure = self.write_back_failure().unwrap();
                    nas.target.fail_next_write_back(failure);
                }
                Self::AcceptWriteLoss => {
                    agent.attach(id, "node-1").await.unwrap();
                    nas.target.interrupt_after(3, Interruption::Fail);
                    agent.detach(id, Some("node-1")).await.unwrap();
                    assert!(view(&agent, id).await.write_back_failed);
                }
                Self::Start | Self::StartAfterReboot => {
                    let instance = agent.instance;
                    for csi_name in ["broken", "attaching", "detaching", "stray"] {
                        created(&agent, csi_name).await;
                    }
                    agent.attach(id, "node-1").await.unwrap();

                    let broken = volume_id(instance, "broken");
                    let attached = agent.attach(broken, "node-2").await.unwrap();
                    nas.break_export(&attached.export);

                    let attaching = volume_id(instance, "attaching");
                    nas.target.interrupt_after(3, Interruption::Fail);
                    agent.attach(attaching, "node-3").await.unwrap_err();

                    let detaching = volume_id(instance, "detaching");
                    agent.attach(detaching, "node-4").await.unwrap();
                    nas.target.interrupt_after(0, Interruption::Fail);
                    agent.detach(detaching, None).await.unwrap_err();

                    let stray = ExportName {
                        volume: volume_id(instance, "stray"),
                        ..attached.export
                    };
                    nas.observer.observation().strays.insert(stray.to_string());
                    nas.export_directly(stray);
                    if matches!(self, Self::StartAfterReboot) {
                        nas.reboot();
                    }
                }
            }
            wait_until_idle(&agent).await;
            (agent, id)
        }

        async fn run(
            self,
            nas: &TestNas,
            agent: &TestAgent,
            id: VolumeId,
        ) -> Result<(), AgentError> {
            match self {
                Self::Create => agent.create(request("pvc-1")).await.map(drop),
                Self::Attach
                | Self::AttachAgain
                | Self::AttachAfterFailedExport
                | Self::AttachAfterReboot => agent.attach(id, "node-1").await.map(drop),
                Self::Detach
                | Self::DetachAfterFailedExport
                | Self::DetachAfterReboot
                | Self::DetachWithWriteError
                | Self::DetachWithUnnotedWriteError => agent.detach(id, Some("node-1")).await,
                Self::ExpandDetached | Self::ExpandAttached | Self::ExpandAfterFailedGrowth => {
                    agent.expand(id, LARGER_SIZE).await.map(drop)
                }
                Self::Delete => agent.delete(id).await,
                Self::AcceptWriteLoss => agent.accept_write_loss(id).await,
                Self::Start | Self::StartAfterReboot => {
                    let agent = nas.try_start_agent().await?;
                    wait_until_idle(&agent).await;
                    Ok(())
                }
            }
        }

        /// The operation has succeeded, so its result has to be there.
        async fn assert_done(self, nas: &TestNas, agent: &TestAgent, id: VolumeId) {
            if matches!(self, Self::Delete) {
                assert_eq!(agent.list().await.unwrap(), []);
                assert!(!nas.volume_directory(id).exists());
                return;
            }
            let view = view(agent, id).await;
            let record = view.record.clone().unwrap();
            match self {
                Self::Create => assert_eq!(record.state, VolumeState::Detached),
                Self::Attach
                | Self::AttachAgain
                | Self::AttachAfterFailedExport
                | Self::AttachAfterReboot => {
                    assert_eq!(view.attached_node(), Some("node-1"));
                    assert!(nas.exports().iter().any(|export| export.volume == id));
                }
                Self::Detach
                | Self::DetachAfterFailedExport
                | Self::DetachAfterReboot
                | Self::DetachWithWriteError
                | Self::DetachWithUnnotedWriteError => {
                    assert_eq!(record.state, VolumeState::Detached);
                    assert_eq!(record.interrupted, None);
                }
                Self::ExpandDetached | Self::ExpandAttached | Self::ExpandAfterFailedGrowth => {
                    assert_eq!((record.size_bytes, record.growing_to), (LARGER_SIZE, None));
                }
                Self::Delete => unreachable!(),
                Self::AcceptWriteLoss => assert!(!view.write_back_failed),
                Self::Start | Self::StartAfterReboot => {
                    let nodes: Vec<_> = nas.exports().iter().map(|export| export.volume).collect();
                    // Only the healthy one, and none after a restart of the NAS.
                    let is_rebooted = matches!(self, Self::StartAfterReboot);
                    assert!(
                        nodes == [id] || (nodes.is_empty() && is_rebooted) || {
                            // The NAS was restarted after the interruption.
                            nodes.is_empty() && record.interrupted.is_some()
                        }
                    );
                }
            }
        }
    }

    /// Where the agent is stopped.
    #[derive(Clone, Copy, Debug)]
    enum StopPoint {
        /// Before and after every record write, change of a file and call of the target.
        AroundStep,
        /// In the middle of a call of the target.
        InsideTarget,
    }

    /// More steps than any operation has. Otherwise a test could go on for ever if an operation never succeeds.
    const MOST_STEPS: usize = 100;

    /// Stops the agent at every step of the operation, one after the other. A new agent must then find its way, and
    /// the repeated operation must succeed. Returns the number of steps.
    async fn stop_at_every_step(scenario: Scenario, stop_point: StopPoint, reboot: bool) -> usize {
        for steps in 0..MOST_STEPS {
            let mut nas = TestNas::in_memory();
            let (agent, id) = scenario.prepare(&mut nas).await;
            nas.observer.take_moments();
            match stop_point {
                StopPoint::AroundStep => nas.observer.stop_after(steps),
                StopPoint::InsideTarget => nas.target.interrupt_after(steps, Interruption::Stop),
            }
            let result = scenario.run(&nas, &agent, id).await;
            wait_until_idle(&agent).await;
            if !nas.observer.agent_is_stopped() && !nas.target.agent_is_stopped() {
                result.unwrap();
                return steps;
            }

            println!("{scenario:?}, stopped at step {steps} ({stop_point:?}), reboot: {reboot}");
            let moments = nas.observer.take_moments();
            let expected_write_error = scenario.write_back_failure().map(|failure| {
                Scenario::write_error_outlives_the_agent(failure, &nas, moments, reboot)
            });
            nas.forget_stopped_agent();
            if reboot {
                nas.reboot();
            }
            let agent = nas.started_agent().await;
            nas.assert_consistent(&agent).await;
            match scenario.run(&nas, &agent, id).await {
                // The new agent has removed what was left of the volume. The controller takes this for a success.
                Err(AgentError::NotFound) if matches!(scenario, Scenario::Delete) => {}
                // The old one has come as far as removing the note.
                Err(AgentError::NotLocked(_)) if matches!(scenario, Scenario::AcceptWriteLoss) => {}
                result => result.unwrap(),
            }
            wait_until_idle(&agent).await;
            // Of `Start`, the operation was the start of one more agent.
            let agent = if scenario.is_start() {
                nas.started_agent().await
            } else {
                agent
            };
            nas.assert_consistent(&agent).await;
            scenario.assert_done(&nas, &agent, id).await;
            if let Some(expected) = expected_write_error {
                assert_eq!(view(&agent, id).await.write_back_failed, expected);
            }
        }
        panic!("{scenario:?} does not end")
    }

    /// How many of the runs below take place at the same time. Each needs up to 100 MiB of memory.
    const PARALLEL_RUNS: usize = 8;

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn every_operation_recovers_from_a_stop_at_every_step() {
        let free_places = Arc::new(Semaphore::new(PARALLEL_RUNS));
        let mut runs = JoinSet::new();
        for scenario in Scenario::ALL {
            for stop_point in [StopPoint::AroundStep, StopPoint::InsideTarget] {
                for reboot in [false, true] {
                    let free_places = free_places.clone();
                    runs.spawn(async move {
                        let _place = free_places.acquire().await.unwrap();
                        let steps = stop_at_every_step(scenario, stop_point, reboot).await;
                        (scenario, stop_point, steps)
                    });
                }
            }
        }
        while let Some(finished) = runs.join_next().await {
            let (scenario, stop_point, steps) = finished.unwrap();
            println!("{scenario:?} has {steps} steps ({stop_point:?})");
            // The test must not pass because nothing was interrupted.
            match stop_point {
                StopPoint::AroundStep => assert!(steps >= 2, "{scenario:?}"),
                StopPoint::InsideTarget => {
                    assert_eq!(steps > 0, scenario.calls_target(), "{scenario:?}");
                }
            }
        }
    }

    /// What fails, once. The agent goes on.
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        Target,
        Store(StoreFailure),
    }

    /// Lets every step fail, one after the other, and repeats the operation with the same agent. With `other_call`,
    /// the agent gets another call before that.
    async fn fail_at_every_step(scenario: Scenario, failure: Failure, other_call: bool) -> usize {
        for steps in 0..MOST_STEPS {
            let mut nas = TestNas::in_memory();
            let (agent, id) = scenario.prepare(&mut nas).await;
            match failure {
                Failure::Target => nas.target.interrupt_after(steps, Interruption::Fail),
                Failure::Store(store_failure) => fail_store_after(&nas, steps, store_failure),
            }
            let result = scenario.run(&nas, &agent, id).await;
            let is_pending = match failure {
                Failure::Target => nas.target.interruption_is_pending(),
                Failure::Store(_) => store_failure_is_pending(&nas),
            };
            if is_pending {
                result.unwrap();
                return steps;
            }

            println!("{scenario:?}, failure of step {steps} ({failure:?}): {result:?}");
            if other_call {
                // This changes nothing, but every operation first makes sure what is on the disk.
                match agent.detach(id, Some("node-9")).await {
                    Err(AgentError::NotFound) => {}
                    result => result.unwrap(),
                }
                nas.assert_records_are_known(&agent).await;
            }
            let mut repeated = scenario.run(&nas, &agent, id).await;
            if repeated == Err(AgentError::WriteBackFailed(id)) {
                agent.accept_write_loss(id).await.unwrap();
                repeated = scenario.run(&nas, &agent, id).await;
            }
            if !(matches!(scenario, Scenario::Delete) && repeated == Err(AgentError::NotFound)) {
                repeated.unwrap();
            }
            let agent = if scenario.is_start() {
                nas.started_agent().await
            } else {
                agent
            };
            nas.assert_consistent(&agent).await;
            scenario.assert_done(&nas, &agent, id).await;
            if scenario.write_back_failure().is_some() {
                assert!(view(&agent, id).await.write_back_failed);
            }
        }
        panic!("{scenario:?} does not end")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn every_operation_can_be_repeated_after_a_failure_at_every_step() {
        let free_places = Arc::new(Semaphore::new(PARALLEL_RUNS));
        let mut runs = JoinSet::new();
        for scenario in Scenario::ALL {
            for failure in [
                Failure::Target,
                Failure::Store(StoreFailure::Lost),
                Failure::Store(StoreFailure::Stored),
            ] {
                if scenario.write_back_failure().is_some() && matches!(failure, Failure::Target) {
                    // After a second error of the disk, a rest of the export stays until the next agent starts.
                    continue;
                }
                for other_call in [false, true] {
                    if other_call && scenario.is_start() {
                        // The agent that has failed there is gone.
                        continue;
                    }
                    let free_places = free_places.clone();
                    runs.spawn(async move {
                        let _place = free_places.acquire().await.unwrap();
                        let steps = fail_at_every_step(scenario, failure, other_call).await;
                        (scenario, failure, steps)
                    });
                }
            }
        }
        while let Some(finished) = runs.join_next().await {
            let (scenario, failure, steps) = finished.unwrap();
            println!("{scenario:?} has {steps} steps that can fail ({failure:?})");
            // The test must not pass because nothing has failed.
            let can_fail = match failure {
                Failure::Target => scenario.calls_target(),
                Failure::Store(_) => scenario.replaces_record(),
            };
            assert_eq!(steps > 0, can_fail, "{scenario:?}, {failure:?}");
        }
    }

    /// The disk has `detaching`, although the agent was told that storing it has failed. If that stayed there, the next
    /// agent would cut the node off, which has been told since that it has the volume.
    #[tokio::test]
    async fn attach_after_a_failed_detach_outlives_the_agent() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        for _ in 0..ANSWERS_BEFORE_REPORT {
            agent.attach(id, "node-1").await.unwrap();
        }
        fail_store_after(&nas, 0, StoreFailure::Stored);
        agent.detach(id, Some("node-1")).await.unwrap_err();

        let export = agent.attach(id, "node-1").await.unwrap().export;
        let next_agent = nas.started_agent().await;
        assert_eq!(nas.exports(), [export]);
        nas.assert_consistent(&next_agent).await;
    }

    /// The order of the steps, written down once. The tests above only check what is true at each of them.
    #[tokio::test]
    async fn every_state_is_stored_before_the_step_that_it_announces() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        nas.observer.take_steps();

        agent.attach(id, "node-1").await.unwrap();
        // attaching, attached, one answer
        let attach = [
            "store the record",
            "export",
            "store the record",
            "store the record",
        ];
        assert_eq!(nas.observer.take_steps(), attach);

        agent.expand(id, LARGER_SIZE).await.unwrap();
        let expand = [
            "store the record",
            "reserve more space",
            "set the new size",
            "store the record",
            "announce the new size",
        ];
        assert_eq!(nas.observer.take_steps(), expand);

        agent.detach(id, Some("node-1")).await.unwrap();
        let detach = ["store the record", "fence", "store the record"];
        assert_eq!(nas.observer.take_steps(), detach);

        agent.delete(id).await.unwrap();
        let delete = [
            "store the record",
            "rename the directory",
            "remove the files",
        ];
        assert_eq!(nas.observer.take_steps(), delete);
    }

    #[tokio::test]
    async fn attach_twice_returns_the_same_generation() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let first = agent.attach(id, "node-1").await.unwrap();
        assert_eq!(first.export.volume, id);
        assert_eq!(first.export.generation, Generation::FIRST);
        assert_eq!(first.host, host_identity(agent.instance, "node-1"));
        assert_eq!(agent.attach(id, "node-1").await.unwrap(), first);
        assert_eq!(nas.exports(), [first.export]);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn attach_elsewhere_is_refused() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let attached = created(&agent, "attached").await;
        let export = agent.attach(attached, "node-1").await.unwrap().export;
        let half_attached = created(&agent, "half attached").await;
        nas.target.interrupt_after(3, Interruption::Fail);
        agent.attach(half_attached, "node-1").await.unwrap_err();

        for id in [attached, half_attached] {
            let before = (nas.record(id), nas.target.exports());
            assert_eq!(
                agent.attach(id, "node-2").await,
                Err(AgentError::AttachedElsewhere {
                    node: "node-1".to_string()
                })
            );
            assert_eq!((nas.record(id), nas.target.exports()), before);
        }

        agent.detach(attached, Some("node-1")).await.unwrap();
        let moved = agent.attach(attached, "node-2").await.unwrap().export;
        assert_eq!(moved.generation, export.generation.next());
    }

    #[tokio::test]
    async fn detach_from_a_node_that_does_not_hold_it_changes_nothing() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.detach(id, Some("node-2")).await.unwrap();
        agent.attach(id, "node-1").await.unwrap();
        nas.observer.take_steps();

        let before = (nas.record(id), nas.target.exports());
        agent.detach(id, Some("node-2")).await.unwrap();
        assert_eq!((nas.record(id), nas.target.exports()), before);
        assert_eq!(nas.observer.take_steps(), Vec::<&str>::new());

        // The note about a node that lost the volume stays as well.
        nas.reboot();
        let agent = nas.start_agent().await;
        let interrupted = nas.record(id);
        agent.detach(id, Some("node-2")).await.unwrap();
        assert_eq!(nas.record(id), interrupted);
        assert_ne!(interrupted.interrupted, None);
    }

    #[tokio::test]
    async fn detach_without_a_node_means_whichever_holds_it() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        for _ in 0..2 {
            agent.detach(id, None).await.unwrap();
            assert_eq!(nas.record(id).state, VolumeState::Detached);
            assert_eq!(nas.exports(), []);
        }
    }

    #[tokio::test]
    async fn failed_export_is_fenced_before_the_next_generation() {
        for steps in 0..4 {
            let nas = TestNas::new();
            let agent = nas.start_agent().await;
            let id = created(&agent, "pvc-1").await;
            nas.target.interrupt_after(steps, Interruption::Fail);
            let error = agent.attach(id, "node-1").await.unwrap_err();
            assert!(matches!(error, AgentError::Internal(_)), "{error}");
            let VolumeState::Attaching(failed) = nas.record(id).state else {
                panic!("{:?}", nas.record(id));
            };

            // As long as the fence does not work, nothing else is exported.
            nas.target.interrupt_after(0, Interruption::Fail);
            agent.attach(id, "node-1").await.unwrap_err();
            assert!(matches!(nas.record(id).state, VolumeState::Detaching(_)));

            nas.observer.take_steps();
            let export = agent.attach(id, "node-1").await.unwrap().export;
            assert_eq!(export.generation, failed.generation.next());
            assert_ne!(export.nonce, failed.nonce);
            assert_eq!(nas.exports(), [export]);
            let steps = nas.observer.take_steps();
            let position = |name| steps.iter().position(|step| *step == name).unwrap();
            assert!(position("fence") < position("export"), "{steps:?}");
            nas.assert_consistent(&agent).await;
        }
    }

    #[tokio::test]
    async fn reboot_turns_every_attachment_into_detached_with_a_note() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let attached = created(&agent, "attached").await;
        agent.attach(attached, "node-1").await.unwrap();
        let attaching = created(&agent, "attaching").await;
        nas.target.interrupt_after(3, Interruption::Fail);
        agent.attach(attaching, "node-1").await.unwrap_err();
        let detaching = created(&agent, "detaching").await;
        agent.attach(detaching, "node-1").await.unwrap();
        nas.target.interrupt_after(0, Interruption::Fail);
        agent.detach(detaching, None).await.unwrap_err();
        let detached = created(&agent, "detached").await;

        nas.reboot();
        nas.observer.take_steps();
        let agent = nas.start_agent().await;
        // There is nothing to fence, so everything is done when the agent has started.
        for id in [attached, attaching, detaching] {
            let record = nas.record(id);
            assert_eq!(record.state, VolumeState::Detached);
            let expected_note = note("node-1", AgentDetachReason::NasRestart);
            assert_eq!(record.interrupted, expected_note);
            assert_eq!(view(&agent, id).await.record, Ok(record));
        }
        assert_eq!(nas.record(detached).interrupted, None);
        assert!(!nas.observer.take_steps().contains(&"fence"));
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn reattach_after_reboot_gets_a_higher_generation_and_new_nonce() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let before = agent.attach(id, "node-1").await.unwrap().export;
        nas.reboot();
        let agent = nas.start_agent().await;
        // Kubernetes does not call Detach in between.
        let after = agent.attach(id, "node-1").await.unwrap().export;
        assert_eq!(after.generation, before.generation.next());
        assert_ne!(after.nonce, before.nonce);
        assert_eq!(nas.exports(), [after]);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn node_is_reported_only_after_three_answers_also_across_restart() {
        let mut nas = TestNas::new();
        let mut agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        for generation in 1..=2 {
            for answers in 1..=5 {
                let attachment = agent.attach(id, "node-1").await.unwrap();
                assert_eq!(attachment.export.generation, Generation(generation));
                agent = nas.start_agent().await;
                let view = view(&agent, id).await;
                assert_eq!(view.attached_node(), Some("node-1"));
                let expected = (answers >= 3).then_some("node-1");
                assert_eq!(view.reported_node(), expected, "after {answers} answers");
            }
            nas.reboot();
            agent = nas.start_agent().await;
            assert_eq!(view(&agent, id).await.reported_node(), None);
        }
    }

    #[tokio::test]
    async fn incomplete_export_at_start_is_fenced_and_detached() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let broken = created(&agent, "broken").await;
        let export = agent.attach(broken, "node-1").await.unwrap().export;
        nas.break_export(&export);
        let missing = created(&agent, "missing").await;
        let export = agent.attach(missing, "node-1").await.unwrap().export;
        nas.target
            .withdraw(&export, &nas.data_path(missing))
            .unwrap();

        let agent = nas.started_agent().await;
        for id in [broken, missing] {
            let record = nas.record(id);
            assert_eq!(record.state, VolumeState::Detached);
            let expected_note = note("node-1", AgentDetachReason::IncompleteExport);
            assert_eq!(record.interrupted, expected_note);
        }
        assert_eq!(nas.exports(), []);
        nas.assert_consistent(&agent).await;

        let export = agent.attach(broken, "node-1").await.unwrap().export;
        assert_eq!(export.generation, Generation::FIRST.next());
    }

    /// Whether the export is complete does not matter: nobody was ever told about it.
    #[tokio::test]
    async fn interrupted_attach_goes_forward_through_the_fence_at_start() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        // The export works, and then the state `attached` cannot be stored.
        fail_store_after(&nas, 1, StoreFailure::Lost);
        agent.attach(id, "node-1").await.unwrap_err();
        assert!(matches!(nas.record(id).state, VolumeState::Attaching(_)));
        assert_eq!(nas.target.exports()[0].1, ExportStatus::Complete);

        let agent = nas.started_agent().await;
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn complete_export_at_start_is_adopted_untouched() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let attachment = agent.attach(id, "node-1").await.unwrap();
        let before = (nas.record(id), nas.target.exports());
        nas.observer.take_steps();

        let agent = nas.started_agent().await;
        assert_eq!(
            nas.observer.take_steps(),
            ["list the exports", "compare the export"]
        );
        assert_eq!((nas.record(id), nas.target.exports()), before);
        assert_eq!(agent.attach(id, "node-1").await.unwrap(), attachment);
    }

    #[tokio::test]
    async fn own_export_without_record_is_withdrawn() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let instance = agent.instance;
        let healthy = created(&agent, "healthy").await;
        let export = agent.attach(healthy, "node-1").await.unwrap().export;
        let detached = created(&agent, "detached").await;
        // One belongs to no volume, one to a volume that is not attached, and one to a volume with another export.
        for volume in [volume_id(instance, "gone"), detached, healthy] {
            let stray = ExportName {
                volume,
                nonce: export.nonce ^ 1,
                ..export
            };
            nas.observer.observation().strays.insert(stray.to_string());
            nas.export_directly(stray);
        }
        fs::remove_dir_all(nas.volume_directory(volume_id(instance, "gone"))).unwrap();

        let agent = nas.started_agent().await;
        assert_eq!(nas.exports(), [export]);
        nas.observer.observation().violations.clear();
        assert_eq!(agent.list().await.unwrap().len(), 2);
        created(&agent, "gone").await;
        nas.assert_consistent(&agent).await;
    }

    /// An export that no record names may still have a writer, so the volume waits for its fence like for any other.
    #[tokio::test]
    async fn volume_with_an_unknown_export_is_not_attached_before_its_fence() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let stray = ExportName {
            instance: agent.instance,
            volume: id,
            generation: Generation(7),
            nonce: 7,
        };
        nas.observer.observation().strays.insert(stray.to_string());
        nas.export_directly(stray);
        nas.fencer.hang(id);

        nas.answer_limit = SHORT;
        let agent = nas.start_agent().await;
        wait_until_being_fenced(&agent, id).await;
        for _ in 0..2 {
            let refused = agent.attach(id, "node-1").await;
            assert_eq!(refused, Err(AgentError::NotFenced));
        }
        assert_eq!(nas.exports(), [stray]);

        nas.fencer.resume(id);
        wait_until_idle(&agent).await;
        assert_eq!(nas.exports(), []);
        nas.answer_limit = LONG;
        let agent = nas.start_agent().await;
        let export = agent.attach(id, "node-1").await.unwrap().export;
        assert_eq!(nas.exports(), [export]);
    }

    #[tokio::test]
    async fn foreign_instance_stops_the_start() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let export = agent.attach(id, "node-1").await.unwrap().export;
        nas.break_export(&export);
        let other_instance = InstanceId(Uuid::from_u128(1));
        let foreign = ExportName {
            instance: other_instance,
            volume: volume_id(other_instance, "pvc-1"),
            ..export
        };
        nas.export_directly(foreign);
        let unfinished = nas.directory.path().join(format!("volumes/.creating-{id}"));
        fs::create_dir(&unfinished).unwrap();
        let before = (nas.record(id), nas.target.exports());

        let refused = nas.try_start_agent().await.map(drop);
        assert_eq!(refused, Err(AgentError::ForeignInstance(other_instance)));
        assert_eq!((nas.record(id), nas.target.exports()), before);
        assert!(unfinished.exists());
    }

    #[tokio::test]
    async fn not_fenced_volume_cannot_be_attached_until_the_worker_returns_or_the_nas_reboots() {
        for reboot in [false, true] {
            let mut nas = TestNas::new();
            let agent = nas.start_agent().await;
            let id = created(&agent, "pvc-1").await;
            let old_export = agent.attach(id, "node-1").await.unwrap().export;
            nas.fencer.hang(id);
            nas.answer_limit = SHORT;
            let agent = nas.start_agent().await;
            start_to_fence(&agent, id, agent.detach(id, Some("node-1"))).await;
            let refused = agent.detach(id, Some("node-1")).await;
            assert_eq!(refused, Err(AgentError::NotFenced));
            for node in ["node-1", "node-2"] {
                assert_eq!(agent.attach(id, node).await, Err(AgentError::NotFenced));
            }
            assert_eq!(agent.delete(id).await, Err(AgentError::NotFenced));
            let not_fenced = view(&agent, id).await;
            let state = not_fenced.record.as_ref().unwrap().state.clone();
            assert!(matches!(state, VolumeState::Detaching(_)), "{state:?}");
            assert_eq!(not_fenced.attached_node(), Some("node-1"));
            assert_eq!(not_fenced.reported_node(), None);
            assert_eq!(nas.exports(), [old_export]);

            nas.answer_limit = LONG;
            let agent = if reboot {
                nas.reboot();
                nas.start_agent().await
            } else {
                // Nobody has to call again.
                nas.fencer.resume(id);
                wait_until_idle(&agent).await;
                assert_eq!(nas.record(id).state, VolumeState::Detached);
                nas.start_agent().await
            };
            assert_eq!(nas.record(id).state, VolumeState::Detached);
            let export = agent.attach(id, "node-2").await.unwrap().export;
            assert_eq!(export.generation, old_export.generation.next());
            assert_eq!(nas.exports(), [export]);
        }
    }

    /// After a failed fence, Kubernetes may call only `Attach`. That then finishes the fence, whichever node it was
    /// for.
    #[tokio::test]
    async fn attach_after_a_failed_detach_takes_effect_after_the_fence() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let old_export = agent.attach(id, "node-1").await.unwrap().export;
        nas.answer_limit = SHORT;
        let agent = nas.start_agent().await;
        nas.target.interrupt_after(0, Interruption::Fail);
        agent.detach(id, Some("node-1")).await.unwrap_err();
        wait_until_idle(&agent).await;
        assert!(matches!(nas.record(id).state, VolumeState::Detaching(_)));

        nas.fencer.hang(id);
        start_to_fence(&agent, id, agent.attach(id, "node-2")).await;
        let refused = agent.attach(id, "node-2").await;
        assert_eq!(refused, Err(AgentError::NotFenced));
        assert_eq!(nas.exports(), [old_export]);

        // Nobody waits for the call any more, but it goes on.
        nas.fencer.resume(id);
        wait_until_idle(&agent).await;
        let exports = nas.target.exports();
        assert_eq!(exports.len(), 1);
        let (spec, status) = &exports[0];
        assert_eq!(*status, ExportStatus::Complete);
        assert_eq!(spec.host, host_identity(agent.instance, "node-2"));
        assert_eq!(spec.name.generation, old_export.generation.next());
        nas.assert_consistent(&agent).await;

        nas.answer_limit = LONG;
        let agent = nas.start_agent().await;
        agent.detach(id, Some("node-2")).await.unwrap();
        assert_eq!(nas.exports(), []);
        assert_eq!(nas.record(id).state, VolumeState::Detached);
    }

    /// A fence can end hours after `Attach` was allowed. The firewall may be gone since.
    #[tokio::test]
    async fn attach_exports_nothing_if_an_obstacle_has_appeared_during_the_fence() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let old_export = agent.attach(id, "node-1").await.unwrap().export;
        nas.answer_limit = SHORT;
        let agent = nas.start_agent().await;
        nas.target.interrupt_after(0, Interruption::Fail);
        agent.detach(id, Some("node-1")).await.unwrap_err();
        wait_until_idle(&agent).await;
        nas.fencer.hang(id);
        start_to_fence(&agent, id, agent.attach(id, "node-1")).await;

        let reason = "the firewall table is not in place".to_string();
        nas.obstacle.send_replace(Some(reason.clone()));
        // A new call does not even wait for the fence.
        let refused = agent.attach(id, "node-1").await;
        assert_eq!(refused, Err(AgentError::Obstacle(reason)));
        // The first one still runs, and finds the obstacle after the fence.
        nas.fencer.resume(id);
        wait_until_idle(&agent).await;
        assert_eq!(nas.exports(), []);
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        nas.assert_consistent(&agent).await;

        nas.obstacle.send_replace(None);
        nas.answer_limit = LONG;
        let agent = nas.start_agent().await;
        let export = agent.attach(id, "node-1").await.unwrap().export;
        assert_eq!(export.generation, old_export.generation.next());
    }

    #[tokio::test]
    async fn repeated_detach_waits_for_the_running_fence() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        nas.fencer.hang(id);
        nas.observer.take_steps();
        let (first, second) = tokio::join!(agent.detach(id, Some("node-1")), async {
            wait_until_being_fenced(&agent, id).await;
            let second = agent.detach(id, Some("node-1"));
            let (second, ()) = tokio::join!(second, async {
                tokio::time::sleep(SHORT).await;
                nas.fencer.resume(id);
            });
            second
        });
        assert_eq!((first, second), (Ok(()), Ok(())));
        let steps = nas.observer.take_steps();
        assert_eq!(steps, ["store the record", "fence", "store the record"]);
    }

    #[tokio::test]
    async fn delete_refuses_interrupted_volume() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        let in_use = Err(AgentError::InUse {
            node: "node-1".to_string(),
        });
        assert_eq!(agent.delete(id).await, in_use);
        nas.reboot();
        let agent = nas.start_agent().await;
        assert_eq!(agent.delete(id).await, in_use);
        nas.assert_consistent(&agent).await;

        agent.detach(id, None).await.unwrap();
        assert_eq!(nas.record(id).interrupted, None);
        agent.delete(id).await.unwrap();
        assert_eq!(agent.delete(id).await, Err(AgentError::NotFound));
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn same_create_twice_is_one_volume() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let first = agent.create(request("pvc-1")).await.unwrap();
        let record = first.record.clone().unwrap();
        assert_eq!(first.id, volume_id(agent.instance, "pvc-1"));
        assert_eq!(
            (record.csi_name.as_str(), record.size_bytes),
            ("pvc-1", SIZE)
        );
        assert_eq!(record.claim, request("pvc-1").claim);
        let created_at: prost_types::Timestamp = record.created_at.parse().unwrap();
        assert!(created_at.seconds > 1_700_000_000);
        for csi_agent in [agent.clone(), nas.start_agent().await] {
            assert_eq!(csi_agent.create(request("pvc-1")).await.unwrap(), first);
            assert_eq!(
                csi_agent.list().await.unwrap(),
                std::slice::from_ref(&first)
            );
        }
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn create_with_other_size_already_exists() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let created = agent.create(request("pvc-1")).await.unwrap();
        let other_size = CreateRequest {
            size_bytes: SIZE + 1,
            ..request("pvc-1")
        };
        assert_eq!(
            agent.create(other_size).await,
            Err(AgentError::AlreadyExists)
        );
        assert_eq!(agent.list().await.unwrap(), [created]);
        // Rounded, this is the same size.
        let same_size = CreateRequest {
            size_bytes: SIZE - 1,
            ..request("pvc-1")
        };
        agent.create(same_size).await.unwrap();
    }

    /// The last sync of a creation has failed, and then nothing could be changed any more.
    #[tokio::test]
    async fn create_that_could_not_tell_whether_it_worked_can_be_repeated() {
        fn failing_sync_without_return(directory: &Path) -> io::Result<()> {
            for entry in fs::read_dir(directory)? {
                let name = entry?.file_name().into_string().unwrap();
                let obstacle = directory.join(format!(".creating-{name}")).join("obstacle");
                if !name.starts_with('.') && !obstacle.exists() {
                    fs::create_dir_all(obstacle)?;
                    return Err(Errno::IO.into());
                }
            }
            Ok(())
        }
        let mut nas = TestNas::new();
        nas.change_files = |files| files.sync_directory = failing_sync_without_return;
        let agent = nas.start_agent().await;
        let error = agent.create(request("pvc-1")).await.unwrap_err();
        assert!(matches!(error, AgentError::Internal(_)), "{error}");
        // The disk shows it, so the list must not hide it.
        let id = volume_id(agent.instance, "pvc-1");
        assert!(view(&agent, id).await.record.is_ok());

        nas.observer.take_steps();
        agent.create(request("pvc-1")).await.unwrap();
        // Only this makes sure that the disk takes changes again.
        assert_eq!(nas.observer.take_steps(), ["store the record"]);
    }

    #[tokio::test]
    async fn parallel_calls_get_busy() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let other = created(&agent, "pvc-2").await;
        nas.observer.hold(Moment::Before("export"));
        let (attached, ()) = tokio::join!(agent.attach(id, "node-1"), async {
            nas.observer.wait_until_holding().await;
            for refused in [
                agent.attach(id, "node-1").await.unwrap_err(),
                agent.attach(id, "node-2").await.unwrap_err(),
                agent.detach(id, None).await.unwrap_err(),
                agent.delete(id).await.unwrap_err(),
                agent.expand(id, LARGER_SIZE).await.unwrap_err(),
                agent.create(request("pvc-1")).await.unwrap_err(),
                agent.accept_write_loss(id).await.unwrap_err(),
            ] {
                assert_eq!(refused, AgentError::Busy);
            }
            // Other volumes carry on, and the list does not wait.
            agent.expand(other, LARGER_SIZE).await.unwrap();
            agent.delete(other).await.unwrap();
            let state = view(&agent, id).await.record.unwrap().state;
            assert!(matches!(state, VolumeState::Attaching(_)), "{state:?}");
            nas.observer.release();
        });
        assert_eq!(nas.exports(), [attached.unwrap().export]);
        nas.assert_consistent(&agent).await;
    }

    /// If the volume were free before the export has ended, a fence could come first and find nothing to do.
    #[tokio::test]
    async fn volume_stays_locked_while_an_export_hangs() {
        let mut nas = TestNas::new();
        let id = created(&nas.start_agent().await, "pvc-1").await;
        nas.answer_limit = SHORT;
        let agent = nas.start_agent().await;
        nas.observer.hold(Moment::Before("export"));
        // The caller gets an answer all the same.
        assert_eq!(agent.attach(id, "node-1").await, Err(AgentError::Busy));
        assert_eq!(agent.detach(id, None).await, Err(AgentError::Busy));
        nas.observer.release();
        wait_until_idle(&agent).await;
        let state = nas.record(id).state;
        assert!(matches!(state, VolumeState::Attached { .. }), "{state:?}");
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn same_create_at_once_is_one_volume() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        nas.observer.hold(Moment::Before("format"));
        let (first, second) = tokio::join!(agent.create(request("pvc-1")), async {
            nas.observer.wait_until_holding().await;
            // It is not a volume before it is finished.
            assert_eq!(agent.list().await.unwrap(), []);
            let second = agent.create(request("pvc-1")).await;
            nas.observer.release();
            second
        });
        assert_eq!(second, Err(AgentError::Busy));
        assert_eq!(agent.list().await.unwrap(), [first.unwrap()]);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn start_does_not_wait_for_a_hanging_fence() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let hanging = created(&agent, "hanging").await;
        let export = agent.attach(hanging, "node-1").await.unwrap().export;
        nas.break_export(&export);
        let healthy = created(&agent, "healthy").await;
        nas.fencer.hang(hanging);

        let agent = nas.start_agent().await;
        assert!(matches!(
            nas.record(hanging).state,
            VolumeState::Detaching(_)
        ));
        assert_eq!(agent.list().await.unwrap().len(), 2);
        agent.attach(healthy, "node-1").await.unwrap();
        agent.detach(healthy, Some("node-1")).await.unwrap();
        assert_eq!(view(&agent, hanging).await.reported_node(), None);

        nas.fencer.resume(hanging);
        wait_until_idle(&agent).await;
        assert_eq!(nas.record(hanging).state, VolumeState::Detached);
    }

    #[tokio::test]
    async fn cancelled_call_still_finishes() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        nas.observer.hold(Moment::Before("export"));
        let attach = agent.attach(id, "node-1");
        tokio::time::timeout(SHORT, attach).await.unwrap_err();
        nas.observer.release();
        wait_until_idle(&agent).await;
        assert!(matches!(nas.record(id).state, VolumeState::Attached { .. }));

        nas.fencer.hang(id);
        let detach = agent.detach(id, Some("node-1"));
        tokio::time::timeout(SHORT, detach).await.unwrap_err();
        nas.fencer.resume(id);
        wait_until_idle(&agent).await;
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn clock_in_the_past_changes_nothing() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let before = agent.attach(id, "node-1").await.unwrap().export;

        // Before 1970, as if the NAS had lost its clock.
        nas.now = || SystemTime::UNIX_EPOCH - Duration::from_secs(1_000_000_000);
        nas.reboot();
        let agent = nas.started_agent().await;
        let interrupted = nas.record(id).interrupted;
        assert_eq!(interrupted, note("node-1", AgentDetachReason::NasRestart));
        let after = agent.attach(id, "node-1").await.unwrap().export;
        assert_eq!(after.generation, before.generation.next());
        let younger = created(&agent, "pvc-2").await;
        assert!(nas.record(younger).created_at < nas.record(id).created_at);

        nas.now = SystemTime::now;
        let agent = nas.started_agent().await;
        assert_eq!(agent.attach(id, "node-1").await.unwrap().export, after);
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn damaged_record_blocks_only_its_volume() {
        let mut nas = TestNas::new();
        let agent = nas.start_agent().await;
        let damaged = created(&agent, "damaged").await;
        let export = agent.attach(damaged, "node-1").await.unwrap().export;
        let healthy = created(&agent, "healthy").await;
        agent.attach(healthy, "node-1").await.unwrap();
        let record_path = nas.volume_directory(damaged).join("volume.json");
        for reboot in [false, true] {
            if reboot {
                nas.reboot();
            }
            fs::write(&record_path, "{").unwrap();
            let kernel = nas.target.exports();
            let agent = nas.started_agent().await;
            // The node may be working with it. Nobody else gets the volume.
            if !reboot {
                assert_eq!(nas.target.exports(), kernel);
                assert!(nas.exports().contains(&export));
            }

            let view = view(&agent, damaged).await;
            assert!(view.record.as_ref().unwrap_err().contains("is damaged"));
            assert_eq!((view.attached_node(), view.reported_node()), (None, None));
            // Never `NotFound`, which the controller would take for a finished deletion.
            for error in [
                agent.create(request("damaged")).await.unwrap_err(),
                agent.attach(damaged, "node-1").await.unwrap_err(),
                agent.detach(damaged, None).await.unwrap_err(),
                agent.expand(damaged, LARGER_SIZE).await.unwrap_err(),
                agent.delete(damaged).await.unwrap_err(),
                agent.accept_write_loss(damaged).await.unwrap_err(),
            ] {
                assert!(matches!(error, AgentError::DamagedRecord(_)), "{error}");
            }
            assert_eq!(fs::read_to_string(&record_path).unwrap(), "{");
            assert_eq!(fs::metadata(nas.data_path(damaged)).unwrap().len(), SIZE);

            for _ in 0..3 {
                agent.attach(healthy, "node-1").await.unwrap();
            }
            let healthy = agent.list().await.unwrap();
            assert!(
                healthy
                    .iter()
                    .any(|view| view.reported_node() == Some("node-1"))
            );
        }
    }

    /// For example after one read error at the start, or because the owner has repaired the record.
    #[tokio::test]
    async fn record_that_can_be_read_again_unblocks_its_volume() {
        for reboot in [false, true] {
            let mut nas = TestNas::new();
            let agent = nas.start_agent().await;
            let id = created(&agent, "pvc-1").await;
            let export = agent.attach(id, "node-1").await.unwrap().export;
            let record_path = nas.volume_directory(id).join("volume.json");
            let elsewhere = nas.directory.path().join("elsewhere");
            fs::rename(&record_path, &elsewhere).unwrap();
            // It can be opened, but not read.
            fs::create_dir(&record_path).unwrap();
            if reboot {
                nas.reboot();
            }
            let agent = nas.started_agent().await;
            let error = agent.attach(id, "node-1").await.unwrap_err();
            assert!(matches!(error, AgentError::DamagedRecord(_)), "{error}");

            fs::remove_dir(&record_path).unwrap();
            fs::rename(&elsewhere, &record_path).unwrap();
            // Until now, nobody could say whose export this is.
            nas.observer.observation().violations.clear();
            let attached = agent.attach(id, "node-1").await.unwrap().export;
            if reboot {
                assert_eq!(attached.generation, export.generation.next());
            } else {
                // The node has been working with it all the time.
                assert_eq!(attached, export);
            }
            nas.assert_consistent(&agent).await;
            agent.detach(id, Some("node-1")).await.unwrap();
            nas.assert_consistent(&agent).await;
        }
    }

    /// The way that `docs/operations.md` describes, because `delete` refuses such a volume: the owner stops the agent, moves
    /// the volume's directory away, starts the agent, and puts the data into a new volume.
    #[tokio::test]
    async fn owner_can_take_the_data_of_a_volume_with_a_damaged_record_into_a_new_one() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let damaged = created(&agent, "damaged").await;
        let export = agent.attach(damaged, "node-1").await.unwrap().export;
        let mut content = fs::read(nas.data_path(damaged)).unwrap();
        *content.last_mut().unwrap() = b'x';
        fs::write(nas.data_path(damaged), &content).unwrap();
        fs::write(nas.volume_directory(damaged).join("volume.json"), "{").unwrap();
        nas.observer.observation().strays.insert(export.to_string());

        let away = nas.directory.path().join("away");
        fs::rename(nas.volume_directory(damaged), &away).unwrap();
        let agent = nas.started_agent().await;
        assert_eq!(nas.exports(), []);
        assert!(agent.list().await.unwrap().is_empty());
        // Kubernetes takes this for a finished detach and a finished deletion.
        let detached = agent.detach(damaged, Some("node-1")).await;
        assert_eq!(detached, Err(AgentError::NotFound));
        assert_eq!(agent.delete(damaged).await, Err(AgentError::NotFound));

        let new = created(&agent, "new").await;
        agent.attach(new, "node-1").await.unwrap();
        agent.detach(new, Some("node-1")).await.unwrap();
        fs::rename(away.join("data.img"), nas.data_path(new)).unwrap();
        agent.attach(new, "node-1").await.unwrap();
        assert!(fs::read(nas.data_path(new)).unwrap() == content);
        nas.assert_consistent(&agent).await;
    }

    /// Every attachment changes the record, so a copy is nearly always older than the volume.
    #[tokio::test]
    async fn old_copy_of_a_damaged_record_helps_as_long_as_the_volume_has_not_grown() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let record_path = nas.volume_directory(id).join("volume.json");
        let copy = fs::read(&record_path).unwrap();
        for _ in 0..2 {
            agent.attach(id, "node-1").await.unwrap();
            agent.detach(id, Some("node-1")).await.unwrap();
        }
        let last = agent.attach(id, "node-1").await.unwrap().export;
        nas.observer.observation().strays.insert(last.to_string());

        fs::write(&record_path, &copy).unwrap();
        let agent = nas.started_agent().await;
        // The old node is cut off first.
        assert_eq!(nas.exports(), []);
        agent.attach(id, "node-2").await.unwrap();
        nas.assert_consistent(&agent).await;

        agent.detach(id, Some("node-2")).await.unwrap();
        agent.expand(id, LARGER_SIZE).await.unwrap();
        fs::write(&record_path, &copy).unwrap();
        let agent = nas.started_agent().await;
        let error = agent.attach(id, "node-1").await.unwrap_err();
        assert!(matches!(error, AgentError::BackingFile(_)), "{error}");
        // `delete` accepts a file with the wrong size.
        agent.delete(id).await.unwrap();
    }

    #[tokio::test]
    async fn failed_write_back_blocks_the_next_attach_also_after_a_restart() {
        let mut nas = TestNas::new();
        let mut agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        nas.target.interrupt_after(3, Interruption::Fail);
        // The node is cut off, so this is a success.
        agent.detach(id, Some("node-1")).await.unwrap();
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        assert_eq!(nas.exports(), []);
        assert!(nas.note_path(id).exists());

        for restart in ["none", "agent", "NAS"] {
            match restart {
                "agent" => agent = nas.start_agent().await,
                "NAS" => {
                    nas.reboot();
                    agent = nas.start_agent().await;
                }
                _ => {}
            }
            let error = agent.attach(id, "node-2").await.unwrap_err();
            assert_eq!(error, AgentError::WriteBackFailed(id), "{restart}");
            let view = view(&agent, id).await;
            assert!(view.write_back_failed);
            assert!(view.record.is_ok());
            nas.assert_consistent(&agent).await;
        }
        let message = AgentError::WriteBackFailed(id).to_string();
        assert!(message.contains(&format!("ugreen-csi agent accept-write-loss {id}")));

        agent.delete(id).await.unwrap();
        nas.assert_consistent(&agent).await;
        // A new volume under the same ID has nothing to do with it.
        created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
    }

    /// The worker of an earlier agent can leave the note after the new agent has looked for it.
    #[tokio::test]
    async fn note_that_appears_later_blocks_the_attach_too() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        fs::write(nas.note_path(id), "").unwrap();
        let refused = agent.attach(id, "node-1").await;
        assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
        assert!(view(&agent, id).await.write_back_failed);
    }

    /// The worker has reported the error but could not leave the note. Only the agent knows of it now.
    #[tokio::test]
    async fn write_error_is_not_forgotten_if_the_worker_could_not_note_it() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        // Nothing can be created under this name.
        std::os::unix::fs::symlink("/nonexistent/note", nas.note_path(id)).unwrap();
        nas.target.interrupt_after(3, Interruption::Fail);
        nas.observer.take_steps();
        // One more fence would find no error any more, so there is none before the note is there.
        for expected_steps in [
            vec!["store the record", "fence", "note the write error"],
            vec!["note the write error"],
        ] {
            agent.detach(id, Some("node-1")).await.unwrap_err();
            assert_eq!(nas.observer.take_steps(), expected_steps);
            assert!(matches!(nas.record(id).state, VolumeState::Detaching(_)));
            assert!(view(&agent, id).await.write_back_failed);
        }

        fs::remove_file(nas.note_path(id)).unwrap();
        agent.detach(id, Some("node-1")).await.unwrap();
        assert!(nas.note_path(id).exists());
        let expected_steps = ["note the write error", "fence", "store the record"];
        assert_eq!(nas.observer.take_steps(), expected_steps);
        let refused = agent.attach(id, "node-1").await;
        assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
    }

    /// The second fence can hang on the same disk without a limit, and then the agent is updated.
    #[tokio::test]
    async fn write_error_outlives_an_agent_that_ends_during_the_second_fence() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        nas.target.fail_next_write_back(WriteBackFailure::NotNoted);
        nas.observer.take_moments();
        // Before and after each of: store the record, fence, note the write error.
        nas.observer.stop_after(6);
        agent.detach(id, Some("node-1")).await.unwrap_err();
        let last_moment = nas.observer.take_moments().pop();
        assert_eq!(last_moment, Some(Moment::Before("fence")));

        nas.forget_stopped_agent();
        let agent = nas.started_agent().await;
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        let refused = agent.attach(id, "node-2").await;
        assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn write_error_is_not_forgotten_if_the_operation_crashes() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        nas.target.fail_next_write_back(WriteBackFailure::NotNoted);
        nas.observer.observation().crash = Some(Moment::Before("note the write error"));
        let error = agent.detach(id, Some("node-1")).await.unwrap_err();
        assert!(error.to_string().contains("crashed"), "{error}");
        assert!(!nas.note_path(id).exists());
        assert!(view(&agent, id).await.write_back_failed);

        nas.observer.take_steps();
        let refused = agent.attach(id, "node-2").await;
        assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
        assert_eq!(nas.observer.take_steps()[0], "note the write error");
        assert!(nas.note_path(id).exists());
        nas.assert_consistent(&agent).await;
    }

    /// The node is cut off, so the volume is `detached`. What is left of the export does no harm.
    #[tokio::test]
    async fn next_agent_removes_the_rest_of_an_export_after_two_write_errors() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let export = agent.attach(id, "node-1").await.unwrap().export;
        nas.target.fail_next_write_back(WriteBackFailure::Noted);
        // The same step of the second fence.
        nas.target.interrupt_after(7, Interruption::Fail);
        agent.detach(id, Some("node-1")).await.unwrap();
        assert_eq!(nas.record(id).state, VolumeState::Detached);
        assert_eq!(nas.exports(), [export]);
        assert_eq!(nas.target.exports()[0].1, ExportStatus::Incomplete);
        nas.observer.observation().violations.clear();

        let agent = nas.started_agent().await;
        nas.observer.observation().violations.clear();
        nas.assert_consistent(&agent).await;
        let refused = agent.attach(id, "node-1").await;
        assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
    }

    /// The disk reports the error only to the growth, and never again.
    #[tokio::test]
    async fn failed_sync_of_a_growth_blocks_the_next_attach() {
        static HAS_FAILED: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
        fn fail_once(has_failed: &AtomicBool) -> io::Result<()> {
            if has_failed.swap(true, Ordering::Relaxed) {
                Ok(())
            } else {
                Err(Errno::IO.into())
            }
        }
        let failing_once: [fn(&mut VolumeFiles); 2] = [
            |files| files.sync_data = |_| fail_once(&HAS_FAILED[0]),
            |files| files.sync_data = |_| fail_once(&HAS_FAILED[1]),
        ];
        for (can_note, change_files) in [true, false].into_iter().zip(failing_once) {
            let mut nas = TestNas::new();
            nas.change_files = change_files;
            let agent = nas.start_agent().await;
            let id = created(&agent, "pvc-1").await;
            let export = agent.attach(id, "node-1").await.unwrap().export;
            if !can_note {
                std::os::unix::fs::symlink("/nonexistent/note", nas.note_path(id)).unwrap();
            }
            let error = agent.expand(id, LARGER_SIZE).await.unwrap_err();
            assert!(error.to_string().contains("may be lost"), "{error}");
            assert_eq!(nas.note_path(id).exists(), can_note);
            // The node carries on, but the owner can see it.
            assert!(view(&agent, id).await.write_back_failed);
            assert_eq!(nas.exports(), [export]);

            if !can_note {
                // Nothing goes on before the error is safely on the disk.
                agent.expand(id, LARGER_SIZE).await.unwrap_err();
                assert_eq!(nas.record(id).growing_to, Some(LARGER_SIZE));
                fs::remove_file(nas.note_path(id)).unwrap();
            }
            agent.expand(id, LARGER_SIZE).await.unwrap();
            nas.assert_consistent(&agent).await;
            // Not while the node goes on writing.
            assert_eq!(
                agent.accept_write_loss(id).await,
                Err(AgentError::InUse {
                    node: "node-1".to_string()
                })
            );
            for agent in [agent, nas.start_agent().await] {
                agent.detach(id, Some("node-1")).await.unwrap();
                let refused = agent.attach(id, "node-2").await;
                assert_eq!(refused, Err(AgentError::WriteBackFailed(id)));
                nas.assert_consistent(&agent).await;
            }
        }
    }

    #[tokio::test]
    async fn accepted_write_loss_unblocks_the_volume() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        for _state in ["detached", "attached"] {
            let refused = agent.accept_write_loss(id).await;
            assert_eq!(refused, Err(AgentError::NotLocked(id)));
            agent.attach(id, "node-1").await.unwrap();
        }
        nas.target.interrupt_after(3, Interruption::Fail);
        agent.detach(id, Some("node-1")).await.unwrap();

        // The disk still does not work: here its file is not even there.
        let elsewhere = nas.directory.path().join("elsewhere");
        fs::rename(nas.data_path(id), &elsewhere).unwrap();
        let error = agent.accept_write_loss(id).await.unwrap_err();
        assert!(matches!(error, AgentError::BackingFile(_)), "{error}");
        assert!(view(&agent, id).await.write_back_failed);
        fs::rename(&elsewhere, nas.data_path(id)).unwrap();

        agent.accept_write_loss(id).await.unwrap();
        assert!(!view(&agent, id).await.write_back_failed);
        assert!(!nas.note_path(id).exists());
        let repeated = agent.accept_write_loss(id).await;
        assert_eq!(repeated, Err(AgentError::NotLocked(id)));
        agent.attach(id, "node-2").await.unwrap();
        nas.assert_consistent(&agent).await;
    }

    #[tokio::test]
    async fn expand_returns_the_real_size() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        agent.attach(id, "node-1").await.unwrap();
        for (requested, expected) in [
            (LARGER_SIZE - 1, LARGER_SIZE),
            (LARGER_SIZE, LARGER_SIZE),
            // Kubernetes asks for less than the volume has if an answer was lost.
            (SIZE, LARGER_SIZE),
            (1, LARGER_SIZE),
        ] {
            nas.observer.take_steps();
            let view = agent.expand(id, requested).await.unwrap();
            assert_eq!(view.record.unwrap().size_bytes, expected);
            // An earlier call may not have come this far.
            assert!(nas.observer.take_steps().contains(&"announce the new size"));
        }
        nas.assert_consistent(&agent).await;
        let error = agent.expand(id, u64::MAX).await.unwrap_err();
        assert!(matches!(error, AgentError::Internal(_)), "{error}");
    }

    /// The NAS volume is full. Neither the growth nor a lost reservation keeps the volume from being used.
    #[tokio::test]
    async fn volume_stays_usable_without_free_space() {
        let mut nas = TestNas::new();
        let id = created(&nas.start_agent().await, "pvc-1").await;
        nas.change_files = |files| files.reserve = |_, _, _| Err(Errno::NOSPC);
        let agent = nas.start_agent().await;
        let error = agent.expand(id, LARGER_SIZE).await.unwrap_err();
        assert!(matches!(error, AgentError::NoSpace { .. }), "{error}");
        let record = nas.record(id);
        assert_eq!((record.size_bytes, record.growing_to), (SIZE, None));

        agent.attach(id, "node-1").await.unwrap();
        nas.assert_consistent(&agent).await;
        let warnings = test_log::lines_with(&format!("volume {id} has lost a part of its"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("WARN"));
    }

    #[tokio::test]
    async fn attach_finishes_an_interrupted_growth() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        fail_store_after(&nas, 1, StoreFailure::Lost);
        agent.expand(id, LARGER_SIZE).await.unwrap_err();
        assert_eq!(nas.record(id).growing_to, Some(LARGER_SIZE));
        for agent in [agent, nas.start_agent().await] {
            agent.attach(id, "node-1").await.unwrap();
            let record = nas.record(id);
            assert_eq!((record.size_bytes, record.growing_to), (LARGER_SIZE, None));
        }
    }

    #[tokio::test]
    async fn missing_or_changed_data_file_is_never_exported() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let data_path = nas.data_path(id);
        let elsewhere = nas.directory.path().join("elsewhere");
        fs::rename(&data_path, &elsewhere).unwrap();
        for wrong_size in [false, true] {
            if wrong_size {
                fs::write(&data_path, "short").unwrap();
            }
            let error = agent.attach(id, "node-1").await.unwrap_err();
            assert!(matches!(error, AgentError::BackingFile(_)), "{error}");
            // Nothing was begun, so there is nothing to fence.
            assert_eq!(nas.record(id).state, VolumeState::Detached);
            assert_eq!(nas.exports(), []);
            assert_eq!(data_path.exists(), wrong_size);
        }
        fs::rename(&elsewhere, &data_path).unwrap();
        agent.attach(id, "node-1").await.unwrap();
        nas.assert_consistent(&agent).await;
    }

    /// From `deleting` there is no way back, so the volume must not get there.
    #[tokio::test]
    async fn volume_whose_data_is_elsewhere_does_not_get_stuck_in_deleting() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let elsewhere = nas.directory.path().join("elsewhere");
        fs::rename(nas.data_path(id), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, nas.data_path(id)).unwrap();
        let error = agent.delete(id).await.unwrap_err();
        assert!(matches!(error, AgentError::BackingFile(_)), "{error}");
        assert_eq!(nas.record(id).state, VolumeState::Detached);

        fs::remove_file(nas.data_path(id)).unwrap();
        fs::rename(&elsewhere, nas.data_path(id)).unwrap();
        agent.attach(id, "node-1").await.unwrap();
    }

    /// For example because the NAS volume is so full that not even a rename works.
    #[tokio::test]
    async fn delete_that_failed_half_way_can_be_repeated() {
        /// Fails as long as there is a file for it.
        fn failing_sync(directory: &Path) -> io::Result<()> {
            if directory.with_file_name("full").exists() {
                return Err(Errno::NOSPC.into());
            }
            Ok(())
        }
        let mut nas = TestNas::new();
        nas.change_files = |files| files.sync_directory = failing_sync;
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let full = nas.directory.path().join("full");
        fs::write(&full, "").unwrap();
        for agent in [agent, nas.start_agent().await] {
            agent.delete(id).await.unwrap_err();
            let view = view(&agent, id).await;
            assert_eq!(view.record.unwrap().state, VolumeState::Deleting);
            // Its data may be gone any moment.
            assert_eq!(agent.attach(id, "node-1").await, Err(AgentError::Busy));
            assert_eq!(agent.create(request("pvc-1")).await, Err(AgentError::Busy));
            assert_eq!(agent.expand(id, SIZE).await, Err(AgentError::Busy));
            agent.detach(id, Some("node-1")).await.unwrap();
        }
        fs::remove_file(&full).unwrap();
        let agent = nas.start_agent().await;
        agent.delete(id).await.unwrap();
        nas.assert_consistent(&agent).await;
    }

    /// Otherwise Kubernetes would forget a volume that comes back when the NAS restarts, with all of its space.
    #[tokio::test]
    async fn deletion_is_not_done_before_it_is_safely_on_disk() {
        /// Fails as long as there is a file for it. The first time, the renamed directory is away for a moment,
        /// so that it cannot get its old name back. Missing permissions would not stop root.
        fn failing_sync_without_return(directory: &Path) -> io::Result<()> {
            if !directory.with_file_name("read-only").exists() {
                return Ok(());
            }
            let away = directory.with_file_name("away");
            if !away.exists() {
                fs::create_dir(&away)?;
                for entry in fs::read_dir(directory)? {
                    let entry = entry?;
                    fs::rename(entry.path(), away.join(entry.file_name()))?;
                }
            }
            Err(Errno::ROFS.into())
        }
        let mut nas = TestNas::new();
        nas.change_files = |files| files.sync_directory = failing_sync_without_return;
        let agent = nas.start_agent().await;
        let id = created(&agent, "pvc-1").await;
        let read_only = nas.directory.path().join("read-only");
        fs::write(&read_only, "").unwrap();
        agent.delete(id).await.unwrap_err();
        assert!(!nas.volume_directory(id).exists());

        let renamed = format!(".deleting-{id}");
        let renamed_directory = nas.directory.path().join("volumes").join(&renamed);
        fs::rename(
            nas.directory.path().join("away").join(&renamed),
            &renamed_directory,
        )
        .unwrap();
        let data_path = renamed_directory.join("data.img");
        for _ in 0..2 {
            let error = agent.delete(id).await.unwrap_err();
            assert!(matches!(error, AgentError::Internal(_)), "{error}");
            // If the disk has the old name of the directory, that must not be the name of half a volume.
            assert!(data_path.exists());
        }
        let next_agent = nas.start_agent().await;
        let error = next_agent.delete(id).await.unwrap_err();
        assert!(matches!(error, AgentError::Internal(_)), "{error}");

        fs::remove_file(&read_only).unwrap();
        for agent in [agent, next_agent] {
            assert_eq!(agent.delete(id).await, Err(AgentError::NotFound));
            nas.assert_consistent(&agent).await;
        }
    }

    /// Nobody has checked whether it may go, for example because it is attached.
    #[tokio::test]
    async fn delete_keeps_a_volume_that_has_appeared_since_the_start() {
        let nas = TestNas::new();
        let id = created(&nas.start_agent().await, "pvc-1").await;
        let elsewhere = nas.directory.path().join("elsewhere");
        fs::rename(nas.volume_directory(id), &elsewhere).unwrap();
        let agent = nas.start_agent().await;
        fs::rename(&elsewhere, nas.volume_directory(id)).unwrap();

        let error = agent.delete(id).await.unwrap_err();
        assert!(matches!(error, AgentError::Internal(_)), "{error}");
        assert!(nas.data_path(id).exists());
        // Now the agent knows it.
        nas.assert_consistent(&agent).await;
        agent.attach(id, "node-1").await.unwrap();
        let error = agent.delete(id).await.unwrap_err();
        assert!(matches!(error, AgentError::InUse { .. }), "{error}");
    }

    /// The operation that crashes here is an attach, just before the volume is `attached`.
    #[tokio::test]
    async fn agent_looks_again_after_an_operation_has_crashed() {
        for can_look_at_once in [true, false] {
            let nas = TestNas::new();
            let agent = nas.start_agent().await;
            let id = created(&agent, "pvc-1").await;
            let moment = Moment::After("export");
            nas.observer.hold(moment);
            let (crashed, ()) = tokio::join!(agent.attach(id, "node-1"), async {
                nas.observer.wait_until_holding().await;
                if !can_look_at_once {
                    nas.target.interrupt_after(0, Interruption::Fail);
                }
                nas.observer.observation().crash = Some(moment);
                nas.observer.release();
            });
            let error = crashed.unwrap_err();
            assert!(error.to_string().contains("crashed"), "{error}");
            if can_look_at_once {
                let view = view(&agent, id).await;
                assert_eq!(view.attached_node(), Some("node-1"));
                assert_eq!(view.reported_node(), None);
            } else {
                // Better no list than one that may be wrong. But this looks again, so the next one can be right,
                // although nobody calls an operation on this volume.
                agent.list().await.unwrap_err();
                wait_until_idle(&agent).await;
                nas.assert_consistent(&agent).await;
                assert_eq!(nas.record(id).state, VolumeState::Detached);
            }

            let export = agent.attach(id, "node-1").await.unwrap().export;
            assert_eq!(export.generation, Generation::FIRST.next());
            nas.assert_consistent(&agent).await;
        }
    }

    #[tokio::test]
    async fn unknown_volume_is_not_found() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        let id = VolumeId(Uuid::from_u128(1));
        for error in [
            agent.attach(id, "node-1").await.unwrap_err(),
            agent.detach(id, Some("node-1")).await.unwrap_err(),
            agent.expand(id, SIZE).await.unwrap_err(),
            agent.delete(id).await.unwrap_err(),
            agent.accept_write_loss(id).await.unwrap_err(),
        ] {
            assert_eq!(error, AgentError::NotFound);
        }
    }

    #[tokio::test]
    async fn check_spare_says_what_is_in_the_way() {
        let nas = TestNas::new();
        let agent = nas.start_agent().await;
        agent.check_spare().await.unwrap();
        let spare_path = nas.directory.path().join("spare");
        fs::remove_file(&spare_path).unwrap();
        fs::create_dir(&spare_path).unwrap();
        let error = agent.check_spare().await.unwrap_err();
        assert!(error.to_string().contains("Move it away"), "{error}");

        fs::remove_dir(&spare_path).unwrap();
        agent.check_spare().await.unwrap();
        assert!(spare_path.is_file());
    }

    /// The owner asks for the status because something hangs, so that must not hang as well.
    #[tokio::test]
    async fn check_spare_does_not_wait_for_a_hanging_disk() {
        static HANGS: AtomicBool = AtomicBool::new(true);
        let mut nas = TestNas::new();
        nas.answer_limit = SHORT;
        nas.change_files = |files| {
            files.reserve = |_, _, _| {
                let deadline = Instant::now() + LONG;
                while HANGS.load(Ordering::Relaxed) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            };
        };
        let agent = nas.start_agent().await;
        fs::remove_file(nas.directory.path().join("spare")).unwrap();
        for _ in 0..3 {
            let check = tokio::time::timeout(LONG, agent.check_spare());
            let error = check.await.unwrap().unwrap_err();
            assert!(error.to_string().contains("does not answer"), "{error}");
        }
        // The first check still keeps the others from starting. Each of them would take one more thread.
        assert!(agent.spare_check.try_lock().is_err());

        HANGS.store(false, Ordering::Relaxed);
        drop(agent.spare_check.lock().await);
        agent.check_spare().await.unwrap();
    }
}
