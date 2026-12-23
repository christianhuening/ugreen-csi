# ugreen-csi version 1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or
> superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Kubernetes CSI driver that serves ext4 block volumes from a UGREEN NAS over NVMe/TCP, with real
fencing and automatic recovery after a NAS restart.

**Architecture:** One Rust binary with the subcommands `agent` (on the NAS; owns files, records and the kernel's
nvmet configuration), `controller` (CSI controller, stateless) and `node` (CSI node plugin). Controller and agent
speak gRPC with mutual TLS. The node plugin gets everything it needs through the publish context.

**Tech Stack:** Rust 1.99.1 (edition 2024), tonic/prost 0.14, tokio, rustix, rcgen, serde; Nix flake with NixOS VM
tests (kernel 6.18.15 on the NAS side, k3s 1.37.3); Helm; GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-22-ugreen-csi-design.md`. Read it completely before any task. It decides
behaviour; this plan decides files, names and tests.

## Global Constraints

- Driver name `ugreen-csi.huenix.de`; NQN prefix `nqn.2026-12.de.huenix.ugreen-csi`. Never any other value.
- Apache-2.0. Do not copy code from GPL projects (truenas-csi, targetd, ugos-cli). Copied Apache code keeps its notice.
- The repository is public: no private addresses, host names, serials, or names of the owner's applications. Examples
  use 192.0.2.0/24. State nothing that is known only from disassembling UGREEN's apps.
- Never contact the NAS, a Raspberry Pi or the home network. Never load kernel modules on the development PC. Everything
  that needs a kernel target, root or mounts runs in a VM.
- Descriptive variable names everywhere, no abbreviations such as `vol`, `cfg`, `ctx`, `res`.
- `#![deny(warnings)]` in CI through `RUSTFLAGS=-Dwarnings`; clippy lints `wildcard_enum_match_arm`, `unwrap_used`,
  `expect_used`, `panic` and `let_underscore_must_use` are denied outside tests. `unsafe` only in `src/sys.rs`.
- Lock and work run to the end together: every state-changing operation runs in its own spawned task that owns the
  volume's lock. A cancelled request never cancels the work. A second call for a busy volume returns `ABORTED`.
- A record reaches the disk (write, fsync, rename, fsync of the directory) before the step it announces.
- The node plugin never formats. The agent never writes 0 to a namespace's `enable`.
- The driver never gives a volume with unwritten data up by itself, whatever has failed and however long it takes. Only a
  person does that, with `node abandon` and a confirmation. Error messages name the command.
- Work on branch `v1`. Commit after every task step that leaves the tests green. Commit messages end with
  `Co-Authored-By: <the model that wrote the commit> <noreply@anthropic.com>`.
- VM tests are run with `scripts/vm-test <name>`, never with `nix build` or `nix flake check`, and without changing system settings.
- No command searches the whole file system. A single VM test finishes in a few minutes; long suites are split so that
  they can run side by side.

**Deviation from the design's order of work:** step 1 of the design (the test on the real NAS) needs the owner, who
asked us to continue meanwhile. We prepare the script (task 3) and go on. If it fails later, only
`src/agent/nvmet.rs`, `src/node/nvme.rs` and the connection data in the agent's interface have to be replaced.
**Nothing is released and no real data is stored before that test has passed.**

## Review Focus

1. A record that is damaged, empty or has a newer format version: that volume is reported as an error and stays
   untouched; the others keep working; the agent never treats it as "does not exist". (Task 4, task 6)
2. The same volume name requested twice at once, or again with another size: one volume; `ABORTED` for the second call,
   `ALREADY_EXISTS` for another size. (Task 6)
3. Node names with dots, up to 253 characters, and storage addresses in IPv6: names stay valid NQNs, connect strings
   and firewall rules work. (Task 1, task 7, task 10)
4. Mount paths with spaces or other escaped characters in `/proc/self/mountinfo`, and a kubelet directory that is not
   `/var/lib/kubelet`. (Task 10)
5. The NAS clock jumps or starts in the past: nothing orders events by time; only generations do. (Task 6)

## File map

```
Cargo.toml  rust-toolchain.toml  deny.toml  build.rs  flake.nix  flake.lock
proto/csi.proto (CSI v1.13.0)   proto/agent.proto
src/main.rs  src/lib.rs   command line, wiring
src/names.rs              identities and names, pure
src/sys.rs                the only unsafe code: mount_setattr, ioctl wrappers
src/nft.rs                applies and reads back one nftables table, shared by agent and node
src/process.rs            runs a child process with a time limit; never kills mkfs, e2fsck, resize2fs
src/agent/record.rs       VolumeRecord, VolumeState, atomic load and store
src/agent/files.rs        volume directory, marker, create, format, grow, reserve, delete
src/agent/target.rs       trait Target, trait Fencer, in-memory fake for tests
src/agent/nvmet.rs        Target for the kernel's configfs
src/agent/fence.rs        Fencer that runs one worker process per volume
src/agent/volumes.rs      the state machine: create, delete, expand, attach, detach, list, startup
src/agent/preflight.rs    start checks
src/agent/setup.rs        `agent init`: certificates, configuration, Kubernetes Secret
src/agent/server.rs       gRPC over mTLS, admin socket, periodic check
src/agent/admin.rs        `agent status|volumes|detach|delete`
src/controller/{mod,service,agent_client}.rs
src/node/check.rs         the decision table, pure
src/node/nvme.rs          connect, discover, tune, delete connections
src/node/mounts.rs        mountinfo, private clone, unmount
src/node/filesystem.rs    e2fsck, resize2fs, fsGroup, syncfs
src/node/stage_record.rs  generation of the staged disk, per node boot
src/node/service.rs       CSI node calls
src/identity.rs           CSI identity service for controller and node
nix/package.nix  nix/image.nix  nix/csi-sanity.nix  nix/tests/*.nix
deploy/compose/compose.yaml  deploy/helm/ugreen-csi/  scripts/nas-check.sh
.github/workflows/ci.yml  .github/workflows/release.yml
spikes/recovery-chain/    throwaway, removed after task 14 passes
```

---

**What can run side by side** (each in its own worktree under `.worktrees/`): 1 and 2; after 1: 3, 4, 5, 7, 9 and 10; 6 after 4
and 5; 8 after 6 and 7; 11 after 10; 12 after 8, 9 and 11; 13 after 8, 9 and 11; 14 after 12 and 13; then 15 and 16.

## Stage A: foundation and gates

### Task 1: Project skeleton, names, interface

**Files:** Create `Cargo.toml`, `rust-toolchain.toml` (1.99.1 with clippy, rustfmt, musl targets for x86_64 and
aarch64), `deny.toml`, `build.rs` (protox + tonic-prost-build), `proto/csi.proto` (v1.13.0, unchanged),
`proto/agent.proto`, `src/{main,lib,names,process}.rs`, `flake.nix`, `nix/package.nix`, `nix/vm/common.nix`,
`nix/tests/machines.nix`, `.github/workflows/ci.yml`. Test: unit tests in `src/names.rs`, `src/process.rs`.

**Interfaces, produces:**

```rust
// names.rs
pub const DRIVER_NAME: &str = "ugreen-csi.huenix.de";
pub const NQN_PREFIX: &str = "nqn.2026-12.de.huenix.ugreen-csi";
pub struct InstanceId(pub Uuid);   pub struct VolumeId(pub Uuid);   // Display, FromStr, serde, Ord
pub struct Generation(pub u64);    // starts at 1; next() -> Generation
pub fn volume_id(instance: InstanceId, csi_name: &str) -> VolumeId;          // UUIDv5(instance, "volume:" + name)
pub struct ExportName { pub instance: InstanceId, pub volume: VolumeId, pub generation: Generation, pub nonce: u64 }
// Display/FromStr: "<prefix>:<instance>:<volume>:<generation>:<nonce as 16 hex digits>"
pub fn placeholder_nqn(instance: InstanceId) -> String;                      // "<prefix>:<instance>:placeholder"
pub struct HostIdentity { pub nqn: String, pub id: Uuid }
pub fn host_identity(instance: InstanceId, node_name: &str) -> HostIdentity; // UUIDv5(instance, "node:" + name);
                                                                             // nqn "nqn.2014-08.org.nvmexpress:uuid:<id>"
// process.rs
pub enum Limit { None, Within(Duration) }
pub async fn run(program: &str, arguments: &[&OsStr], limit: Limit) -> Result<Output, ProcessError>;
// ProcessError::{Start, TimedOut { process_id }, ...}; after TimedOut the child keeps running and is reaped later
```

`proto/agent.proto`, package `ugreencsi.agent.v1`:

- `service Agent`: `GetInfo`, `CreateVolume(name, size_bytes, claim_namespace, claim_name) -> Volume`,
  `DeleteVolume(volume_id)`, `ExpandVolume(volume_id, size_bytes) -> Volume`, `ListVolumes() -> repeated Volume`,
  `Attach(volume_id, node_name) -> Attachment`, `Detach(volume_id, node_name)`; an empty `node_name` in `Detach` means
  "from whichever node holds it".
- `service AgentAdmin` (unix socket only): `GetStatus`, `ListVolumes`, `DetachVolume(volume_id)`, `DeleteVolume(volume_id)`.
- `Volume { volume_id, name, size_bytes, claim_namespace, claim_name, created_at, state, attached_node,
  reported_node, interrupted_node, error }`. `reported_node` is what CSI `ListVolumes` publishes: empty until `Attach`
  was answered three times.
- `Attachment { generation, oneof transport { NvmeTcp { address, port, subsystem_nqn, volume_uuid, host_nqn, host_id } } }`.

- [ ] Write tests: `export_name_round_trips`, `export_name_rejects_foreign_prefix`, `export_name_fits_223_bytes`,
  `same_name_same_volume_id`, `other_instance_other_volume_id`, `host_identity_is_stable_and_valid_for_253_character_node_name`,
  `run_returns_output`, `run_times_out_without_killing_the_child`. Run `cargo test`: they fail to compile.
- [ ] Implement until `cargo test` passes, then `cargo clippy --all-targets`, `cargo fmt --check`, `cargo deny check`.
- [ ] `flake.nix`: inputs `nixpkgs` (nixos-unstable, revision `23bf3288d87fd6d46b0f2ef6e7050b770839f5d6`) and
  `nixpkgs-nas-kernel` (revision `ae8adccbf558001671fa0c53aa4d7f1d1316cc93`, provides `linux_6_18` = 6.18.15).
  Outputs: `packages.{x86_64,aarch64}-linux.default` (static musl; `image` follows in task 13), `devShells`, and
  `checks.x86_64-linux.<name>` for every file `nix/tests/<name>.nix`, found by reading the directory, so that later tasks
  never edit `flake.nix` to add a test.
  `nix build path:.#default` prints a static binary (`file` says "statically linked").
- [ ] `nix/vm/common.nix` provides the machines that all VM tests share: `nas` (kernel 6.18.15, a second disk with ext4 on
  `/volume1`, fixed address) and `client` (current kernel, `nvme_tcp`, `nvme-cli`, fixed address). Check `machines` boots both
  and asserts kernel versions, the ext4 mount, loadable `nvmet_tcp` and a ping.
- [ ] `scripts/vm-test <name>...`: builds `checks.x86_64-linux.<name>.driver` and runs it as the current user in a fresh temporary
  directory, because Nix's build users may not open `/dev/kvm` on every machine (they may not on the development PC). Exit code and
  log file per test; several names run side by side.
- [ ] CI: job `rust` (fmt, clippy, test, deny) on every push; job `vm-tests`, a matrix over `checks`, with KVM enabled on
  `ubuntu-latest` as other projects do it (udev rule for `/dev/kvm`). Commit, push the branch, CI job `rust` is green.

### Task 2: Gate: does the recovery chain work?

**Files:** Create `spikes/recovery-chain/` with its own `flake.nix`, a stand-in CSI driver (Rust or Python), a NixOS test
and `RESULT.md`. Throwaway code: no unit tests.

The stand-in uses a device-mapper disk per attachment in place of NVMe. "NAS restart" means: switch the old disk to the
`error` target, make `ListVolumes` report the volume as not attached, give the next `ControllerPublish` a new generation.
Everything else follows the design: `requiresRepublish`, the check table, private mount clones, dead mount stays until
the new one is placed.

- [ ] One VM with k3s 1.37.3 (`k3s_1_37`), PostgreSQL 18 as a StatefulSet with a `ReadWriteOncePod` claim, the liveness probe
  `cat "$PGDATA/PG_VERSION"`, and the real sidecars csi-provisioner v6.4.1, csi-attacher v4.13.1, csi-node-driver-registrar
  v2.18.1. All images are loaded offline through Nix.
- [ ] Assert, each as its own subtest: after the "NAS restart" the database answers again **without anybody deleting the pod**, with
  every row that was committed before, once with a writing and once with an idle database; the container never
  sees an empty data directory (no second `initdb` in its log); the same after deleting the pod by hand on the same node.
- [ ] `RESULT.md`: pass or fail per assertion, measured times, and every place where the design's text was wrong or incomplete.
  Commit. **If an assertion fails for a reason that a better node plugin cannot fix, stop and report; the design has to change.**

### Task 3: The NAS check script

**Files:** Create `scripts/nas-check.sh`, `docs/nas-check.md`, `nix/tests/nas-check.nix`.

The owner runs it on the NAS over SSH. Modes: `read-only` (default; changes nothing), `export` (needs `--yes`, creates one
1 GiB file in a new directory, loads `nvmet`, exports the file from a privileged container on port 4420 behind a firewall
table for one client address, prints the `nvme connect` line for a second Linux machine, waits for Enter, cleans up),
`after-reboot` (compares with what `export --keep` left behind) and `cleanup`. It touches only objects with the prefix
`nqn.2026-12.de.huenix.ugreen-csi:nas-check` and its own directory and table.

- [ ] Read-only checks, each prints `PASS`, `FAIL` or `WARN` with a reason: architecture, kernel version, modules `nvmet` and
  `nvmet_tcp`, configfs mounted, existing nvmet configuration (must be empty), file system type and `nobarrier` of the chosen
  volume, free space, Docker version and security options, nftables available, UGOS version, port 4420 free.
- [ ] VM test `nas-check`: a NixOS VM with Docker and kernel 6.18.15 plus a client VM. `read-only` leaves configfs, loaded
  modules, nftables and the disk unchanged (compare before and after); `export` works with a real client; an address that is not
  allowed cannot connect; `cleanup` leaves nothing behind; a foreign subsystem that existed before is untouched; `shellcheck` is clean.
- [ ] Write `docs/nas-check.md`: what each mode changes, how to undo it, what to send back. Commit.

---

## Stage B: the agent

### Task 4: Records and files

**Files:** Create `src/agent/record.rs`, `src/agent/files.rs`. Test: unit tests in both, using a temporary directory.

**Interfaces, produces:**

```rust
pub struct Attachment { pub node: String, pub generation: Generation, pub nonce: u64, pub boot_id: Uuid }
pub enum VolumeState { Detached, Attaching(Attachment), Attached { attachment: Attachment, answers: u8 },
                       Detaching(Attachment), Deleting }
pub enum AgentDetachReason { NasRestart, IncompleteExport }
pub struct Interrupted { pub node: String, pub reason: AgentDetachReason }
pub struct VolumeRecord { pub format_version: u32 /* 1 */, pub id: VolumeId, pub csi_name: String,
    pub claim: Option<ClaimReference>, pub size_bytes: u64, pub growing_to: Option<u64>, pub created_at: String,
    pub last_generation: Generation, pub state: VolumeState, pub interrupted: Option<Interrupted> }

pub struct VolumeFiles { /* root directory */ }
impl VolumeFiles {
    pub fn open(root: &Path) -> Result<(Self, InstanceId), FilesError>;   // FilesError::MarkerMissing
    pub fn initialise(root: &Path) -> Result<InstanceId, FilesError>;     // only for `agent init`; refuses an existing marker
    pub fn load_all(&self) -> Result<Vec<(VolumeId, Result<VolumeRecord, RecordError>)>, FilesError>;
    pub fn store(&self, record: &VolumeRecord) -> Result<(), FilesError>;
    pub fn create(&self, record: &VolumeRecord) -> Result<(), FilesError>;          // temporary directory, reserve, mkfs, rename
    pub fn verify(&self, record: &VolumeRecord) -> Result<PathBuf, FilesError>;     // regular file, recorded size, no symlink
    pub fn grow(&self, record: &mut VolumeRecord, new_size: u64) -> Result<(), FilesError>;
    pub fn finish_or_undo_growth(&self, record: &mut VolumeRecord) -> Result<(), FilesError>;
    pub fn restore_reservation(&self, id: VolumeId) -> Result<(), FilesError>;
    pub fn delete(&self, id: VolumeId) -> Result<(), FilesError>;
    pub fn free_after_margin(&self) -> Result<u64, FilesError>;           // free - max(5 % of the file system, 50 GiB)
    pub fn remove_unfinished(&self) -> Result<(), FilesError>;            // temporary directories only
}
```

Layout: `<root>/marker.json`, `<root>/agent.toml`, `<root>/tls/`, `<root>/volumes/<volume id>/{data.img,volume.json}`, temporary
directories `<root>/volumes/.creating-<volume id>`. Sizes are rounded up to whole MiB, at least 16 MiB. `mkfs.ext4 -F -b 4096
-E nodiscard,lazy_itable_init=0,lazy_journal_init=0 -U <volume id>`. The margin is a field of `VolumeFiles` so that tests can lower it.

- [ ] Tests for records: `state_round_trips_for_every_variant`, `damaged_record_is_an_error_not_absent`,
  `newer_format_version_is_refused`, `store_survives_leftover_temporary_file`.
- [ ] Tests for files: `created_volume_is_ext4_with_4096_byte_blocks` (16 MiB, 100 MiB, 1 GiB; read with `dumpe2fs`),
  `created_volume_keeps_full_reservation` (allocated blocks at least the size), `interrupted_creation_leaves_no_volume`,
  `create_refuses_when_margin_would_be_violated`, `verify_refuses_missing_short_and_symlinked_file`,
  `growth_without_space_restores_old_size_and_blocks`, `interrupted_growth_is_finished_or_undone`, `open_without_marker_fails`,
  `initialise_refuses_existing_marker`, `delete_removes_only_the_volume_directory`.
- [ ] Implement, run `cargo test agent::`, commit.

### Task 5: The kernel target and the fence

**Files:** Create `src/agent/target.rs`, `src/agent/nvmet.rs`, `src/agent/fence.rs`, `src/bin/target-tool.rs` (needs feature
`test-support`; lets a VM test call `Target` and `Fencer` from the command line), `nix/tests/nvmet.nix`, `nix/tests/nvmet-hang.nix`.
Modify `src/main.rs`: hidden command `agent fence-worker`.

**Interfaces, produces:**

```rust
pub struct ExportSpec { pub name: ExportName, pub backing_file: PathBuf, pub host: HostIdentity }
pub enum ExportStatus { Complete, Incomplete, Missing }
pub struct ListedExport { pub name: ExportName, pub status: ExportStatus }
pub trait Target: Send + Sync + 'static {
    fn open_port(&self) -> Result<(), TargetError>;                    // port 1, placeholder linked; repeatable
    fn port_is_open(&self) -> Result<bool, TargetError>;
    fn export(&self, spec: &ExportSpec) -> Result<(), TargetError>;    // reads `enable` back; link to the port last
    fn status(&self, spec: &ExportSpec) -> Result<ExportStatus, TargetError>;  // Complete only if every attribute matches
    fn list(&self) -> Result<Vec<ListedExport>, TargetError>;          // driver prefix, also other instance IDs
    fn withdraw(&self, name: &ExportName, backing_file: &Path) -> Result<(), TargetError>;  // design steps 2 to 6, blocking
    fn announce_new_size(&self, name: &ExportName) -> Result<(), TargetError>;
}
pub enum FenceOutcome { Fenced, StillRunning }
pub trait Fencer: Send + Sync + 'static {
    fn fence(&self, name: &ExportName, backing_file: &Path, wait: Duration) -> impl Future<Output = Result<FenceOutcome, FenceError>> + Send;
}
pub struct NvmetTarget { /* configfs root, address, port */ }
pub struct WorkerFencer;   // starts `ugreen-csi agent fence-worker --name <nqn> --file <path>`; one per volume; a retry waits for it
pub struct FakeTarget;     // cfg(test) or feature "test-support": in memory, can fail or stop at any call, `reboot()`
```

`withdraw` must be repeatable from any half-finished state: every step treats "already gone" as done. It never lists
`namespaces/` and never writes `enable`. `list` uses `readdir` on `subsystems/` only.

- [ ] VM test `nvmet` (NAS VM with 6.18.15 and an ext4 disk, client VM): export and connect with `nvme-cli`; wrong host is refused; writes of a
  connected client stop at `withdraw`, and the file does not change afterwards (checksum twice, 5 s apart); `withdraw` twice is fine; a
  second volume writes without errors during 100 export/withdraw cycles; new size reaches the client; missing backing file fails and creates nothing.
- [ ] VM test `nvmet-hang`: backing file on a `dm-delay` or suspended device-mapper disk; `fence` returns `StillRunning` after the wait; meanwhile another
  volume can be exported, withdrawn and reconnected within 5 s; after the disk resumes, the retry returns `Fenced`; only one worker process existed.
- [ ] Implement, run `scripts/vm-test nvmet nvmet-hang`, commit.

### Task 6: The state machine

**Files:** Create `src/agent/volumes.rs`. Test: unit tests with real files in a temporary directory, `FakeTarget` and a fake fencer.

**Interfaces, consumes:** tasks 4 and 5. **Produces:**

```rust
pub struct Volumes<T: Target, F: Fencer> { /* files, target, fencer, instance, boot_id, per-volume locks, step hook */ }
impl<T: Target, F: Fencer> Volumes<T, F> {
    pub async fn start(settings: VolumesSettings<T, F>) -> Result<Arc<Self>, AgentError>;  // applies the start rules before it returns
    pub async fn create(self: &Arc<Self>, request: CreateRequest) -> Result<VolumeView, AgentError>;
    pub async fn delete(self: &Arc<Self>, id: VolumeId) -> Result<(), AgentError>;
    pub async fn expand(self: &Arc<Self>, id: VolumeId, size_bytes: u64) -> Result<VolumeView, AgentError>;
    pub async fn attach(self: &Arc<Self>, id: VolumeId, node: &str) -> Result<AttachmentView, AgentError>;
    pub async fn detach(self: &Arc<Self>, id: VolumeId, node: Option<&str>) -> Result<(), AgentError>;
    pub async fn list(&self) -> Result<Vec<VolumeView>, AgentError>;      // a damaged record appears as an entry with `error` set
}
pub enum AgentError { NotFound, AlreadyExists, AttachedElsewhere { node: String }, InUse { node: String }, Busy, NoSpace { available: u64 },
    NotFenced, BackingFile(String), DamagedRecord(String), ForeignInstance(InstanceId), Internal(String) }
```

Rules beyond the design's text: `start` stores the new states and starts the fences, but does not wait for a fence that hangs; that
volume stays `detaching` and the others are served. One damaged record makes that volume return `DamagedRecord` and appear in `list` with its ID (the directory's
name), `error` set and no node, so that all others keep recovering. CSI `ListVolumes` lists it without a node: the list stays complete, and
Kubernetes' attempts to attach it get the clear error. `error` is set for unreadable records only, not for "not fenced". The answer counter goes
up after the reply value is built; three answers make `reported_node` visible. `interrupted` is set only by the agent itself and cleared by
`detach`. `delete` refuses while `interrupted` is set, whoever asks. Every `attach` that creates a new generation first finishes or undoes an
interrupted growth and calls `restore_reservation`; if that lacks space, it logs a warning and attaches anyway.

- [ ] Tests, names as assertions: `attach_twice_returns_the_same_generation`, `attach_elsewhere_is_refused`,
  `detach_from_a_node_that_does_not_hold_it_changes_nothing`, `failed_export_is_fenced_before_the_next_generation`,
  `reboot_turns_every_attachment_into_detached_with_a_note`, `reattach_after_reboot_gets_a_higher_generation_and_new_nonce`,
  `node_is_reported_only_after_three_answers_also_across_restart`, `incomplete_export_at_start_is_fenced_and_detached`,
  `complete_export_at_start_is_adopted_untouched`, `own_export_without_record_is_withdrawn`, `foreign_instance_stops_the_start`,
  `not_fenced_volume_cannot_be_attached_until_the_worker_returns_or_the_nas_reboots`, `delete_refuses_interrupted_volume`,
  `same_create_twice_is_one_volume`, `create_with_other_size_already_exists`, `parallel_calls_get_busy`, `start_does_not_wait_for_a_hanging_fence`,
  `cancelled_call_still_finishes`, `clock_in_the_past_changes_nothing`, `damaged_record_blocks_only_its_volume`.
- [ ] The interruption test `every_operation_recovers_from_a_stop_at_every_step`: a step hook is called before and after each record write and each
  target call. For create, attach, detach, expand and delete, for every step number, with and without a reboot of `FakeTarget`: stop there, start a new
  `Volumes` on the same directory, check the invariants (no file exported twice; no export without a matching record; record and file agree), then
  repeat the operation and expect success.
- [ ] Implement, `cargo test agent::volumes`, commit.

### Task 7: Firewall and start checks

**Files:** Create `src/nft.rs`, `src/agent/settings.rs` (`AgentSettings`, format in task 8), `src/agent/preflight.rs`,
`nix/tests/firewall.nix`.

**Interfaces, produces:**

```rust
pub struct TableSpec { pub name: &'static str, pub rules: String }
pub async fn apply(table: &TableSpec) -> Result<(), NftError>;      // one transaction: delete and re-create our table only
pub async fn check(table: &TableSpec) -> Result<(), NftError>;      // dry run: would the kernel take the table? Changes nothing
pub async fn is_applied(table: &TableSpec) -> Result<bool, NftError>;  // compares the complete listing of the table
pub fn agent_table(storage: IpAddr, nvme_port: u16, agent_port: u16, clients: &[IpNet]) -> TableSpec;   // table inet ugreen_csi_agent
pub fn node_table(storage: IpAddr, nvme_port: u16) -> TableSpec;    // table inet ugreen_csi_node: forward hook, drop
pub struct Finding { pub name: &'static str, pub level: Level, pub message: String }   // Level::{Pass, Warn, Fail}
pub async fn check_nas(settings: &AgentSettings) -> Vec<Finding>;
```

- [ ] Unit tests: rules text for IPv4 and IPv6 clients and storage addresses; empty client list is an error.
- [ ] VM test `firewall`: allowed client reaches both ports, another address reaches neither; a foreign table stays untouched; after `nft flush ruleset`
  `is_applied` is false and `apply` repairs it; on a node VM, traffic forwarded from a network namespace to port 4420 is dropped while the host itself connects.
- [ ] `check_nas` covers: x86-64, kernel at least 6.18, `nvmet` and `nvmet_tcp` loadable, configfs is really configfs (mounts it if missing), volume is ext4, not
  `nobarrier`, not on overlay, storage address present, firewall. Each failure names the remedy. Implement, commit.

### Task 8: The running agent

**Files:** Create `src/agent/{setup,server,admin}.rs`; modify `src/main.rs`, `src/agent/mod.rs`. `src/agent/settings.rs` exists since task 7. Test: unit tests plus `nix/tests/agent.nix`.

**Interfaces, produces:** `agent.toml` with `storage_address`, `nvme_port = 4420`, `agent_port = 7420`, `allowed_clients = []` (addresses or networks), `firewall = "managed"
| "external"`. Commands: `agent init --directory D --storage-address A --client N...`, `agent run --directory D`, `agent status|volumes|detach <id>|delete <id> [--confirm <id>]`,
hidden `agent fence-worker` (from task 5). Admin socket `/run/ugreen-csi/agent.sock`, mode 0600. `init` writes `tls/{ca,agent,controller}.{crt,key}` (mode 0600, 10 years) and
`kubernetes-secret.yaml` with `ca.crt`, `tls.crt`, `tls.key`, `address`.

Start order in `run`: marker (missing: exit code 3 after 30 s), start checks, `Volumes::start`, firewall applied and read back, `open_port`, then serve. A task checks firewall and
port every 30 s; while the firewall is not in place, `Attach` returns `UNAVAILABLE`. The server accepts only the exact controller certificate that `init` created (byte comparison of the
leaf). SIGTERM ends the process and changes nothing in the kernel.

- [ ] Unit tests: settings parse and refuse unknown keys; error mapping (`AttachedElsewhere`, `InUse` -> `FAILED_PRECONDITION`; `Busy` -> `ABORTED`; `NoSpace` -> `RESOURCE_EXHAUSTED`; `NotFenced` ->
  `DEADLINE_EXCEEDED`; `AlreadyExists` -> `ALREADY_EXISTS`; `NotFound` -> `NOT_FOUND`; the rest `INTERNAL`).
- [ ] VM test `agent`: init, run, create, attach, connect, write; restart the agent during the write (no I/O error, same connection); kill -9 likewise; another certificate of the same CA, no
  certificate and plain text are refused; a crash of the NAS VM (`crash()` and start) leaves the volume `detached` with the note, the old connection is refused, and every flushed write is
  there; `agent delete` refuses the interrupted volume and works after `agent detach`; without the marker nothing is exported and the port is closed.
- [ ] Implement, commit.

---

## Stage C: controller and node plugin

### Task 9: Controller

**Files:** Create `src/identity.rs`, `src/controller/*.rs`. Test: unit tests against an in-process fake agent service.

Capabilities exactly as in the design. Publish context keys: `generation`, `transport` (`nvme-tcp`), `address`, `port`, `subsystemNqn`, `volumeUuid`, `hostNqn`, `hostId`. Claim names
come from `csi.storage.k8s.io/pvc/name` and `.../namespace` and may be missing. `node_id` is the Kubernetes node name. The agent client reconnects by itself; calls have a limit
of 110 s.

- [ ] Tests: `raw_block_and_unknown_fs_are_refused_clearly`, `multi_node_modes_are_refused`, `list_volumes_fails_when_the_agent_is_unreachable_or_loading`, `list_volumes_keeps_a_damaged_volume_without_a_node`,
  `list_volumes_pages_with_tokens`, `unpublish_of_unknown_volume_succeeds`, `publish_context_has_every_key`, `create_without_claim_metadata_works`, `probe_does_not_depend_on_the_nas`,
  `unknown_storage_class_parameter_is_refused`.
- [ ] Implement, commit.

### Task 10: Node building blocks

**Files:** Create `src/sys.rs`, `src/node/{check,nvme,mounts,filesystem,stage_record}.rs`, `nix/tests/node-blocks.nix`.

**Interfaces, produces:**

```rust
// check.rs, pure
pub enum StagedDisk { NotMounted, Mounted { generation: Option<Generation>, alive: bool } }
pub enum StageAction { Keep, RejectLateCall, ConnectAndMount, WaitForNewAttachment }
pub fn decide(found: &StagedDisk, call: Generation) -> StageAction;
// nvme.rs; roots are fields so that tests can use a copied /sys tree
pub struct NvmeHost { pub sys_root: PathBuf, pub fabrics_device: PathBuf }
pub struct Connection { pub controller: String, pub export: ExportName, pub state: ControllerState }
pub struct Disk { pub name: String, pub device: DeviceNumber, pub export: ExportName }
//   connections_of(VolumeId) -> Vec<Connection>;  connect(&ConnectRequest) (one at a time per node);
//   find_disk(&ExportName, VolumeId, wait) -> Disk;  tune(&Disk);  delete_and_wait(&Connection, wait);  rescan(&Connection)
// mounts.rs
//   top_mount(path) -> Option<MountEntry { device, options, propagation }>;  mount_ext4(...);
//   place_private_clone(staging, target, read_only) -> places on top, propagation private;  unmount_all(path, limit)
// filesystem.rs
//   check(disk) -> Checked | NoFileSystem | Damaged(String);  grow_if_smaller(...);  apply_group(root, group);  sync(path, limit)
// stage_record.rs: per volume { generation, node_boot_id } under <plugin directory>/volumes/, written before mounting
```

A disk is alive if its block device still exists in `/sys` and its controller is `live`, `resetting` or `connecting`. The generation of a mounted disk comes from the connection, or from
the stage record if the disk is gone.

- [ ] Table test for `decide` with every combination of `NotMounted`, generation older/equal/newer/unknown and alive/dead. Tests with recorded `/sys` trees: multipath on and off, a dying controller, two
  volumes, a foreign NVMe disk; mountinfo with `\040`, stacked mounts, IPv6 connect string in one line.
- [ ] VM test `node-blocks`: connect, find, tune (`io_timeout` 600000, `discard_max_bytes` 0, both still set after a reconnect); second connect with the same name is recognised; private clone: after a repair, unmounting one
  target leaves staging and the other target intact; stacked unmount; `check` never writes to a disk without a file system or to an unreadable one (checksum before and after), and reports a damaged one without formatting or mounting it; `apply_group`
  interrupted halfway is completed by the next run.
- [ ] Implement, commit.

### Task 11: The node plugin

**Files:** Create `src/node/{service,mod}.rs`; modify `src/main.rs`.

Implements the design's sections "On the node: one check for every call", "Formatting" (never), "unstage", "Growing", and `node abandon <volume id>`. At start: `/dev/nvme-fabrics` exists, multipath is on, kernel at least 6.10, the kubelet
directory is a shared mount, the node firewall table is applied (checked again every 30 s). A failed check makes `Probe` report not ready with the reason. `NodeGetInfo`: `max_volumes_per_node` 64. A second target path is
refused with `FAILED_PRECONDITION` for `SINGLE_NODE_SINGLE_WRITER`.

- [ ] Unit tests with fakes for the order of steps: group before the pod mount; pod mount last; a failed step leaves the dead mount; unstage skips a missing disk, stops on a busy one; expand never reports success without the new size.
- [ ] Implement, commit. The behaviour is proven in task 12.

### Task 12: csi-sanity and the two-machine failure tests

**Files:** Create `nix/csi-sanity.nix` (csi-test v5.6.0), `nix/tests/{sanity,failures-fence,failures-restart,failures-files}.nix`, `nix/tests/csi_client.py` (a small gRPC client for the test driver).

- [ ] `sanity`: agent, controller and node in one VM connected over its own address; csi-sanity passes; skipped tests are listed and only concern undeclared capabilities.
- [ ] `failures-fence` (NAS, two nodes): every fence case of test level 3 in the design, including detach during full-speed writes 20 times with a comparison on the second node, A to B to A, a paused node (`SIGSTOP` of the VM) that
  wakes up after the move, the late call, detach for the wrong node, and the hanging disk.
- [ ] `failures-restart`: crash and clean reboot of the NAS with a mounted volume; repair through repeated `NodePublishVolume`; plugin killed at each step of the repair (environment variable `UGREEN_CSI_TEST_STOP_AT`, compiled only with
  feature `test-support`); at no moment is the target path without a mount; two targets; replacement on the same node; unstage before the repair.
- [ ] `failures-files`: growth in use and without space, 16 MiB, 100 MiB and 200 GiB volumes (sparse test disk), missing, short and unreadable file. ext4 that has stopped after an error (`trigger_fs_error`) on a node with Linux 6.12: unstage must
  not report success, and `node abandon` releases the volume. `nix/tests/node.nix` covers the same on the current kernel.
- [ ] Fix what the tests find, in the task's own commit per defect. Commit.

---

## Stage D: delivery

### Task 13: Image, Compose file, Helm chart

**Files:** Create `nix/image.nix`, `deploy/compose/compose.yaml`, `deploy/helm/ugreen-csi/**`, `nix/tests/helm.nix`.

Image `ghcr.io/christianhuening/ugreen-csi`: static binary, e2fsprogs, nftables, kmod. Chart values: `storage.address`, `storage.nvmePort`, `agent.port`, `agent.secretName`, `storageClass.{create,name,isDefault,reclaimPolicy=Retain}`,
`kubeletDirectory`, resources, tolerations. Sidecar settings as in the design: leader election, `--timeout=120s`, `--extra-create-metadata`, attacher reconcile interval 1 minute, `--default-fstype=ext4`; livenessprobe v2.20.1, csi-resizer v2.3.1. `CSIDriver` as in the design.
RBAC only for the sidecars; our own containers get no service account token. Node pods tolerate all taints and have priority class `system-node-critical`. The node container sets `UGREEN_CSI_STATE_DIRECTORY` to the directory that it gets as
`--state-directory`, so that `ugreen-csi node abandon <volume>` works there as documented. Its grace period leaves time for a check of a file system that is already running.

- [ ] `helm lint` and `helm template` with default, IPv6 and non-default kubelet directory pass; the rendered manifests are validated against Kubernetes 1.37 schemas offline; a missing `storage.address` fails with a clear message.
- [ ] The Compose file starts in the VM of task 3 with Docker and passes `agent status`. Commit.

### Task 14: Kubernetes in virtual machines

**Files:** Create `nix/tests/kubernetes-{basic,restart,pods,storage-suite}.nix`, `nix/tests/kubernetes-common.nix`, `deploy/examples/postgres.yaml`.

NAS VM (6.18.15, agent in Docker with the Compose file) and two k3s 1.37.3 nodes with the chart. Each file is its own check so that they run side by side.

- [ ] `basic`: claim, pod, data survives a move to the other node, online growth, `Retain` and the owner's commands, `fsGroup`, an ordinary pod cannot reach port 4420.
- [ ] `restart`: all restart cases of test level 4 with `deploy/examples/postgres.yaml`, crash and clean reboot, writing and idle, a lost first answer to `Attach`; every committed row is there; report the time from "NAS answers" to "database answers".
- [ ] `pods`: forced deletion while the NAS is away, deleted before the repair and started on the other node, two pods on one node, kubelet restarts before, during and after, a dead node with the `out-of-service` taint, a dead node that comes back.
- [ ] `storage-suite`: the Kubernetes external storage tests of v1.37.3 with a driver description, without disruptive tests; skipped groups are listed with the reason.
- [ ] Remove `spikes/recovery-chain`. Commit.

### Task 15: Documentation and release workflow

**Files:** Create `README.md`, `docs/{installation,operations,security,development}.md`, `.github/workflows/release.yml`, `SECURITY.md`, `.github/ISSUE_TEMPLATE/bug.yml`.

- [ ] README: what it is, **"Unofficial. Not affiliated with UGREEN."**, status "not yet tested on a real NAS; do not store data you cannot lose", requirements, short installation, when NFS is the better choice. `operations.md`: NAS restart, dead node, "not fenced",
  forgotten volumes, reuse in a new cluster, updates, `node abandon`, every error message with its remedy. `security.md`: the three barriers and their limits. All risks of the design's "Risks that stay" appear in plain words. No power-cut test was made: say so.
- [ ] `release.yml`: only on tags `v*`; native amd64 and arm64 builds, one multi-architecture image, chart as OCI artifact, checksums. Dry run through `workflow_dispatch` builds without publishing. No tag is created before the NAS test.
- [ ] Follow the installation guide literally in a VM. Commit.

### Task 16: Final review

- [ ] Fresh reviewers read the whole branch against the design: correctness of the state machine, fence and mounts; security (API, privileges, secrets, input handling); Kubernetes behaviour; simplicity. Every finding is checked against code or a VM test before it is fixed.
- [ ] All checks green locally and on GitHub. Update the design where the implementation taught us better, with a note. Merge `v1` into `main`, push, remove leftover worktrees.
- [ ] Report to the owner: what works, what was measured, what is unproven, and the next step (the NAS check).
