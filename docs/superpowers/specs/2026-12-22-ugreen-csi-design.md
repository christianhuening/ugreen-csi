# ugreen-csi: block volumes from a UGREEN NAS for Kubernetes

Date: 2026-12-22. Status: **approved by the owner on 2026-12-22**.

Corrected the same day, after the approval, from what the first tests and reviews showed. None of it changes an
approach or a decision by the owner. The changed places are listed in "Corrections after the approval" at the end.

Unofficial project. Not affiliated with, sponsored or endorsed by UGREEN.

## Intent

Creating a PersistentVolumeClaim in Kubernetes should be enough to get a real block volume on a UGREEN NAS: no
virtual machine with a second storage system, and nobody creating LUNs by hand. The volume can grow while it
is in use and can move to another node.

The first users are small PostgreSQL databases that run today as single containers on the NAS and move to a
cluster of four Raspberry Pi 4. That sets the priorities: **a write that the database was told is safe must be
safe**, and two nodes must never write to one volume. Speed and features come after that.

Other owners of a UGREEN NAS should be able to use the driver, so nothing in it is specific to one home.

### Goals of version 1

- Dynamic provisioning, deletion, online growth, attach and detach, for `ReadWriteOnce` and `ReadWriteOncePod`
  volumes with ext4.
- A node that loses a volume is really cut off before another node gets it.
- After a NAS restart, planned or not, volumes come back by themselves with consistent data.
- Runs on amd64 and arm64 nodes. The NAS side installs with one Compose file.

### Not in version 1

- Snapshots and clones. The NAS volumes this is built for are ext4, which cannot share blocks between files.
- `ReadWriteMany`. Use NFS for media and shared folders.
- Raw block volumes (`volumeMode: Block`), XFS, thin volumes, volume encryption, encrypted traffic.
- NAS volumes on btrfs, and the ARM models DH2300 and DH4300 Plus. Their published kernel settings leave out
  the NVMe target.
- More than one agent per NAS, more than one cluster per agent, more than one NAS per installation.
- Surviving a NAS outage. When the NAS is off, the volumes are away.

### What would make this a failure even if it works

- Data is lost or damaged without an error.
- The driver formats a disk that held data.
- It needs a UGOS administrator password in the cluster.
- A UGOS update breaks running volumes, or the NAS's other services.

## What this design rests on

Each fact carries how well it is known: **NAS** = seen on the reference NAS with read-only commands, **VM** =
tried in one or two virtual machines with Debian's 6.18.15 kernel (one run per case), **read** = read in
source code or documentation, **inferred** = our conclusion.

| Fact | Known from |
|---|---|
| The reference NAS (iDX6011 Pro) runs kernel 6.18.15, has the `nvmet_tcp` module, and its volume groups are full, so volumes have to be files on an existing ext4 volume | NAS |
| All 16 x86 models listed by UGREEN run 6.18.15 with current firmware | read |
| UGREEN's published kernel sources (6.1 and 6.12) contain an unmodified NVMe target. The source of its 6.18.15 is not published | read |
| UGREEN did change the iSCSI file backend and session limit in its published 6.12 source | read |
| The NVMe target reports a write cache honestly, and a flush reaches the file with `fsync`. What happens below the NAS's ext4 (RAID, SSD cache) is not known | read |
| If the NAS crashes and a node simply reconnects, a write that was acknowledged but not flushed can be gone, **and the next flush still reports success**. Seen for the first write to a reserved block | VM |
| Removing a node from the allowed hosts does not cut off its open connection | VM |
| Removing the namespace returns only when all running writes have finished, and does not hold up other volumes meanwhile. Writing 0 to `enable` holds up attach, detach and reconnect of **all** volumes | VM |
| A node whose subsystem was removed drops the disk at once if the port still answers. If the port is closed, it keeps retrying | VM |
| On one shared port, 100 attach and detach cycles of one volume did not disturb two others that were writing | VM |
| A new attachment with a new name and the same volume UUID works while the dead file system is still mounted, once the old connection is deleted | VM |
| Exports keep running when the agent container stops | VM |
| Kubernetes calls `NodePublishVolume` again and again for mounted volumes if the driver asks for it, with the current connection data | VM (v1.37.3) |
| The attacher re-attaches a volume by itself when `ListVolumes` says it is not attached; it compares every minute | VM (v4.13.1) |
| A running PostgreSQL pod recovers by itself after its disk has died and a new attachment exists | VM, with this driver under Kubernetes 1.37.3 (`nix/tests/kubernetes-*.nix`), and before with a stand-in (17 runs in several variants) |

**Nothing has run on a UGREEN NAS or a Raspberry Pi yet.** The section "Order of work" puts the two tests that
could sink this design before any driver code.

## Approaches

### How the NAS serves the volumes

| | How | For | Against |
|---|---|---|---|
| **A. NVMe over TCP with our own agent** (chosen) | A small container on the NAS configures the kernel's NVMe target | Unmodified by UGREEN as far as published; refuses missing files; own configuration tree that no UGOS app is known to use; growth without interruption; nodes need one kernel module and no tools | No usable login protection on this kernel (see Security); newer and less common in home clusters than iSCSI |
| **B. iSCSI with our own agent** | The same, with the kernel's iSCSI target | Better known; writes go straight to disk by default | UGREEN's published kernel source shows that it adapted this target for its own use; the target has one global configuration without owners, so any other iSCSI software on the NAS can collide with ours; a missing backing file is silently created empty and offered as a blank disk; nodes need `iscsid`. Its login protection has serious holes in stock 6.18.15 as well |
| **C. UGREEN's SAN Manager through its web interface** | The driver logs in to UGOS and creates LUNs | Least code on the NAS; UGOS manages the LUNs itself | Private interface that can change with any update; needs an administrator password in the cluster; growing disconnects the volume |

If A fails on the real NAS, B is the fallback. The agent's interface therefore contains no NVMe terms outside
one replaceable part.

### What happens when the NAS restarts

| | How | For | Against |
|---|---|---|---|
| **A. Every NAS boot ends all old connections** (chosen) | Volumes are attached under a new name after each boot and mounted afresh | Closes the silent data loss shown above; no need to tell a clean restart from a crash; the recovery path is used at every NAS update, so it stays tested | Databases restart after each NAS restart |
| B. Restore the old connections after a clean shutdown | Applications only see a pause | No restart for planned reboots | Needs a reliable sign of a clean shutdown, which nobody has shown on UGOS; one wrong guess loses data silently; needs one network port per volume |
| C. Write everything through to disk | The backing files are marked synchronous | Simple | Slower, and one kind of write still got lost in the VM test |

A database container on the NAS restarts at a NAS reboot today as well, so A is no step back. B can be added
later without changing stored data.

### Language

**Rust** for all three parts. Two reduced prototypes, one in Rust and one in Go, passed the same 52 checks of
the standard CSI test suite, and size, memory and speed do not decide it.

- For Go: most CSI drivers are written in it, and a comparable program pulls in several times less third-party
  code. On technical grounds alone the comparison leaned slightly towards Go.
- For Rust: the compiler can check that every state of a volume is handled and that errors are not ignored,
  which matters most in the agent. That holds only if warnings are errors and catch-all branches are forbidden
  for volume states; CI enforces both. The maintainer's own larger projects are in Rust. Go's main advantage,
  the Kubernetes client library, is not needed, because the driver never talks to the Kubernetes API.

The usual Go helper for formatting and mounting would not be used in either language: it can format a disk
that it failed to read (Kubernetes issue 142243).

## Architecture

```
 Kubernetes cluster                                         UGREEN NAS
+-----------------------------------------------+          +-------------------------------------+
| controller (1 pod)                            |          | ugreen-csi agent (container)        |
|   ugreen-csi controller                       |  gRPC,   |   one record per volume             |
|   + csi-provisioner, -attacher, -resizer  ----|--mTLS--->|   creates and formats volumes       |
|                                               |          |   writes the kernel's NVMe target   |
| every node (DaemonSet)                        |          |   configuration                     |
|   ugreen-csi node + registrar                 |          |  /volume1/ugreen-csi/               |
|   connects, checks, mounts                    |          |    volumes/<id>/data.img            |
|        |                                      |          |    volumes/<id>/volume.json         |
|   Linux NVMe client --------------------------|-NVMe/TCP-|--> Linux NVMe target --> data.img   |
+-----------------------------------------------+   4420   +-------------------------------------+
```

- **Agent:** the only part that touches the NAS. It owns the volume files, their records and the exports. The
  data path is entirely in the kernel, so running volumes should not notice when the agent stops, crashes or
  is updated. Only creating, attaching, detaching and growing have to wait.
- **Controller:** translates Kubernetes' requests into agent calls. It stores nothing.
- **Node plugin:** works only on its own node. It never talks to the agent and **never formats anything**.
  Everything it needs arrives with the attachment.

One Rust program with the subcommands `agent`, `controller` and `node`, in one container image for amd64 and
arm64. The image brings `mkfs.ext4`, `e2fsck`, `resize2fs` and `nft`.

### Interface between controller and agent

A versioned protobuf file, `ugreencsi.agent.v1`: `GetInfo`, `CreateVolume`, `DeleteVolume`, `ExpandVolume`,
`ListVolumes`, `Attach`, `Detach`. Every call can be repeated safely. `Attach` returns the attachment's
generation and the connection data, in a `oneof` that today has one entry: NVMe over TCP with address, port,
subsystem name and volume UUID.

### CSI functions

- Controller: create, delete, publish, unpublish, expand, list volumes with their nodes, validate
  capabilities, single-node-multi-writer.
- Node: stage, unstage, publish, unpublish, expand, volume statistics, volume mount group,
  single-node-multi-writer.
- `CSIDriver` object: `attachRequired: true`, `requiresRepublish: true`, `fsGroupPolicy: File`.

The driver applies `fsGroup` itself ("volume mount group"), because Kubernetes would otherwise repeat it at
every periodic `NodePublishVolume` call. It does so only in a call that creates a mount, never in a periodic
call that finds a healthy one. It sets group and mode as Kubernetes does, contents first and the root
directory last, so that an interrupted run is noticed.

## Volumes on the NAS

- **Identity:** the volume ID is a UUID derived from the agent's instance ID and the name in `CreateVolume`.
  Repeating a request finds the same volume. The same UUID identifies the disk on the node.
- **Files:** one directory per volume with `data.img` and `volume.json`. The parent directory lies directly
  under `/volumeN`, not in a shared folder, belongs to root and has mode 0700.
- **Creating and formatting are one step.** In a temporary directory the agent reserves the full size, runs
  `mkfs.ext4` on the file, writes the record, syncs everything, and then renames the directory. A volume that
  exists is therefore always formatted. An interrupted creation leaves only a temporary directory, which the
  agent removes. `mkfs.ext4` runs with `-b 4096`, because the target offers 4096-byte sectors and smaller
  volumes would otherwise get blocks that no node can mount, and with `nodiscard`, because most of the
  reserved space was given back in a test without it.
- **Space is reserved in full.** The agent refuses to create or grow a volume if that would leave less than 5
  percent or 50 GiB free on the NAS volume, whichever is larger.
- **A completely full NAS volume** must not stop attaching and detaching, although every change of state writes a
  new record. The agent keeps a spare file of 1 MiB and gives it up when a record would not fit otherwise.
- **Discard is switched off** on the nodes, because it would give the reserved space back. If a file lost part
  of its reservation anyway, the agent reserves it again.
- **Deleting** is refused while the volume is attached.
- **Marker file:** the agent works only if the volume directory contains its marker with the instance ID. If
  it is missing, for example because the NAS volume is not mounted yet, the agent exits and Docker starts it
  again. It exports nothing in the meantime.

### Growing

On the NAS: check the free-space margin, store `growing to N`, reserve the added space without changing the
file size, then set the new size, sync, store it, and tell the kernel. If the space cannot be reserved, the
agent cuts the file back to its old size, which frees the partial reservation, stores the old size again and
returns an error. The volume stays usable. If the agent is interrupted, it finishes the growth, or undoes it
in the same way, before the next attach. If the sync fails, writes of the node may be lost, so the agent stores
that next to the file, as after a failed `fsync` in the fence (see "Detaching: the fence"). A volume never
shrinks: a request for a smaller size changes nothing and succeeds, and the answer has the real size.

On the node: ask the kernel to rescan, **wait until the disk really has the new size**, run `resize2fs`, and
check the result. If the size does not arrive, the call returns "unavailable" and never success, because
Kubernetes would not ask again. The same holds if the volume is not mounted, for example after `node abandon` under a
running pod: kubelet takes the `NOT_FOUND` of the CSI specification for a growth that is impossible. Every new mount
also grows a file system that is smaller than its disk.

### Volumes that Kubernetes has forgotten

The Helm chart's StorageClass uses `reclaimPolicy: Retain`, so deleting a claim by mistake does not delete
data. It also means that nobody removes such a volume. The same happens when a cluster is rebuilt. The agent
therefore has commands for the owner, run inside its container and carried out by the running agent:

- `ugreen-csi agent volumes`: all volumes with size, claim name, age and attachment. The claim's namespace and
  name are stored when the volume is created.
- `ugreen-csi agent detach <volume>`: runs the full fence described below. If the cluster still uses the
  volume, Kubernetes attaches it again within about a minute.
- `ugreen-csi agent delete <volume>`: only for detached volumes, and the volume ID has to be typed again.
- `ugreen-csi agent accept-write-loss <volume>`: see "Detaching: the fence".

After a NAS restart, even the volume of a running database is `detached` for a while. So whenever the agent
itself detaches a volume, it keeps a note: "was attached to X until the NAS restart". `agent volumes` shows
it, and `agent delete` refuses such a volume until Kubernetes or the owner has detached it explicitly.

`docs/operations.md` explains how to use an existing volume again in a new cluster with a hand-written PersistentVolume.

### State of a volume

`volume.json` is replaced atomically (write, `fsync`, rename, `fsync` of the directory) **before** the agent
acts on a new state and before it reports success.

```
 detached --> attaching --> attached
     ^            |             |
     |            v             |
     +------- detaching <-------+
 detached --> deleting --> (gone)
```

`attaching`, `attached` and `detaching` carry the node, the **generation** and the NAS's **boot ID**. The
generation is a number that only goes up, once per attachment. From `attaching` the only ways out are
`attached` and `detaching`: after an error, a retry first runs the full fence and only then gets a new
generation.

**The central rule: an export belongs to exactly one volume, one node, one generation and one NAS boot.** Its
subsystem name contains the agent's instance ID, the volume ID, the generation and a random value drawn for
each attachment. An old connection can therefore never match a new export, even if a volume is deleted and
created again under the same name.

## Attaching

1. The controller calls `Attach(volume, node)`.
2. If the volume is attached to this node, with the current boot ID, the agent returns the existing data. If
   it is attached to another node, it refuses. If a detach has not finished, whichever node it was for, the
   agent first runs the fence to its end and only then goes on. If that takes more than 60 seconds, the answer
   is "not fenced", but the work goes on, and the volume can still become attached to this node later.
3. The agent checks that `data.img` is a regular file with the recorded size.
4. It stores `attaching` with a new generation, then builds the subsystem: serial, UUID, file path, enable the
   namespace and **read `enable` back**, allow exactly this node, and link to the port as the last step.
5. It stores `attached` and answers.

**The port always answers, but only behind the firewall.** All volumes share TCP port 4420. At start the agent
first applies its firewall table and reads it back. Only then does it open the port by linking a permanent
empty subsystem to it. The port then stays open even with no volume attached, and a node with an outdated
connection gets a clear refusal and drops the dead disk, instead of retrying for ever. If the table cannot be
applied, the port stays closed.

### On the node: one check for every call

Kubernetes reaches the node plugin in several ways: `NodeStageVolume`, the first `NodePublishVolume` of a pod,
the periodic one, and all of them again after a kubelet restart. It may also skip `NodeStageVolume` when it
believes the disk is still mounted. So every one of these calls starts with the same question: is the staging
path mounted, is that disk alive, and which generation does it have compared with the call?

| Found at the staging path | Action |
|---|---|
| Living disk, same generation | Leave it alone. No new connection, no file system check. Only an I/O timeout that an interrupted `node abandon` has left is set right again |
| Any disk with a **newer** generation than the call | A late call. Change nothing, return an error |
| Nothing mounted | Connect and mount as described below. The call can still carry an old generation, whose export is gone. Connecting then fails quickly with "unavailable" |
| Nothing mounted, but the disk of exactly this generation is still connected, and something else on the node has it mounted, for example a monitoring pod | Use this connection and mount the disk again, without a check |
| A disk with an **older** generation, even if it still looks alive, or a dead disk while the call has a new generation | Connect and mount as described below |
| Dead disk, no newer generation yet | Return "unavailable" and wait |

Publish calls then ask a second question: **does the pod's directory show the same living disk as the staging
path?** If not, because nothing is mounted there or something dead or older, the plugin places the mount
there. Publish reports success only when the pod's directory shows the living disk. Kubernetes does not check
this itself.

The check uses only `/proc`, `/sys` and a small record on the node. It never touches the mounted file system,
because that would hang while the NAS is away. The record holds the generation of the staged disk and is written
before mounting: a dead disk disappears from `/sys` while its file system is still mounted, so its generation can no
longer be looked up there. It also holds the staging path, because `node abandon` has to find the mounts of a dead disk.

**Error codes matter.** After "unavailable", Kubernetes assumes that something may be mounted, repeats the call and
cleans up later. After most other codes it takes the call as finished and may forget a mount that is still there.
Stage and publish therefore answer every failure with "unavailable", except a request that is invalid in itself or
asks for a second pod directory where only one is allowed.

Connecting and mounting:

1. Delete leftover connections for this volume with an **older** generation and wait until they are gone.
2. If a connection with exactly the call's generation is left over from an interrupted call, use it. Otherwise
   connect through `/dev/nvme-fabrics` with host name, host ID, no time limit for reconnecting
   (`ctrl_loss_tmo=-1`) and a reconnect every 5 seconds. Connects run one after another in a worker. If the
   NAS disappears in the middle of one, it can block the others for about a minute.
3. Find the disk through `/sys` by subsystem name **and** volume UUID. Never by device name. Exactly one disk
   must match.
4. Set the disk's I/O timeout to 600 seconds and switch discard off. The default is 30 seconds. In a VM test,
   a disk slower than the timeout (there shortened to 4 seconds) left up to three copies of the same write in
   flight at once. With 600 seconds the same stall was only a wait.
5. Run `e2fsck -p`. If there is no ext4, or errors remain, **stop with a clear message**. If it has repaired errors,
   write its output to the log as a warning, because such a repair can remove a damaged file. Then mount. If the
   connection was left over and the disk is still mounted somewhere on the node, leave the check out: `e2fsck`
   refuses such a disk, and one more mount only shows the file system that the kernel already has open.

Host name and host ID are derived from the agent's instance ID and the Kubernetes node name. They survive
reboots and reinstalls and need no file on the node.

**A pod's directory is never without a mount, not even for a moment.** Otherwise a restarting PostgreSQL
container could find an empty directory on the node's own disk and quietly start a new, empty database there.
A dead mount therefore stays until the new file system is checked and mounted, and the new one is placed over
it. If any step fails, the dead mount stays, and the application gets errors instead of an empty directory.
Placing the mount in the pod's directory is always the last step, after `fsGroup` has been applied on the
staging mount.

**Every mount in a pod's directory is independent of the others.** With ordinary bind mounts, Linux would link
the staging path and all pod directories, and unpublishing one pod would also unmount the disk for the staging
path and for other pods. The plugin therefore clones the staging mount (`open_tree`), makes the clone private
(`mount_setattr`) and then moves it into place (`move_mount`). Unpublishing unmounts until nothing is left, but not
before everything has reached the NAS (see "On the node: unpublish and unstage").

## Detaching: the fence

`ControllerUnpublishVolume` succeeds only when no write from the old node can reach the file any more:

1. Store `detaching`.
2. Remove the link to the port. This closes the node's connections.
3. Remove the allowed host.
4. Remove the namespace directory. **The return of this call is the fence**: it waits for running writes.
5. `fsync` the file.
6. Remove the subsystem.
7. Store `detached`, then report success.

**If the `fsync` in step 5 fails**, the NAS could not write everything to its own disk. The node is cut off all the
same, so the volume becomes `detached`. But the kernel reports such an error only once, so the agent stores it next to
the file before it goes on. From then on it refuses to attach the volume, until the owner has looked at the NAS's
disks and accepted the possible loss with `ugreen-csi agent accept-write-loss <volume>`.

`Detach` for a node that does not hold the volume succeeds and changes nothing. Kubernetes really sends such
calls, and they must not cut off the node that does hold it.

Step 4 has no time limit in the kernel and cannot be interrupted if a NAS disk hangs. All steps therefore run
in one worker process per volume, and a retry waits for that worker instead of starting another. After 60
seconds the agent answers with an error, and the volume stays in `detaching`, shown as "not fenced". It cannot
be attached anywhere until the call returns or the NAS restarts. Other volumes carry on. The agent never
writes 0 to `enable`, because that would block all volumes during the wait.

### On the node: unpublish and unstage

**A pod keeps its directory until everything that was written has reached the NAS.** So `NodeUnpublishVolume` begins
with step 1 below, with the same errors, and only then takes the volume out of the pod's directory. As long as that
fails, the deleted pod stays in Kubernetes. Unstage alone could not keep the volume: after a restart, the kubelet
knows only the volumes that it finds in the directories of pods. It would never ask for unstage again, and Kubernetes
would detach a volume that still has something to write. In a VM test, a restart of k3s cost a line of a file in this
way. Unstage writes back once more, because others can have written since. If somebody has mounted something else over
the disk in the pod's directory, unpublish writes back through the staging path. If that does not show the disk either,
unpublish fails and changes nothing.

The plugin finds the volume's disks through `/sys` by volume ID, not by what is visible at the staging path. Unstage
takes these steps:

1. Write everything back (`syncfs`, then `fsync` on the root directory) and check the result. The second call is
   needed: when ext4 has stopped after an error, Linux 6.12 reports success for `syncfs` although it writes nothing.
   Linux reports a lost write only once, so the plugin notes it in its memory and in its record of the volume, as soon
   as Linux tells it and also if no call waits for it any more. Every later call then fails as well, until somebody
   gives the volume up with the command below. Only an error of these two calls counts as a lost write. After every
   other failure, for example if somebody kills the process that writes back, the next call tries it again.
   - **While the connection to the NAS is down**, do not begin, but answer at once that not everything has reached the
     NAS yet. Linux writes everything back by itself when the connection works again, and asking before that would
     only leave a process behind that nobody can end. This answer also comes before that of a noted loss: whoever
     gives the volume up would also lose what can still arrive. The loss is reported when the connection works again.
   - **A dead disk** skips this step, and the call succeeds: when the disk is gone or replaced, for example after a
     restart of the NAS, waiting does not help any more. A noted loss ends with it. Only warnings in the plugin's log
     still tell of it: one of the noted loss, and one that whatever had not reached the NAS before that is lost. The
     plugin does not know whether there was anything.
2. Unmount until nothing is left. After a repair there are several layers.
3. Open every disk of this volume that still exists exclusively. Only the answer "busy" means that something
   still has the file system mounted, for example a monitoring pod, or that an unmount from before a restart of the
   plugin still waits for the NAS. Then keep the connection and return an error that says so and names the command
   below. Deleting the connection now would lose data. A disk that no longer exists, or disappears at any moment of the
   call, skips this step.
4. Delete the connections and wait until they are gone.

Steps 1 and 2 run in a separate process with a time limit, because they hang if the NAS goes away meanwhile. The node
needs a few seconds to notice that. In that situation the driver reports an error and retries. **It never gives a
volume up by itself**, however long that takes: only a person may decide that unwritten data is lost.

**ext4 can stop after an error** while the NAS answers normally. It then writes nothing any more, also not what
applications wrote shortly before, and step 1 can never succeed. The plugin does not unmount such a volume by itself,
also not in the directory of a deleted pod. It says what has happened and names the command below. The next mount
checks and repairs the file system.

For the cases that somebody has to force, there is a documented command, `ugreen-csi node abandon <volume>`:

1. It lists the volume's connections and mounts on this node and asks for the volume's ID.
2. After the answer it looks again. If something new is there, for example because the plugin has repaired the
   volume in the meantime, it changes nothing. A connection that was down and works again counts as new, too: what the
   person wanted to give up can arrive now.
3. It deletes the connections and then takes the dead mounts away, but not those in the pods' directories. A
   restarting container would otherwise find an empty directory there.

If it is interrupted, the next run completes the work. For that it reads the plugin's records, so it needs the same
state directory as the plugin.

Before it deletes a connection, the command resets it. The kernel lets a write that is under way wait ten minutes for the
NAS, and deleting a connection that still counts as healthy would wait as long: right after the NAS has gone, or while a
disk of the NAS hangs. With the reset it takes about a minute at most. If the NAS answers, the kernel sends the write
again after the reset. Only then does the command shorten the disk's I/O timeout to 5 seconds, and resets once more.

Somebody can interrupt the command, and then the connection stays in use and needs its 600 seconds. While the NAS is
away, the command therefore leaves the timeout alone. If it is interrupted later, the next stage, publish, unpublish
or unstage call sets the timeout right again.

The command runs in the plugin's container. If the plugin has ended while its write-back hangs in the kernel, this
container can neither start again nor be entered. `hostPID` does not change that. The way out needs no restart of the
node: the pod is deleted by force, which gives nothing up, and the command runs in the new pod that the DaemonSet starts
beside the old one. The remains of the old pod go away with the last volume for which they wait.

### On the node: the end of the plugin

When Kubernetes stops the plugin, work that has begun runs to its end first, also for calls that kubelet has
already given up. Otherwise a check of a file system could be broken off in the middle. The plugin also waits for a
write-back whose call has given up, because Linux tells its error to nobody else. If Kubernetes loses patience and kills
the plugin before that, an error that comes later is lost.

## After a NAS restart

1. While the NAS is away, reads and writes wait, however long it takes. The database's liveness probe can wait with
   them. After six to seven minutes Kubernetes then decides to restart the container, which happens once the disk
   answers or fails.
2. The agent starts, sees a new boot ID, and turns all `attaching`, `attached` and `detaching` volumes into
   `detached`. That is safe because no connection survives a reboot of the kernel.
3. It applies the firewall table and opens the port with only the empty subsystem. The nodes reconnect, are
   refused, and drop the old disks. Applications now get I/O errors. PostgreSQL stops at its next write.
4. Within about a minute the attacher sees in `ListVolumes` that the volumes are not attached, and attaches
   them again to the same nodes with a new generation.
5. Kubernetes repeats `NodePublishVolume` for the running pods. The node plugin finds a dead disk and a newer
   generation, connects the new disk, checks it, mounts it, and places it over the dead mount in the pod's
   directory. Mounting replays the ext4 journal.
6. When Kubernetes restarts the stopped container, it starts with the living mount, and PostgreSQL runs its
   own recovery.

No person and no extra permission in the cluster is needed. **This chain is tested** in virtual machines with this
driver, the real Kubernetes 1.37.3, the real sidecars and PostgreSQL 18 (`nix/tests/kubernetes-restart-*.nix`): the
database comes back in the same pod with every row it has confirmed, and never sees an empty directory. An earlier
experiment with a stand-in for the driver measured every step (`docs/recovery-chain.md`).

**It normally takes one to three minutes** from the moment the NAS is back, and about eight in the worst case. Three
waits follow one another: up to 1 minute until the attacher compares, up to 2 minutes until Kubernetes repeats the
publish call (every error doubles its pause), and up to 5 minutes until it restarts the container (every crash doubles
that pause too). In the tests with this driver, the database answered 19 to 103 seconds after the NAS. Two cases took
longer. When the first answer to `Attach` got lost, it was 345 seconds in the only run with Kubernetes' normal pause
before the restart of a container. When the node plugin was killed two or three times during the repair, it was 62 to
397 seconds, with this pause limited to 20 seconds. The tests of both cases have this limit, so they do not measure how
long an owner would wait. Nearly all of the time was these waits.

If a volume stays dead, deleting the pod by hand is **not** a reliable way out: the new pod usually arrives before
Kubernetes has detached the volume, and gets the old attachment data. What helps is to scale the workload to zero, wait
until its `VolumeAttachment` is gone, and scale it up again, or `ugreen-csi agent detach <volume>`.

**A planned NAS restart** leaves the exported files open. In a virtual machine the NAS volume was then not unmounted
cleanly and repaired itself from its journal at the next start, without loss. Whether this matters on UGOS, for example
for the RAID, is one of the questions of the first step in "Order of work". If it does, the agent has to remove its
exports when the NAS shuts down.

**An idle database does not notice.** PostgreSQL stops only when it has to write, and the usual probe
`pg_isready` still reports success on a dead disk. The PostgreSQL example `deploy/examples/postgres.yaml` therefore
contains a liveness probe that reads a file in the data directory: `cat "$PGDATA/PG_VERSION"`.

Two rules for `ListVolumes`:

- It returns an error, never an empty or partial list, while the agent is unreachable or still loading. A volume whose
  record is damaged is listed without a node, so that it does not keep the others from recovering.
- After every new generation, whatever the reason, a volume is still reported as not attached until the agent
  has answered `Attach` for it three times. The count is kept in the volume's record. The attacher otherwise
  never asks again if the first answer gets lost, and the volume would stay dead. Repeated calls return the
  same data and do no harm. **This covers two lost answers.** If the third one gets lost as well, the volume stays
  dead until somebody scales the workload to zero or runs `ugreen-csi agent detach`, as described above.

## Other failures

| What happens | What the driver does |
|---|---|
| Network cut, NAS keeps running | The node reconnects and carries on. Nothing was lost. After more than six to seven minutes Kubernetes may restart the database, because its liveness probe waited too long |
| A pod is deleted while the NAS is away or cannot be reached | The pod and its volume stay on the node until everything has arrived, the disk is gone, or a person runs `node abandon`. `kubectl drain` waits as well. Kubernetes makes no event for this; the reason is in the plugin's log. A restart of the kubelet or of the plugin changes nothing about it |
| Agent stops, crashes or is updated | Volumes keep working. At start the agent compares its records with the kernel, by fixed rules: a complete export that matches is adopted. An `attached` volume with a missing or incomplete export is fenced and becomes `detached`, and Kubernetes attaches it afresh. `attaching` and `detaching` go forward through the fence. An export with this agent's instance ID but without a record is fenced and removed. If it finds exports of this driver with another instance ID, it changes nothing and refuses to start. It never clears or rebuilds an export under an old name |
| A disk of the NAS hangs during a detach, and the agent stops or crashes | Its container cannot end before the disk answers. Volumes in use keep working. When the disk answers, Docker starts the agent again by itself, otherwise the NAS has to be restarted. `pid: host` would not change that |
| A node dies | Kubernetes does not move its volumes by itself. After you have confirmed that the node is off, set the `out-of-service` taint. Force-deleting the pod works too, about 6 minutes later. Detaching then cuts the node off, even if it is still running |
| A cut-off node comes back | Its old name is refused, its queued writes fail, and it drops the disk |
| A container on the node restarts | It gets the current mount |
| ext4 on the node stops after an error in the file system | Pods that have the volume can still read it. It is given to no further pod. A deleted pod stays, because unpublish fails, like unstage, with a message that names `node abandon`. Before Linux 6.15 the node cannot see this state: a further pod still gets the volume, and both calls report a general write error |
| The NAS's disk refuses a write of a node | The application learns of it only if it waits for the write, as with any disk. Unpublish and unstage fail from then on with a message that names `node abandon`, also after a restart of the plugin. So the next pod of this volume that is deleted on this node stays, whichever one has written. This ends when the disk is gone, for example after a restart of the NAS: then only a warning in the plugin's log tells of the loss |
| The backing file is missing or has the wrong size | The volume is not exported, with a clear error. The agent never creates a replacement |
| The NAS volume fills up through other data | Volumes keep their reserved space |
| The NAS gets a new address | Volumes wait. The NAS needs a fixed address, and the README says so |

### Risks that stay

- **Partly written requests.** In stock 6.18.15 the target can report success for a large request that was
  written only partly, if the NAS is short of memory at that moment. It is fixed in 6.18.67; whether UGREEN's
  kernel has the fix is unknown. Reserved space and the size check remove the common causes, but not a failing
  disk. We cannot fix this from a container.
- **Late copies.** If a NAS disk stalls **and** the network breaks at the same moment, an old copy of a write
  could reach the disk after a newer one. The long I/O timeout makes this unlikely but does not rule it out. The same
  can happen after `node abandon` while a disk of the NAS hangs, if Kubernetes gives the volume back to the same node
  without a detach, and so without the fence. The guide says not to use the command then.
- **The fence** has a tiny theoretical race in the kernel's code. Closing the connections first makes it very
  unlikely.
- **Two pods on one node.** `ReadWriteOnce` allows this, and two PostgreSQL servers on one data directory
  damage it. The installation guide and the PostgreSQL example use `ReadWriteOncePod`.
- **Kubernetes detaches by force.** If a pod with a volume has ended more than six minutes ago and its node is
  `NotReady`, Kubernetes detaches the volume without asking the node, also if the pod still waits for its write-back.
  With the `out-of-service` taint it does so at once. What the node has not written back by then is lost. Nothing on
  the node can prevent that. What an application has flushed is safe. The option `disable-force-detach-on-timeout` of
  the controller manager forbids it, except for the taint. The installation guide recommends it. The price: the volumes
  of a dead node then always wait for the taint.
- **Two machines with the same node name** count as one node and could both write. A replaced node must be
  switched off before its name is used again.

## Security

**The storage port must be reachable from the cluster nodes only.** In stock kernel 6.18.15 the NVMe target's
login (DH-HMAC-CHAP) can be bypassed, and several bugs can be triggered over the network without any login.
They are fixed in later kernels, but UGREEN has not published which fixes its kernel contains. The traffic is
not encrypted. Version 1 therefore does not offer the login as protection and relies on three barriers:

1. **On the NAS:** the agent keeps its own `nftables` table that admits only the configured node addresses to
   port 4420 and to the agent's API. The port opens only behind it. If the table disappears later, the agent
   applies it again and reports it; while it cannot, it refuses to attach. Owners who separate the storage
   network themselves can set `firewall: external`.
2. **On every node:** the node plugin keeps an `nftables` table that stops ordinary pods from reaching port
   4420 on the NAS. Without it they could, because their traffic leaves with the node's address. Pods with
   host networking and privileged pods are not stopped. Pod networks that bypass the kernel's packet filter,
   such as Cilium with eBPF host routing, are not covered either; `docs/security.md` says so and asks for a network
   policy there. The reference cluster uses flannel.
3. **One allowed host per volume.** This prevents mistakes, not attacks: a host name is no secret.

A separate network or VLAN for NAS and nodes is the strongest option, and `docs/security.md` recommends it.

**The agent's API** is as powerful as root on the NAS, because the agent runs privileged with host networking.
It accepts only mutual TLS with a certificate issued for the controller. `ugreen-csi agent init` creates the
certificate authority, the agent's certificate and a ready-made Kubernetes Secret for the controller. Nodes
get no certificate, and no UGOS account or password is involved.

## Installation

**On the NAS:** a Compose file for UGREEN's Docker app with `privileged: true`, host networking, `restart:
always`, `/lib/modules` read-only and the volume directory mounted at the same path as on the host. The agent
loads `nvmet` and mounts `configfs` if needed. At start it checks architecture, kernel module, file system
type and mount options, the storage address and the firewall, and names exactly what is missing. It refuses a
NAS volume that is mounted with `nobarrier`.

Required: an x86 model, kernel 6.18 or newer, an ext4 volume and a fixed IP address. UGOS 1.21.1.0016 or newer
is strongly recommended, because it fixes a critical flaw in the kernel's TCP/IP code.

**In the cluster:** a Helm chart for Kubernetes 1.37 or newer. Older versions clean up differently after a
failed repeated publish and are not supported. No CustomResourceDefinitions. Only the ready-made sidecars get
access to the Kubernetes API, not our own containers.

- Controller: a Deployment with one replica. The sidecars run with leader election even so, because a cut-off
  node could otherwise keep a second attacher running, and with a time limit of 120 seconds, so that "not
  fenced" reaches the user. The provisioner runs with `--extra-create-metadata`, so that the agent learns the
  claim's name.
- Node pods: privileged, host networking, the host's `/dev` and `/sys`, and the kubelet directory at the same
  path with **bidirectional mount propagation**. Without that, applications would write to the node's own disk
  without any error, so the plugin checks it at start and refuses to work if it is missing.

**On the nodes:** Linux 6.10 or newer with the `nvme_tcp` module loaded at boot and NVMe multipath switched
on, which is the kernel's default. The plugin checks both. On chalkos, the immutable NixOS-based system of the
reference cluster, the only setting is `boot.kernelModules = [ "nvme_tcp" ];`. No NVMe tools, no `iscsid`, no
extra kernel parameters.

**After each UGOS or Docker app update:** run `ugreen-csi agent status`. It shows the checks above, all
volumes, free space, and anything that is not fenced.

## Tests

The dangerous cases are rare in daily use, so they need tests of their own. In this order:

1. **Unit tests**, including one that stops the agent after every single step of create, attach, detach, grow
   and delete, and checks that it recovers and never exports a file twice.
2. **csi-sanity** on every change.
3. **Two virtual machines with the real kernel target and client**, on every change:
   - NAS crash during writes: every flushed write is there afterwards.
   - Detach while a node writes at full speed, attach to a second node, compare the data. Repeated many times.
   - A cut-off node returns, also after the volume went from A to B and back to A.
   - A hanging NAS disk during detach, while other volumes attach, detach and reconnect.
   - The agent is killed and restarted while a node writes.
   - A late call with an old generation; detach for a node that does not hold the volume.
   - Growing a volume in use, and growth that runs out of space halfway: the volume stays usable at its old
     size.
   - A 100 MiB volume and a large one.
   - Missing file, wrong size, unreadable disk, interrupted creation, calls cancelled at every step.
   - A connection from an address that is not allowed; a firewall table that cannot be applied.
4. **Kubernetes in virtual machines:**
   - NAS restart with a busy and with an idle PostgreSQL; the first re-attach answer gets lost.
   - The node plugin is killed at every step of the repair while the container restarts.
   - After a repair, one of two pods on the node is deleted; and the only pod is replaced on the same node.
   - The pod is deleted after the NAS restart but before the repair, and starts on another node.
   - The pod is deleted by hand and returns to the same node; kubelet restarts before, during and after the
     NAS restart.
   - Forced pod deletion while the NAS is away; agent unreachable during `ListVolumes`.
   - An ordinary pod tries to reach port 4420.
   - The Kubernetes storage tests for 1.37.
5. **The real NAS and one Raspberry Pi**, with a throwaway volume.

Connecting, `mkfs`, `e2fsck` and `resize2fs` are never tied to the time limit of a request. A lock and the
work under it run to the end together, whatever the caller does.

## Order of work

Each step has to pass before the next one starts.

1. **Can the NAS do it?** No driver code, only a small script that the owner starts and that prints pass or
   fail. It changes the NAS's state, so it needs the owner's approval first. It reads the NAS volume's mount
   options. A privileged container then loads `nvmet` and exports a throwaway file, and a second Linux machine
   connects to it. Also: does the UGOS firewall let the port through, does our own table survive changes in
   the UGOS interface, and what happens at a planned reboot while the file is exported? If this fails, go back
   to approach B or C.
2. **Does the recovery chain work?** One Kubernetes virtual machine with a throwaway stand-in for the driver:
   re-attach through `ListVolumes`, repeated `NodePublishVolume`, replaced mount, restarted container. If not,
   recovery after a NAS restart needs a person, and the owner decides whether that is acceptable.
3. **Agent**, with tests 1 to 3 as far as they concern the NAS side.
4. **Controller and node plugin**, with tests 1 to 3 complete.
5. **Kubernetes in virtual machines** (test 4), Helm chart, Compose file, README.
6. **NAS and Raspberry Pi** (test 5): NAS reboot, UGOS update, node loss. Then measure PostgreSQL's commit
   time on a Pi with this driver and in today's container on the NAS. The owner decides with these numbers
   whether to move the databases.
7. **First real database.** Precondition: a scheduled database dump to a device other than this NAS, and one
   restore from it that worked. All volumes sit on one NAS without snapshots, and an ordinary Linux cannot
   mount UGREEN's ext4 volumes without patched tools.

**No power cut on the real NAS.** The owner decided against this test. Crashes of the NAS are tested in
virtual machines only. Whether the NAS's own RAID and SSD cache keep flushed writes when the power fails
therefore stays unproven, and the README says so. It makes the scheduled dump in step 7 more important, not
optional.

## Decisions

**By the owner:** block storage from the NAS without a virtual machine, our own driver written from scratch,
usable by others, a public Apache-2.0 repository, not based on pillar-csi, a design before code, PostgreSQL as
the first use, no power-cut test on the NAS, and the driver name **`ugreen-csi.huenix.de`**.

The driver name lies under the owner's own domain and is final: it is stored in every volume and cannot be
changed for existing ones. NVMe subsystem names start with `nqn.2026-12.de.huenix.ugreen-csi`. The name
"ugreen-csi" puts UGREEN's brand first, which carries a small trademark risk; the "unofficial" notice stays in
README and chart.

**Proposed here, open to change:** NVMe over TCP, Rust, a new attachment after every NAS boot, waiting without
a time limit while the NAS is away, fully reserved space, ext4 only, formatting on the NAS, confirming by hand
that a dead node is off, `Retain`, images on `ghcr.io`, Helm.

**Left to the builder:** crate layout and libraries, the exact protobuf messages, log format, the interval of
the agent's checks, the number of NVMe queues per volume (start with at most 4 queues of 64 entries and
measure), the Kubernetes distribution used in the virtual machines, and the CI layout, which must run test
levels 1 to 3 on every change.

## Known unknowns

- Whether UGREEN's 6.18.15 differs from the published kernels, and which later fixes it contains. Its source
  can be requested from UGREEN.
- Whether the NAS's RAID and SSD cache layers pass flushes on to the disks. This will not be tested (see Order
  of work).
- Whether UGOS starts the agent's container again after every firmware and Docker app update.
- How UGOS reacts to a volume that stays busy during a repair or an expansion of the storage pool. Until that
  is known: stop the workloads first.
- Speed and memory use on a Raspberry Pi 4.
- Whether a node shuts down cleanly while the NAS is away.
- The size of the project. Comparable code suggests roughly 4,000 to 6,000 lines plus at least as much for
  tests. That is a guess.

## Corrections after the approval

All from 2026-12-22, from the recovery experiment, the first virtual-machine tests and the reviews of the first parts:

1. The recovery chain is tested, no longer inferred. The expected times are given, and "delete the pod by hand" is no
   longer named as the fallback, because it often does not help.
2. A long outage can restart the database's container, because the liveness probe waits as well.
3. The node keeps a small record of the staged disk's generation, and stage and publish answer with "unavailable".
4. A damaged record no longer keeps the other volumes from recovering.
5. A write error of the NAS's own disk during the fence locks the volume until the owner accepts the possible loss.
6. A spare file keeps attach and detach working on a completely full NAS volume.
7. A planned NAS restart may leave the NAS volume not cleanly unmounted. Open until the test on the real NAS.
8. `Attach` no longer refuses while a detach has not finished, but finishes the fence first. After a failed detach,
   Kubernetes may call only `Attach`. The volume is still never exported before the end of the fence.
9. A write error of the NAS's own disk that shows when a volume grows locks the volume like one during the fence.
10. A disk that something else on the node still has mounted is mounted again without a check. Before, no pod on this
    node could use the volume until the other mount was gone.
11. The case that ext4 stops after an error is described, and unstage also calls `fsync`. Without it, a node with
    Linux 6.12 reported success and lost data in a VM test.
12. `node abandon` looks again after the confirmation, can be repeated after an interruption, and needs the state
    directory.
13. The plugin completes running work before it ends.
14. The owner has decided that the driver never gives a volume up by itself, also when its file system has stopped after
    an error. Waiting does not bring the missing data back, but going on could hide that something got lost.
15. Only one agent can work on a directory. A running agent holds a lock on the file `agent.lock` in it, and a second one
    ends with exit code 4. Two agents could otherwise cut off each other's nodes.
16. The agent keeps at most 64 connections to its API. A new one takes the place of the oldest that has not shown a
    certificate yet. Without the limit, every pod could have stopped the agent's work with silent connections.
17. The recovery chain is tested with the real driver, and the times measured with it are given. The code of the first
    experiment is gone, its results are in `docs/recovery-chain.md`.
18. The rule of three answers has a limit, which is now named: three lost answers in a row need a person.
19. The plugin remembers that a write was lost, until a person gives the volume up or the disk is gone. Linux reports it
    only once, so in a VM test the second unstage succeeded and gave the volume up without a word.
20. A request for a smaller size changes nothing and succeeds, and the answer has the real size (2026-12-23).
21. Unpublish writes the volume back before the pod loses its directory, and a deleted pod stays until that has
    worked. Before, only unstage did it. The final review showed in VM tests that Kubernetes detaches such a volume
    when the kubelet restarts, and that unwritten data was lost without an error (2026-12-23).
22. While the connection to the NAS is down, neither call begins to write back. It would only leave a process behind
    that nobody can end (2026-12-23).
23. `node abandon` changes nothing if the connection works again when the person answers (2026-12-23).
24. What the check of the file system has repaired before a mount is a warning in the log (2026-12-23).
25. When the node plugin has ended while its write-back hangs, `node abandon` runs in a new pod after a forced deletion
    of the old one. Tested in virtual machines (2026-12-23).
26. A growth of a volume that is not mounted is answered with "unavailable", so that Kubernetes asks again
    (2026-12-23).
27. `node abandon` resets a connection before it deletes it. Without that it hung for ten minutes in a VM test. If it
    is interrupted, the connection keeps its I/O timeout of 600 seconds or gets it back (2026-12-23).
