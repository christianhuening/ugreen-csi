# Does a running pod recover by itself after its disk died?

Date: 2026-12-22. Throwaway experiment for step 2 of the design's "Order of work", made before the driver existed. The
design's text has been corrected since then. The code is gone, because `nix/tests/kubernetes-*.nix` now test the same
chain with the real driver. The names of scenarios and files below belong to that code. The commit that added it is
found with `git log -- spikes/recovery-chain`.

**Yes. The chain works, and the design's structure can stay.** In every run PostgreSQL came back in the same pod, with
every row it had confirmed, and never started with an empty directory. Deleting the pod by hand often does not help when
the automatic recovery is stuck.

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
waited. The rule is needed. Deleting the pod then helped in one of the three runs. The first two ended as failed tests
at this step, because the scenario expected first that it always helps, and then that it never does. The final version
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

Three waits follow one another:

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

## What else was learned

- **After which error kubelet takes a call as still running:** `UNAVAILABLE`, `ABORTED`, `DEADLINE_EXCEEDED`, `CANCELLED`
  and `RESOURCE_EXHAUSTED`. After any other code it takes the call as finished, may forget the mount, and removes the
  directory if nothing is mounted there. Read in the source of 1.37.3, not tried.
- **PostgreSQL's start script takes an I/O error on `PG_VERSION` for "no database yet"** and goes on to create one.
  Only the dead disk stops it. In an empty directory it would have succeeded.

## How far the numbers can be trusted

The experiment differed from the real driver:

- No NVMe, and no network between NAS and node. "NAS restart" switched the old disk to the `error` target and shut its
  file system down. The next attachment was a new disk on the same file. Eleven file operations gave the same results
  as on a real NVMe/TCP disk whose subsystem was removed.
- One machine was server and node, so a restart of kubelet also restarted the API server and the controllers. All data
  stayed in its memory, so this says nothing about flushed writes after a crash of the NAS.
- The stand-in's `NodeUnstageVolume` failed once in four of the nine deletions by hand, because the dead disk vanished
  while the call was looking at it. That can delay the detach. It was never corrected, so all numbers here are from runs
  with it.
