# Does a running pod recover by itself after its disk died?

Date: 2026-12-22. Throwaway experiment for step 2 of the design's "Order of work", made before the driver existed. The
design's text has been corrected since then. The code is gone, because `nix/tests/kubernetes-*.nix` now test the same
chain with the real driver. The names of scenarios and files below belong to that code. The commit that added it is
found with `git log -- spikes/recovery-chain`.

**Yes. The chain works, and the design's structure can stay.** In every run PostgreSQL came back in the same pod, with
every row it had confirmed, and never started with an empty directory. Six statements in the design's text are wrong
or incomplete and are listed below. The most important one: the fallback "delete the pod by hand" often does not help
when the automatic recovery is stuck.

Tried with kubelet and k3s 1.37.3+k3s1, containerd 2.3.7, Linux 6.18.68, csi-provisioner v6.4.1, csi-attacher v4.13.1,
csi-node-driver-registrar v2.18.1 and the official image of PostgreSQL 18.7, in one virtual machine. A stand-in took
the place of the driver, with device-mapper disks instead of NVMe disks.

## Assertions

Every line passed in every run. "Runs" counts complete runs of the scenario, all from a fresh virtual machine.

| Assertion | Scenario | Runs | Database answers again after |
|---|---|---|---|
| Writing database, nobody touches the pod | `busy` | 3 | 87, 91, 55 s |
| Idle database, nobody touches the pod | `idle` | 3 | 64, 56, 68 s |
| Writing database, pod deleted by hand, same node | `busy` | 3 | 76, 46, 70 s |
| Idle database, pod deleted by hand, same node | `idle` | 3 | 50, 40, 69 s |
| I/O hangs for 150 s, then fails | `hang` | 2 | 81, 172 s |
| The same again three minutes later, with the probe's file not in memory | `hang`, earlier version | 1 | 181 s |
| I/O hangs for 600 s, the probe hangs as well, then I/O fails | `long-hang` | 2 | 39, 88 s |
| kubelet restarts while the NAS is away | `kubelet-restart` | 2 | 26, 62 s |
| kubelet restarts when the NAS is back, before the repair | `kubelet-restart` | 2 | 83, 76 s |
| The first two answers to `ControllerPublishVolume` get lost | `lost-answers` | 2 | 327, 332 s |

Times count from the moment the NAS answers again, not from the start of its reboot. Each of these scenarios checks:

- The pod is the same one (except where it was deleted by hand).
- Every row that PostgreSQL had confirmed is there, and new rows can be written.
- The database's system identifier is unchanged, and `initdb` ran once in all container logs.
- Every container start found either the database or an I/O error in its data directory, never an empty directory,
  and always a file system of its own, never a directory on the node's disk.

**Counter-check** (`lost-answer-without-rule`): with the rule "not attached until answered three times" switched off,
a single lost answer left the volume dead in all three runs. The attacher did not ask again in the six minutes we
waited. The rule is needed. The first two of these runs ended as failed tests at the next step, because the scenario
expected first that deleting the pod always helps, and then that it never does (see point 1 below). The final version
of the scenario ran once and passed.

## What happens, step by step

A typical run (`busy`), in seconds after the NAS was back:

| Time | Event |
|---|---|
| -0.6 | PostgreSQL's next write fails. It panics and the container ends |
| 0.8, 12.5, 39.5 | kubelet restarts the container on the dead mount. It gets I/O errors and ends again |
| 0.9 to 33 | kubelet repeats `NodePublishVolume` with the old generation. The plugin answers "unavailable" |
| 56.2 | `ListVolumes` says "not attached". The attacher calls `ControllerPublishVolume` at once and gets generation 2 |
| 65.2 | kubelet repeats `NodePublishVolume` with generation 2. The plugin mounts the new disk in 0.13 s |
| 84.7 | The container's next restart sees the new mount. PostgreSQL recovers and answers at 87 |
| 116, 176 | Two more `ControllerPublishVolume` calls because of the rule of three. They change nothing |

**`NodeStageVolume` in the repair:** kubelet skips it as long as it runs and the pod stays. The repair then happens
completely in `NodePublishVolume`. After a kubelet restart, or for a replacement pod, kubelet calls it first and the
repair happens there. Both ways were seen and both work, because both start with the same check.

## How long it takes

Three waits follow one another. The design gives a time only for the first:

1. **Up to 60 s** until the attacher compares again.
2. **Up to 122 s** until kubelet repeats the call. Every "unavailable" doubles kubelet's pause: 0.5 s, 1 s, 2 s, up to
   2 min 2 s. It makes no difference that the pod is synced in between.
3. **Up to 5 min** until kubelet restarts the container (`CrashLoopBackOff`: 10 s, 20 s, 40 s and so on). The pause
   returns to 10 s only after the container has run for ten minutes (limit and reset are from the Kubernetes
   documentation, not measured). In an outage that followed another one within six minutes, the disk was repaired after
   16 s, and the container started after 177 s.

Usually this adds up to one to three minutes. In the worst case it is about eight, plus one minute for each lost
answer. A repair can also just miss a container start, because the end of the pause triggers both: in one run they
were 0.1 s apart, the container still got the dead mount, and the next start came 85 s later. That costs time but is
safe.

## Where the design's text is wrong or incomplete

1. **"The fallback is to delete the pod by hand."** This does not get a new attachment by itself. The replacement pod
   usually needs the volume before Kubernetes has detached it, so the old `VolumeAttachment` stays, with the old
   generation. That happened in 8 of 9 deletions, and in 4 of the 5 with a clean unstage. Such a pod recovers only
   through the attacher's comparison, the same step the running pod depends on. In the counter-check, where that step
   was stuck, deleting the pod helped in one of three runs.
   *Why two counts:* in the other four deletions the stand-in's `NodeUnstageVolume` failed once, because the dead disk
   vanished while the call was looking at it. That can delay the detach, so this bug may have decided some of the 8. It
   was never corrected in the stand-in, so all numbers here are from runs with it. The real `NodeUnstageVolume` must
   treat a disk that vanishes at any moment of the call as gone, not as an error.
   *What helped:* scale the StatefulSet to zero, wait until the `VolumeAttachment` is gone, scale back (tried once,
   29 s). `ugreen-csi agent detach` should help too, since `ListVolumes` then reports "not attached" (not tried).
2. **"While the NAS is away, reads and writes wait. Nothing fails, however long it takes."** True for the disk, not for
   the container. If the file that the liveness probe reads is no longer in memory, the probe hangs. kubelet gives up
   on each attempt after two minutes, and after the third, six minutes into the outage, it tries to kill the container.
   That succeeds only when I/O returns. After a NAS restart this makes no difference. After a **network cut** of more
   than about six minutes it means that the database restarts, although the table under "Other failures" says "nothing
   restarts" (concluded from this run, a network cut was not tried). With the file in memory the container was not
   restarted, and the pod was still ready after 150 s.
3. **"We expect a few minutes … mostly waiting for Kubernetes' intervals."** Right, but the pauses after errors matter
   more than the intervals. See above. The README should give one to three minutes as normal and about eight as the
   limit.
4. **"The check uses only `/proc` and `/sys`."** Not enough to learn the generation of a dead disk. A dead NVMe disk is
   gone from `/sys` while its file system is still mounted, so its name can no longer be looked up. The plugin has to
   write the generation down itself, as the plan's `stage_record.rs` does. Device numbers do not replace that: they are
   unique while the dead file system is mounted, but are used again afterwards (seen with device-mapper).
   A help for the check: ext4 adds `shutdown` to its options in `/proc/self/mountinfo` when its disk is gone.
5. **"Nothing mounted: connect and mount."** After a pod was deleted by hand, this row is reached with an **old**
   generation, about six times in a row. The connection attempt must then fail quickly with "unavailable".
6. **"Return an error", "stop with a clear message."** For stage and publish calls, the design names a code only for
   the dead disk without a newer generation. The code matters: after `UNAVAILABLE`, `ABORTED`, `DEADLINE_EXCEEDED`,
   `CANCELLED` and `RESOURCE_EXHAUSTED`, kubelet assumes that the call may still be running. After any other code it
   takes the call as finished. It may then note the volume as not mounted, and it removes the staging path, or the pod's
   directory after a failed first mount, if nothing is mounted there. When it repeats `NodePublishVolume` for a running
   pod, it leaves the pod's directory alone. All this was read in the source of 1.37.3, not tried: the chain is only
   proven with `UNAVAILABLE` for every node error. So either the repair uses only these five codes, or the Kubernetes
   tests (task 14 of the plan) must include another one.

Smaller observations:

- The rule of three survives two lost answers. A third one would leave the volume dead, as in the counter-check (not
  tried). For a first attachment the attacher sometimes sends the call twice within 20 ms, and both count. That does no
  harm: until an answer has arrived, the `VolumeAttachment` is not marked as attached, and the attacher asks again
  whatever `ListVolumes` says (read in the source of v4.13.1).
- The rule about never leaving the pod's directory without a mount is as important as the design says. The image's
  start script takes an I/O error on `PG_VERSION` for "no database yet" and goes on to create one. Only the dead disk
  stops it. In an empty directory it would have succeeded.
- `pg_isready` does report success on a dead disk. Only the `cat` probe noticed the idle database's dead disk, 20 to
  28 s after the NAS was back.
- Each NAS restart adds one layer to the staging path and to the pod's directory, until the pod is deleted.
  Unmounting until nothing is left removed them all.

## How the test works, and how far it can be trusted

"NAS restart" switches the old disk to the `error` target, shuts its file system down, and gives the NAS a new boot
ID. The next attachment is a new disk with a new name on the same file.

Switching to `error` alone would have been misleading, because cached files stay readable and the liveness probe would
never fail. When a real disk disappears, the kernel also shuts the file system down. The stand-in does the same by
hand, and `dead-disk` compares it with a **real NVMe/TCP disk** whose subsystem was removed: eleven file operations
gave identical results. The same test mounts a new attachment over the dead NVMe disk.

Differences from the real driver and cluster:

- No NVMe and no network between NAS and node in the Kubernetes scenarios.
- The stand-in reads the generation of a dead disk from its device-mapper name, see point 4.
- The stand-in answers every node error with `UNAVAILABLE`, see point 6. While mounting, only two errors occurred: the
  disk is dead and there is no newer attachment, and the new disk is not there. `e2fsck` and `mount` never failed.
- One machine is server and node. "kubelet restarts" therefore restarts the API server and the controllers too.
- The sidecars run with administrator permissions. Leader election and the 120 s time limit are as in the design.
- The stand-in's detach does not prove a fence. All data stays in the memory of the same machine, so this says nothing
  about flushed writes after a NAS crash.

Not tried here:

- `fsGroup`, a node plugin that is killed during the repair, two pods on one volume, another node, growing, and a
  network cut.
- **An older generation that still looks alive** (a row of the design's check table). The stand-in's NAS always kills
  the old disk before a new attachment can exist, so the plugin only ever replaced dead disks. The real plugin can meet
  a living one: nodes reconnect every 5 seconds, so shortly after the port opens, the old connection may still be
  trying while the new attachment already exists. The plugin then has to delete a connection that is reconnecting under
  a mounted file system.
- **A late call with an older generation** (another row of that table). No such call arrived in any run.

The design's test list names all of these except `fsGroup`, a network cut that is long enough to make the probe hang,
and the older generation that still looks alive.
