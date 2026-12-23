# ugreen-csi

ugreen-csi gives the pods of a Kubernetes cluster disks that lie on a UGREEN NAS. You create a
PersistentVolumeClaim, and the NAS makes a volume of that size. The volume can grow while it is in use, and it
follows its pod to another node. It is for people who own a UGREEN NAS, run a small cluster at home, and want to
keep for example a database on the NAS.

**Unofficial. Not affiliated with UGREEN.**

## Status: for tests only

- It has been tested in virtual machines only. **Nothing has run on a real UGREEN NAS yet.**
- There is no release, only test versions.
- Nobody has tested a real power cut. Whether the disks and the SSD cache of the NAS then keep everything that a
  database takes for safe is not proven.
- **Do not store data that you cannot lose**, and keep backups on a device other than the NAS.

## How it works

1. On the NAS, a container called the *agent* keeps every volume as one large file.
2. The NAS's own Linux kernel serves these files as disks to the cluster nodes, with the network protocol NVMe
   over TCP.
3. In the cluster, the *controller* passes on to the agent what Kubernetes wants: create, attach, grow or delete
   a volume.
4. On every node, the *node plugin* connects the disk and mounts its file system, ext4, into the pod.
5. A volume belongs to one node at a time: before another node gets it, the agent cuts the first one off and
   waits until its last write has ended.

```
  Kubernetes cluster                                         UGREEN NAS

  controller ---------- create, attach, grow, delete ------> agent (a container)
                        TCP port 7420, encrypted               |
                                                               | sets up
  pod                                                          v
   |  /data                                                  Linux kernel of the NAS
  Linux kernel of the node <------- the disk ------------->    |
                        TCP port 4420, not encrypted         one file for each volume,
                                                             on /volume1 for example
```

When the NAS restarts, the volumes come back by themselves.
[Operations](docs/operations.md#when-the-nas-restarts) says how long that takes, what can get lost, and what
your pods need for it.

## What you need

| | |
|---|---|
| NAS | A UGREEN model with an x86 processor. Not the DH2300 or the DH4300 Plus: their ARM kernel cannot serve disks this way |
| UGOS | Linux kernel 6.18 or newer, which the current firmware has. UGOS 1.21.1.0016 or newer is strongly recommended, because it closes a critical hole in the kernel's network code |
| Volume on the NAS | ext4, not btrfs. At least 50 GiB of it always stay free |
| Address of the NAS | A fixed IP address |
| Kubernetes | 1.37 or newer |
| Nodes | Linux 6.10 or newer, with the kernel module `nvme_tcp` and with NVMe multipath. **Raspberry Pi OS has neither.** [The guide](docs/installation.md#3-prepare-the-nodes) says what has them and how to check |

## The shortest way to a running pod

[The installation guide](docs/installation.md) explains every step, and what you should see after it. In short,
for a NAS with the address 192.0.2.10 and two nodes:

1. [Check the NAS](docs/nas-check.md). The first step there changes nothing.
2. [Choose a version](docs/installation.md#2-choose-a-version). The one below is only an example.
3. Load `nvme_tcp` on every node, now and at every start:

   ```
   sudo modprobe nvme_tcp
   echo nvme_tcp | sudo tee /etc/modules-load.d/ugreen-csi.conf
   ```

4. On the NAS, prepare a directory for the volumes. Then put the same version into
   [compose.yaml](deploy/compose/compose.yaml) and start it:

   ```
   sudo docker run --rm --network host --volume /volume1/ugreen-csi:/volume1/ugreen-csi \
     ghcr.io/christianhuening/ugreen-csi:0.1.0-test.12 agent init --directory /volume1/ugreen-csi \
     --storage-address 192.0.2.10 --client 192.0.2.11 --client 192.0.2.12
   sudo docker compose --file compose.yaml up --detach
   sudo docker exec ugreen-csi-agent ugreen-csi agent status
   ```

5. Copy `/volume1/ugreen-csi/kubernetes-secret.yaml` from the NAS to your computer, and install the Helm chart:

   ```
   kubectl create namespace ugreen-csi
   kubectl label namespace ugreen-csi pod-security.kubernetes.io/enforce=privileged
   kubectl --namespace ugreen-csi apply --filename kubernetes-secret.yaml
   helm install ugreen-csi oci://ghcr.io/christianhuening/charts/ugreen-csi --version 0.1.0-test.12 \
     --namespace ugreen-csi --set storage.address=192.0.2.10
   ```

6. Create a claim with `storageClassName: ugreen-csi` and [a pod that uses
   it](docs/installation.md#7-the-first-volume).

## When NFS is the better choice

Use an NFS share of the NAS instead

- if several pods have to use the same files, for example for media,
- if you want to see the files in UGOS or on your PC,
- if a node cannot have what this driver needs.

NFS needs nothing extra on the NAS. ugreen-csi is for programs that want a disk of their own, above all
databases.

## What version 1 does not do

- No snapshots and no clones.
- No volume for several nodes at once (`ReadWriteMany`).
- No raw block volumes (`volumeMode: Block`), no XFS, no volumes that take space only as they fill up.
- No encryption, neither of the volumes nor of their traffic. See [Security](docs/security.md).
- No NAS volumes with btrfs, and no ARM models.
- One agent for each NAS, one cluster for each agent, one NAS for each installation.
- It does not bridge an outage of the NAS. While the NAS is off, the volumes are away.

## Documents

- [Checking your NAS](docs/nas-check.md)
- [Installation](docs/installation.md), with a PostgreSQL database and how to move an existing one
- [Operations](docs/operations.md): everyday commands, restarts, trouble, backups, updates, and every error
  message
- [Security](docs/security.md): what protects the volumes, and what does not
- [Development](docs/development.md): for programmers
- [Reporting a security problem](SECURITY.md)

## Licence

ugreen-csi is under the [Apache License 2.0](LICENSE).

The container image also contains programs of other projects under licences of their own, some under the GPL,
for example e2fsprogs, kmod and nftables. The image has the list of all of them, with the licence texts and the
addresses of their sources. This copies it to the directory `ugreen-csi`:

```
docker create --name ugreen-csi-licences ghcr.io/christianhuening/ugreen-csi:0.1.0-test.12
docker cp ugreen-csi-licences:/share/licenses/ugreen-csi .
docker rm ugreen-csi-licences
```
