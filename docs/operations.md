# Operations

What to do with a running installation: everyday commands, restarts, trouble, backups, updates, and [every
message](#messages) with its remedy. The words agent, controller, node plugin and claim are explained in [the
installation guide](installation.md#the-words-in-this-guide).

Unofficial project. Not affiliated with UGREEN.

**Is something wrong?**

- [A pod does not come back](#when-a-pod-does-not-come-back), for example after a restart of the NAS
- [A pod does not end](#when-a-pod-does-not-end), or `kubectl drain` does not
- [A node is dead](#when-a-node-is-dead)
- `agent volumes` shows [`NOT FENCED`](#not-fenced), [`LOCKED`](#locked-the-nas-could-not-write-to-its-disks) or
  [`UNUSABLE`](#from-the-other-commands-on-the-nas)
- [The NAS volume is full](#the-nas-volume-is-full)
- [You have a message](#messages) and want to know what to do

**Nothing here has run on a real NAS yet.** Restarts, crashes, dead nodes, `node abandon`, and creating, moving,
growing and detaching volumes are tested in virtual machines. The other procedures follow from how the driver and
Kubernetes work. Where it matters, the text says that nobody has tried them. In the examples, the NAS has the
address 192.0.2.10, a volume has the ID `c49f7492-b056-5a64-bf87-0008eb674168`, and the driver is in the namespace
`ugreen-csi`. Use your own values.

## Everyday commands

### On the NAS

They run in the agent's container:

```
sudo docker exec ugreen-csi-agent ugreen-csi agent status
sudo docker exec ugreen-csi-agent ugreen-csi agent volumes
```

| Command | What it does |
|---|---|
| `agent status` | Checks the NAS, shows what is wrong, and shows all volumes. Changes nothing. Run it after every update of UGOS or of the Docker app |
| `agent volumes` | Shows all volumes. Changes nothing |
| `agent detach` | Cuts off the node that holds a volume, also while a program is using it. **The program gets errors, and what it has not stored safely is lost.** [When you may use it](#cut-the-node-off-on-the-nas) |
| `agent delete` | [Deletes a volume](#delete-a-volume-for-good) with all of its data |
| `agent accept-write-loss` | Unlocks a volume after [the NAS could not write it](#locked-the-nas-could-not-write-to-its-disks) |
| `agent init` | Prepares a new directory, [only once](installation.md#prepare-it) |
| `agent run` | Is what the container itself runs. You never need it |

`agent status` ends with an error code if a check has failed, so a script can use it. The log of the agent shows
when volumes were attached, detached and deleted:

```
sudo docker logs --tail 50 ugreen-csi-agent
```

You can stop, restart and update the agent's container at any time, except while a volume is [not
fenced](#not-fenced). Volumes in use keep working, because the kernel of the NAS serves them. Meanwhile no volume
can be created, attached, detached or changed.

### In the cluster

```
kubectl --namespace ugreen-csi get pods --output wide
kubectl --namespace ugreen-csi logs deployment/ugreen-csi-controller --container driver
kubectl get volumeattachments
```

The first one shows which node plugin runs on which node. The last one shows which volume is attached to which
node.

The program has one command for a node, `node abandon`. It gives unwritten data up and is only for
[emergencies](#node-abandon-give-up-what-is-not-written).

### Which claim belongs to which volume

`agent volumes` shows the claim beside every volume. From the cluster's side, this shows the same:

```
kubectl get persistentvolume --output custom-columns=NAME:.metadata.name,VOLUME:.spec.csi.volumeHandle,NAMESPACE:.spec.claimRef.namespace,CLAIM:.spec.claimRef.name,STATUS:.status.phase
```

### What the column STATE says

| State | Meaning |
|---|---|
| `attached to node-1` | This node uses the volume |
| `attaching to node-1` | The agent is giving the volume to the node |
| `detached` | Nobody uses the volume |
| `detached, was attached to node-1 until the NAS or the agent restarted` | Kubernetes will attach it again by itself. The agent does not delete such a volume until you or Kubernetes detach it |
| `NOT FENCED: detaching from node-1, which may still write` | See [Not fenced](#not-fenced) |
| `deleting, not finished: delete it again` | A deletion was interrupted. Repeat `agent delete` |
| `LOCKED: the NAS could not write it to its disks` | See [Locked](#locked-the-nas-could-not-write-to-its-disks) |
| `UNUSABLE: …` | The agent cannot use the volume. The rest of the line says why, see [the messages](#messages) |

## When the NAS restarts

While the NAS is away, programs wait when they read, and when they want to be sure that something is stored.
When the NAS is back, the volumes come back by themselves:

1. The agent starts and opens its port. The nodes notice that the old connections are over.
2. Kubernetes attaches every volume again to its node, within about a minute.
3. The node plugin connects the volume and puts it in place of the old one. The file system repairs itself from
   its journal, a list of its latest changes.
4. Kubernetes restarts the container, because its liveness probe fails. The database repairs itself in the same
   way.

**A database normally answers again one to three minutes after the NAS, in the worst case after about eight.**
The time goes into Kubernetes' own waits, which grow with every failure. In our virtual machines, PostgreSQL
still had everything that it had confirmed before the restart, after a planned restart and after a crash of the
NAS.

You do not have to do anything. Do not delete the pod meanwhile, that does not make it faster.

### What can get lost

For your programs, a restart of the NAS is like a crash of the machine on which they run, also if you have
planned it:

- **What a program has stored safely is still there.** To store safely means to wait until the NAS has written
  the data to its disks (`fsync`). PostgreSQL does that for every change that it confirms, and most databases can.
  Some, such as Redis, do not in their standard settings.
- **What a program has written without waiting can be missing,** often without any error message. That is what
  it wrote shortly before the restart and while the NAS was away. `cp` and `tar` for example do not wait: they
  end before everything is on the NAS. Run `sync` in the pod after them. When it has ended **and the NAS has not
  restarted meanwhile**, the files are safe. If the NAS has restarted, copy them again, also if you saw no error:
  `sync` does not report one.

If only the network was away and the NAS went on running, [normally nothing is
lost](#when-the-network-was-cut).

### A planned restart

You can restart the NAS while PostgreSQL is running. **Stop all other programs that write to a volume before,**
because of [what can get lost](#what-can-get-lost). That includes databases of which you do not know whether they
wait for the disk before they confirm a change. For a program in a StatefulSet:

```
kubectl --namespace postgres scale statefulset/postgres --replicas=0
```

When the pod is gone and `agent volumes` shows exactly `detached`, with nothing behind it, everything has reached
the NAS, and you can restart it. When `agent status` shows no error any more, start the program again:

```
kubectl --namespace postgres scale statefulset/postgres --replicas=1
```

Two more things are good to know:

- The NAS may not be able to unmount its own volume cleanly while volumes in it are in use. In our virtual
  machines the file system of the NAS repaired itself from its journal at the next start, without loss. On a
  real NAS this is not proven. If you want to avoid it, stop the databases too.
- Nobody has tested a real power cut. Whether the disks and the SSD cache of the NAS keep everything that a
  database takes for safe is therefore not proven either.

### What your pods need

After a restart of the NAS, a running container still sees the dead disk. Only a restarted container sees the
new one. So **every pod with a volume needs a liveness probe that reads a file of this volume**. When the probe
fails, Kubernetes restarts the container. Without the probe, the pod keeps running and gets errors for every
file.

`pg_isready`, the usual probe for PostgreSQL, is not enough: it still reports success while the disk is dead.
The [PostgreSQL example](installation.md#8-a-postgresql-database) uses this one:

```yaml
livenessProbe:
  exec:
    command: [sh, -c, 'cat "$PGDATA/PG_VERSION"']
  timeoutSeconds: 10
  periodSeconds: 10
  failureThreshold: 3
```

For another program, take a file that always exists on the volume. If a pod has no such probe, delete the pod
after the volume is attached again. Its successor sees the new disk.

### When a pod does not come back

1. **Does the agent run?** Without it, Kubernetes can neither attach nor detach a volume. On the NAS:

   ```
   sudo docker exec ugreen-csi-agent ugreen-csi agent status
   ```

   - `No such container` or `is not running`: Docker has not started it. [Start it](installation.md#start-it).
   - `is restarting`, `cannot reach the agent`, or a line with `FAILED`: look it up in [the
     messages](#messages).

2. **Look at the volume,** at the end of the same output. With [`NOT FENCED`](#not-fenced) or
   [`LOCKED`](#locked-the-nas-could-not-write-to-its-disks), Kubernetes cannot help. With `UNUSABLE`, look up
   the rest of the line [here](#from-the-other-commands-on-the-nas).
3. **Wait** until NAS and agent have run for ten minutes. Then look at the end of `kubectl describe pod` for a
   message, and look it up [here](#when-a-pod-does-not-start-or-end).
4. **Restart the agent's container** if the pod gets `Input/output error` from the volume, but `agent volumes`
   shows it as attached, and no volume at all as [`NOT FENCED`](#not-fenced):
   `sudo docker restart ugreen-csi-agent`. The agent then compares its records with the kernel. If the volume is not
   really attached any more, Kubernetes attaches it again.
5. **Scale the program to zero:**

   ```
   kubectl --namespace postgres scale statefulset/postgres --replicas=0
   kubectl get volumeattachments
   ```

   Repeat the second command until the line with your volume is gone. Then:

   ```
   kubectl --namespace postgres scale statefulset/postgres --replicas=1
   ```

6. **If the line is still there after five minutes,** something keeps Kubernetes from detaching the volume. If the
   pod is still there too, see [the next section](#when-a-pod-does-not-end). Otherwise the reason is at the end of
   `kubectl describe volumeattachment`, or in the log of the node plugin as described there. Do not delete the pod
   or the line by force before that.

Deleting only the pod is often not enough: the new pod usually arrives before Kubernetes has detached the
volume, and gets the data of the old connection.

### When a pod does not end

**A pod with a volume goes only when everything that it has written is on the NAS.** Until then
`kubectl delete pod` and `kubectl drain` wait, and `kubectl get pods` shows the pod as `Terminating`, `Completed`
or `Error`.

Kubernetes does not show the reason. It is only in the log of the node plugin on the node of the pod. Find the node
and its plugin with the first two commands, and put the plugin's name into the third:

```
kubectl --namespace postgres get pods --output wide
kubectl --namespace ugreen-csi get pods --output wide
kubectl --namespace ugreen-csi logs ugreen-csi-node-abcde --container driver --since 10m | grep failed
```

Look for the last line with `NodeUnpublishVolume` and the ID of the volume, or with `NodeUnstageVolume` if the pod is
gone already. The first one can take a minute. The reason is behind `reason=`:

- `not everything has reached the NAS yet`: the NAS or the network is away. Wait. When it is back, the pod goes by
  itself within some minutes. If the NAS has restarted, something [can be missing](#what-can-get-lost).
- `the file system has stopped after an error`, or `something that was written to this volume could not be stored
  and is lost`: waiting does not help. The pod stays until you run [`node
  abandon`](#node-abandon-give-up-what-is-not-written).
- Look up everything else in [the messages](#when-a-pod-does-not-start-or-end).

### Cut the node off on the NAS

If you cannot scale the program to zero, or if that does not help, you can detach the volume on the NAS.
Kubernetes then sees that the volume is not attached, and attaches it again.

**This ends the connection at once, also that of a healthy program.** The program gets errors, and what it has
not [stored safely](#what-can-get-lost) is lost. A database repairs itself at its next start. So do it only if
the volume is dead anyway, or if its node is off. The volume is dead if the pod gets `Input/output error` when
it reads a file of it, as the [liveness probe](#what-your-pods-need) does. Compare the claim in `agent volumes`,
so that you take the right ID:

```
sudo docker exec ugreen-csi-agent ugreen-csi agent detach c49f7492-b056-5a64-bf87-0008eb674168
```

You should see `Volume … is detached.` In our virtual machines the volume was back in the pod after about a
minute.

### When the network was cut

If only the network between NAS and nodes was away, the nodes reconnect by themselves and write what has waited.
Nothing is lost, unless a node was switched off meanwhile or Kubernetes has [detached a volume by
force](#when-kubernetes-detaches-by-force). After more than six to seven minutes, Kubernetes may restart the
database, because its liveness probe waited too long.

## When a node is dead

Kubernetes does not move the volumes of a dead node by itself, because it cannot know whether the node still
writes.

1. Look for the node with `NotReady`: `kubectl get nodes`.
2. **Make sure that the node is really off.** Pull its plug.
3. Tell Kubernetes, with the name of the node:

   ```
   kubectl taint nodes node-2 node.kubernetes.io/out-of-service=nodeshutdown:NoExecute
   ```

   Its pods with volumes now start on other nodes, in our virtual machines after less than a minute. Pods that
   belong to no StatefulSet or Deployment are gone, so create them again.
4. When the node runs again, take the mark away:

   ```
   kubectl taint nodes node-2 node.kubernetes.io/out-of-service=nodeshutdown:NoExecute-
   ```

It also works to delete the pod with `kubectl delete pod NAME --force`. Kubernetes then waits about six minutes
before it detaches the volume. If you have [forbidden to detach by force](#when-kubernetes-detaches-by-force), it
never does, and only the mark helps.

**Set the mark before you delete a dead node from the cluster.** A deleted node cannot get it any more. If you have
forbidden to detach by force, its volumes then stay attached, also after a restart of k3s. In that case look for the
lines with this node in `kubectl get volumeattachments`, and run `kubectl delete volumeattachment NAME` for each.

In all of these cases the agent cuts the node off before another one gets the volume. So a node that was only cut off
from the network cannot damage anything. When it comes back, its old connection is refused, and what it had not
written is lost.

**Never run two machines with the same node name.** For the agent they are one node, and both could write to a
volume. Switch a machine off before another one gets its name.

### When Kubernetes detaches by force

This driver never gives up what is not written yet, but Kubernetes does in one case: a pod has [waited for the
NAS](#when-a-pod-does-not-end) for more than six minutes, and its node is `NotReady`. Kubernetes then detaches the
volume, also if the node still runs. What had not reached the NAS is lost.

**We recommend to [forbid that](installation.md#forbid-kubernetes-to-detach-by-force).** It has a price: the volumes
of a dead node then always wait until you set the mark `out-of-service` from above. That holds for the volumes of
other drivers too.

## When the NAS has trouble

### Not fenced

`agent volumes` shows `NOT FENCED: detaching from node-1, which may still write`, and the pod stays in
`ContainerCreating` elsewhere.

**Cause:** a disk of the NAS does not answer. The agent has cut the node off, but a last write is still on its
way to that disk. As long as this can still arrive, no other node gets the volume. Other volumes go on.

**What to do:** look at the disks in UGOS. When the disk answers again, the agent goes on by itself. If it never
does, restart the NAS. That ends everything that was on its way.

**Do not stop, restart or update the agent's container while this lasts.** It cannot end before the disk
answers. `docker restart` then waits, and so do other Docker commands for this container, such as `docker exec`
and `docker logs`. The volumes in use go on, but until the agent runs again, Kubernetes cannot create, attach or
detach any volume, and `agent volumes` does not work.

If it has happened already, or if the agent has crashed (Docker says `cannot exec in a stopped container`, and
`docker ps` still shows it as running), the way out is the same: when the disk answers again, the agent is back
by itself. In our virtual machines that took a few seconds. If the disk never answers, restart the NAS.

### LOCKED: the NAS could not write to its disks

`agent volumes` shows `LOCKED`, and the pod does not start.

**Cause:** the NAS reported an error when it wrote the volume to its disks. The node believes that its last
writes are safe, but some may be missing. The agent therefore gives the volume to nobody until you have decided.

**What to do:**

1. Look at the disks and at the storage pool in UGOS. As long as a disk is failing, the next writes are at risk
   too.
2. If you have a good backup, restore it to a new volume. That is the safe way.
3. Otherwise unlock the volume. If `agent volumes` still shows it as `attached to` a node, scale its program to zero
   first, and wait for `detached`:

   ```
   sudo docker exec ugreen-csi-agent ugreen-csi agent accept-write-loss c49f7492-b056-5a64-bf87-0008eb674168
   ```

**With this command you accept** that the volume has only what is on the disks of the NAS now. Writes that the
program took for safe may be missing or incomplete. The file system repairs itself at the next start, but it
cannot bring them back. A database may lack rows, or be damaged without saying so. Afterwards, read all of its
data once, for example with a [backup](#a-postgresql-database).

If the file of the volume itself is gone, the command says so. Then the volume can only be deleted.

### The NAS volume is full

The volumes have their space reserved, so programs that use them do not notice. But the agent also has to write
small notes. For that it keeps a spare file of 1 MiB, which it uses up when the NAS volume is full.

- **`free space` has a warning:** no volume can be created or grow, because 5 percent of the NAS volume or 50
  GiB, whichever is larger, always stay free. Delete something, or [volumes that nobody
  needs](#volumes-that-nobody-uses-any-more).
- **`the NAS volume is completely full`:** the spare file is used up too, and volumes cannot be attached or
  detached. Free some space. Kubernetes then repeats what has failed, and the agent creates its spare file
  again.

### A volume with a damaged file system

`the file system is damaged and has to be repaired by hand` means that the automatic check before the mount has
found something that needs a decision. If you have a backup, a new volume and the backup are safer than a
repair.

Nobody has tested this repair on a NAS:

1. Scale the program to zero, and wait until `agent volumes` shows the volume as `detached`.
2. Copy the file of the volume to another place, if you have the space. A repair can make things worse:

   ```
   sudo cp /volume1/ugreen-csi/volumes/c49f7492-b056-5a64-bf87-0008eb674168/data.img /volume1/before-repair.img
   ```

3. Repair it. The program asks before every change:

   ```
   sudo docker exec --interactive --tty ugreen-csi-agent \
     e2fsck -f /volume1/ugreen-csi/volumes/c49f7492-b056-5a64-bf87-0008eb674168/data.img
   ```

4. If it says that it has deleted the journal, make a new one. Without a journal, a restart of the NAS in the
   middle of a write can damage the file system. `tune2fs` belongs to the NAS, not to the container:

   ```
   sudo tune2fs -j /volume1/ugreen-csi/volumes/c49f7492-b056-5a64-bf87-0008eb674168/data.img
   ```

   You should see `Creating journal inode: done`, or that the file system already has one. If the NAS does not know
   the command, copy `data.img` to a Linux computer, run it there, and copy the file back.
5. Start the program again and check its data.

### A volume whose record is damaged

`cannot use the volume's record` means that the agent cannot read the file `volume.json`, in which it notes the
state of the volume. **The data is in the file `data.img` beside it, and is probably intact.** But the agent
does not attach, detach or delete this volume any more. A pod that is using it goes on until it ends or the NAS
restarts.

If the message says `has format version`, use the newer version of the driver again. Otherwise put the data into
a new volume. Nobody has tried these steps as a whole:

1. Scale the program to zero, and wait until its pod is gone. Do not delete it by force: it goes when everything
   that it has written is on the NAS. Then repeat `kubectl describe volumeattachment NAME` until it shows a
   `Detach Error` with `cannot use the volume's record`. Only that says that the node has let go of the volume, an
   `Attach Error` does not. The line in `kubectl get volumeattachments` stays, because the agent cannot detach the
   volume.
2. Take the directory of the volume away from the agent, on the NAS:

   ```
   sudo docker stop ugreen-csi-agent
   sudo mv /volume1/ugreen-csi/volumes/c49f7492-b056-5a64-bf87-0008eb674168 /volume1/damaged-volume
   sudo docker start ugreen-csi-agent
   ```

   `agent volumes` does not show it any more, and the line in the cluster goes away within some minutes. If you
   do not need the data, you are done: delete `/volume1/damaged-volume`.
3. Delete the claim, and create one of the same name with **exactly the size that the old volume had at the
   end**. For the PostgreSQL example, do [this](installation.md#start-again-with-an-empty-database).
4. Scale the program to zero once more, and wait until `agent volumes` shows the new volume as `detached`.
5. Put the old data in the place of the new, with the ID of the new volume behind `volumes/`:

   ```
   sudo mv /volume1/damaged-volume/data.img \
     /volume1/ugreen-csi/volumes/0a7c1f52-3b0e-5d8e-9a44-5f2f6f0f3c11/data.img
   ```

   If there is a file `write-back-failed` in `/volume1/damaged-volume`, read
   [LOCKED](#locked-the-nas-could-not-write-to-its-disks) before: then some writes may be missing.

6. Start the program again and check its data. Then delete `/volume1/damaged-volume`, and the old
   PersistentVolume.

**If you have a copy of `volume.json`,** and the volume has not grown since, it is simpler: after step 1, put
the copy in the place of the damaged file and restart the agent's container. An old copy is good enough.

## node abandon: give up what is not written

The driver **never** gives a volume up by itself while something is not written yet, however long that takes.
Only a person may decide that unwritten data is lost. This command is for that decision. Kubernetes itself can
break this rule [in one case](#when-kubernetes-detaches-by-force), which you can forbid.

**You need it** if [a pod does not end](#when-a-pod-does-not-end) or Kubernetes cannot take a volume off a node, and

- the NAS will never come back, or
- the log of the node plugin says `the file system has stopped after an error` or `something that was written to
  this volume could not be stored and is lost`. Other messages name this command too, but only for the case that
  the NAS never comes back.

**You do not need it** if the NAS is only switched off or restarts, or if the network is broken. Wait: the
volume comes back by itself. If only the network was broken, [normally nothing is
lost](#when-the-network-was-cut). After a restart of the NAS, some of it [can be missing](#what-can-get-lost), but
you do not lose more than with this command.

**Do not use it if the NAS answers and only one of its disks hangs.** The NAS can then still hold old writes of this
node, and store them later over newer ones, after a new pod has started. That can damage files. Wait until the disk
answers. If it does not, restart the NAS: after that, no old write can arrive any more.

**What you accept:** everything that programs on this node have written to the volume, and that has not reached
the NAS yet, is lost for good. That can include things that were written long ago. PostgreSQL confirms a change
only after it has reached the NAS, so confirmed changes are normally not among them. Programs that do not wait
for the disk can lose much more. Pods that still use the volume get errors.

Find the node plugin on the node of the pod:

```
kubectl --namespace ugreen-csi get pods --output wide
```

Then run the command in its container, with the name of that pod in place of `ugreen-csi-node-abcde`:

```
kubectl --namespace ugreen-csi exec --stdin --tty ugreen-csi-node-abcde --container driver -- \
  ugreen-csi node abandon c49f7492-b056-5a64-bf87-0008eb674168
```

It shows the connections and mounts of the volume on this node, and asks for the volume's ID once more. Until
you have typed it, nothing changes. Afterwards you should see `Done. What had not reached the NAS is lost.` You
can repeat the command, also after it was interrupted. A pod that was waiting to end goes by itself now. Delete the
other pods that the command has named, or wait until Kubernetes gives them the volume again.

### When the command cannot start

`failed to exec in container` or `cannot exec in a stopped …` means: the node plugin has ended while it was
waiting for the NAS, for example because it has crashed or was updated. Its last process hangs in the kernel of
the node. Until the NAS answers, Kubernetes can neither start the plugin again nor remove its pod.

**If the NAS comes back, you do not have to do anything.** The process then ends by itself, and Kubernetes
starts the plugin again.

Otherwise delete the pod of the node plugin by force. **This does not give anything up:** what is not written
stays in the memory of the node. A restart of the node would lose it, and you do not need one.

```
kubectl --namespace ugreen-csi delete pod ugreen-csi-node-abcde --force
```

Within seconds Kubernetes starts a new pod beside the old one. Look up its name, and run `node abandon` in it.
What is left of the old pod goes away when you have given up all volumes for which it waits. In our virtual
machines this worked without a restart of the node, after a crash of the plugin and after its pod was deleted.

Do not delete the pod by force as long as `kubectl exec` works. The plugin may just be checking a file system,
and that should not be broken off in the middle.

## Volumes that nobody uses any more

Deleting a claim does not delete its volume. That protects you from mistakes, but such volumes keep their space
until you delete them on the NAS. `agent volumes` shows them as `detached`.

`detached` alone does not mean that nobody needs a volume. The database may just be switched off. Compare with
[the list from the cluster](#which-claim-belongs-to-which-volume): a volume with the status `Released`, or one
that is not in the list at all, belongs to no claim.

### Delete a volume for good

First in the cluster, with the name from the column `NAME` of that list. This deletes only the cluster's note:

```
kubectl delete persistentvolume pvc-0f0e0d0c-1111-2222-3333-444455556666
```

Then on the NAS. **This deletes the data for good:**

```
sudo docker exec --interactive --tty ugreen-csi-agent \
  ugreen-csi agent delete c49f7492-b056-5a64-bf87-0008eb674168
```

It shows the volume and asks for its ID once more. You should see `Volume … is deleted.`

If you want Kubernetes to delete the data together with the claim, set `storageClass.reclaimPolicy` to `Delete`
in the chart's values. That holds for new volumes only, and Kubernetes changes it only in a new StorageClass:
run `kubectl delete storageclass ugreen-csi` before `helm upgrade`. **From then on, whoever deletes a claim or
its namespace deletes the data for good.** `kubectl get persistentvolume` shows in the column `RECLAIM POLICY`
what holds for each volume.

### Use the volumes in a new cluster

The volumes and their data are on the NAS, so a new cluster can use them. We have tested steps 2, 4 and 5 in virtual
machines, after the chart was uninstalled and installed again. One agent serves only one cluster: **the old one has
to be off, or its chart has to be uninstalled.**

1. Give the new nodes access: [change `allowed_clients`](#change-the-settings-of-the-agent).
2. Follow [the installation guide](installation.md#5-give-the-cluster-its-access) from step 5. The file
   `kubernetes-secret.yaml` is still in the agent's directory. Do not run `agent init` again.
3. If `agent volumes` shows a volume as attached to a node of the old cluster, detach it with `agent detach`.
4. Create a PersistentVolume by hand for each volume. Take the ID and the size from `agent volumes`:

   ```yaml
   apiVersion: v1
   kind: PersistentVolume
   metadata:
     name: postgres-data
   spec:
     storageClassName: ugreen-csi
     capacity:
       storage: 10Gi
     accessModes: [ReadWriteOncePod]
     persistentVolumeReclaimPolicy: Retain
     csi:
       driver: ugreen-csi.huenix.de
       fsType: ext4
       volumeHandle: c49f7492-b056-5a64-bf87-0008eb674168
     # The claim that will get this volume, and nobody else.
     claimRef:
       namespace: postgres
       name: postgres
   ```

5. Create the claim with the same name, namespace, size, access mode and StorageClass.
   `kubectl get persistentvolumeclaim` has to show it as `Bound` to your PersistentVolume, before you start the
   program.

**Two PersistentVolumes with the same `volumeHandle` are dangerous.** Never create a second one.

### A PersistentVolume that is marked for deletion

Somebody has run `kubectl delete persistentvolume` for a volume in use. Everything goes on at first, but after the
next restart of the NAS Kubernetes does not attach the volume any more. The mark cannot be taken back. Nobody has
tried these steps:

1. **Look at `RECLAIM POLICY`** in `kubectl get persistentvolume`. If it says `Delete`, the next steps would delete
   the data for good. Change it first, with the name of your PersistentVolume:

   ```
   kubectl patch persistentvolume pvc-0f0e0d0c-1111-2222-3333-444455556666 \
     --patch '{"spec":{"persistentVolumeReclaimPolicy":"Retain"}}'
   ```

2. Write down the ID and the size of the volume from `agent volumes`.
3. Scale the program to zero, and wait until the line in `kubectl get volumeattachments` is gone.
4. Delete the claim, and wait until the PersistentVolume is gone too.
5. Create both again as in steps 4 and 5 [above](#use-the-volumes-in-a-new-cluster), and start the program.

## Make a volume larger

Change the size in the claim. The program goes on meanwhile:

```
kubectl --namespace postgres patch persistentvolumeclaim postgres \
  --patch '{"spec":{"resources":{"requests":{"storage":"20Gi"}}}}'
kubectl --namespace postgres get persistentvolumeclaim postgres
```

Repeat the second command until `CAPACITY` shows the new size. That can take some minutes. Change the size in
your own file too, for example in `my-postgres.yaml`, because a smaller number there is refused later.

A volume can never shrink. For a smaller one, copy the data to a new volume.

## Backups

**A volume on the NAS is no backup.** All volumes lie on one NAS, there are no snapshots, and a deleted volume
is gone. If the NAS itself breaks, an ordinary Linux PC cannot read UGREEN's file systems without changed tools.
So keep backups on another device.

### A PostgreSQL database

This writes all databases and users to a file, while the database goes on. Run it regularly, for example every
night, on a machine that is not the NAS:

```
umask 077
kubectl --namespace postgres exec postgres-0 -- pg_dumpall --username postgres > postgres-backup.sql
grep --count 'PostgreSQL database cluster dump complete' postgres-backup.sql
```

You should see `1`. Otherwise the backup is not complete.

To restore it, start an empty database and [put the file into it](installation.md#put-it-into-the-new-database).
**Try that once before you need it.** A backup that nobody has ever restored is only a hope.

### Any other volume

Stop what writes to the volume. Then copy its files through a pod that has it at `/data`, for example the pod
`first-volume` of the installation guide:

```
kubectl exec first-volume -- tar -cf - -C /data . > first-volume.tar
```

To restore the files into an empty volume:

```
kubectl exec --stdin first-volume -- sh -c 'tar -xf - -C /data && sync' < first-volume.tar
```

`sync` waits until everything [is on the NAS](#what-can-get-lost). If the NAS restarts before the command has ended,
restore the files again, also if you saw no error.

### Copies of the agent's directory

A backup program of the NAS may copy `/volume1/ugreen-csi` too. **For volumes in use, such a copy is no
backup**: the file changes while it is copied. For a volume that is `detached` during the whole copy it is
complete, but nobody has tested to restore one.

Do keep a copy of `agent.toml`, `marker.json`, `kubernetes-secret.yaml` and the directory `tls` in a safe place.
Without `marker.json`, the agent does not start. The last two are the [keys to all
volumes](security.md#the-secret).

The file `volume.json` of a volume changes with every attachment. An old copy can still help if [the file gets
damaged](#a-volume-whose-record-is-damaged), as long as the volume has not grown since.

## Change the settings of the agent

The settings are in `agent.toml` in the agent's directory. The comments in it explain each one. **The agent
reads it only when it starts**, so after every change:

```
sudo docker restart ugreen-csi-agent
sudo docker exec ugreen-csi-agent ugreen-csi agent status
```

Volumes in use keep working. The line `settings` should say `the agent uses what is in agent.toml`. If the file
has a mistake, the agent does not start, and `sudo docker logs --tail 50 ugreen-csi-agent` says where.

**A new node:** add its address to `allowed_clients`, restart the container, and [prepare the
node](installation.md#3-prepare-the-nodes).

**A pod network without masquerading:** in most clusters, k3s too, the traffic of pods leaves with the address
of their node. If yours keeps the addresses of the pods, the agent does not admit the controller, and new claims
stay pending with the message `no connection to the agent on the NAS`. Then add the pod network to
`allowed_clients`, and read [what that means](security.md#when-a-barrier-is-missing).

**`firewall = "external"`** instead of `"managed"`: you protect the ports 4420 and 7420 yourself, for example
with a separate network. Do that **before** the change. When the agent starts, it removes its own firewall
table, and `allowed_clients` has no effect any more. `agent status` then always shows a warning in the line
`firewall`, as a reminder. If the agent's log says that it could not find out whether its table is still there,
remove the table as the message says.

**Another address or port for the volumes** (`storage_address`, `nvme_port`):

1. Scale all programs with volumes to zero, and wait until `agent volumes` shows them all as `detached`.
2. Change `agent.toml`, and the address of the NAS in UGOS. Restart the container.
3. Change `address` in `kubernetes-secret.yaml` too, and [give the file to the
   cluster](installation.md#5-give-the-cluster-its-access) again.
4. Run `helm upgrade` with the new `storage.address` or `storage.nvmePort`. Then restart the controller, because
   it reads the Secret only when it starts:
   `kubectl --namespace ugreen-csi rollout restart deployment/ugreen-csi-controller`.
5. Start the programs again.

**Another `agent_port`:** steps 2 and 3, and the restart of the controller. Volumes in use keep working.

## Updates

### The driver

Read first what has changed. NAS and cluster should have the same version, and nobody has tested a mix, so do
both right after each other. Volumes in use keep working. There may be no way back to an older version, because
it may not understand what the newer one has written.

On the NAS, in the directory of your Compose file and with your version:

```
sed --in-place 's|christianhuening/ugreen-csi:[^ ]*|christianhuening/ugreen-csi:0.1.0-test.14|' compose.yaml
sudo docker compose --file compose.yaml up --detach
sudo docker exec ugreen-csi-agent ugreen-csi agent status
```

On your computer, with the same settings as at the installation, or with your `--values` file:

```
helm upgrade ugreen-csi oci://ghcr.io/christianhuening/charts/ugreen-csi --version 0.1.0-test.14 \
  --namespace ugreen-csi --set storage.address=192.0.2.10
kubectl --namespace ugreen-csi rollout status daemonset/ugreen-csi-node --timeout=15m
kubectl --namespace ugreen-csi rollout status deployment/ugreen-csi-controller --timeout=5m
```

- The new controller can need about 80 seconds before it takes over. New volumes and attachments wait until
  then.
- **If the node pods do not all get the new version,** one node cannot run the plugin, and the others wait for
  it. See [If a node cannot have this](installation.md#if-a-node-cannot-have-this).
- If the NAS is away during the update, a node pod can need up to ten minutes to end. It finishes what it has
  begun.

### UGOS and the Docker app

An update of UGOS usually restarts the NAS, so [the same](#a-planned-restart) applies. Afterwards run
`agent status`. Nobody knows yet whether UGOS always starts the container again after its updates. If
`agent status` finds no container, start it [as at the installation](installation.md#start-it).

Nobody has tried how UGOS repairs or enlarges a storage pool while volumes are in use. Scale the programs to
zero before that.

### Kubernetes and the nodes

The driver needs Kubernetes 1.37 or newer. You can restart or update k3s or the kubelet while the pods run. Only if [a
pod does not end](#when-a-pod-does-not-end), wait for it first, because Kubernetes may otherwise [detach its volume by
force](#when-kubernetes-detaches-by-force). Before you restart the node itself, move its pods away:

```
kubectl drain node-1 --ignore-daemonsets --delete-emptydir-data
kubectl get volumeattachments
```

The first command waits until everything that the pods have written is on the NAS. If it does not end, see [When a
pod does not end](#when-a-pod-does-not-end). **Repeat the second one until no line shows this node with
`ugreen-csi.huenix.de`, and only then restart the node.** Otherwise it can hang while it shuts down, and what is not
written yet is lost. If a line stays, look into the [log of the node plugin](#when-a-pod-does-not-end) on this node.
Pods of a DaemonSet are not moved away: if one has a volume of this driver, stop it yourself.

If the driver's controller ran on this node, the lines stay until it runs on another one, which can take some minutes.
If no other node can run it, they stay for good. Then look into the log of the node plugin, with
`grep NodeUnstageVolume` instead of `grep failed`, and with a time after `--since` that reaches back to before the
drain, such as `2h`. It is enough that the last line of each volume that `agent volumes` shows as attached to this node
says `NodeUnstageVolume succeeded`.

After the restart: `kubectl uncordon node-1`. If the node got a new kernel, look whether its plugin is ready
again (`3/3`). A new kernel can lack [what the driver needs](installation.md#3-prepare-the-nodes).

## Limits

- The smallest volume has 16 MiB. Sizes are rounded up to full MiB.
- One node can have 64 volumes at a time.
- Mount options of a PersistentVolume or StorageClass: only `ro`, `nodev`, `nosuid`, `noexec`, `atime`,
  `noatime`, `relatime`, `strictatime`, `diratime`, `nodiratime` and `commit=<seconds>`.
- Only one agent can use a directory, and only one can run on a NAS. For that it keeps a lock on the file
  `agent.lock`. A second one ends with the exit code 4. Exit code 3 means that the directory is not there or was
  never prepared, for example because the NAS volume is not mounted yet. Docker starts the agent again in both
  cases.
- What version 1 does not do at all is in the [README](../README.md#what-version-1-does-not-do).

## Messages

In this list, `…` stands for the part that differs. Messages often consist of several parts with a colon between
them. Then look for the last part first, because it is the actual cause.

- [When `agent init` refuses](#when-agent-init-refuses)
- [When the agent does not start](#when-the-agent-does-not-start)
- [In `agent status`](#in-agent-status)
- [From the other commands on the NAS](#from-the-other-commands-on-the-nas)
- [When a claim stays pending or does not grow](#when-a-claim-stays-pending-or-does-not-grow)
- [When a pod does not start or end](#when-a-pod-does-not-start-or-end)
- [When a node pod is not ready](#when-a-node-pod-is-not-ready)
- [From `node abandon`](#from-node-abandon)
- [From `helm`](#from-helm)
- [Only in the logs](#only-in-the-logs)
- [Errors of the operating system](#errors-of-the-operating-system)
- [Messages that point to a defect](#messages-that-point-to-a-defect)

### When `agent init` refuses

| Message | Cause | What to do |
|---|---|---|
| … exists, so this directory belongs to an agent already, and nothing was changed. Everything that `agent init` creates is there | The directory was prepared before | Nothing. Go on with starting the agent |
| … exists, so this directory belongs to an agent already, and nothing was changed. But these files are missing: … | Somebody has deleted files of the agent | Bring them back from a backup. If there are no volumes yet, delete the file that the message names and run `agent init` again. For missing certificates, see [Replace the certificates](security.md#replace-the-certificates) |
| … is in use for something else, and nothing was changed | The directory is not empty | Choose a directory that does not exist yet |
| … is already in use for something else | The directory `volumes` in it is not empty, although no agent belongs to it | The same. Do not empty it before you know what is in it |
| there is something with the name …, but the agent needs this name for a file of its own | The directory contains something named `spare` | Move it away and run `agent init` again |
| another `agent run` or `agent init` is working in …, and only one may | The agent runs already in this directory | Nothing, if you have an agent already. Otherwise stop the other one first |
| … is neither an IP address nor a network such as "192.0.2.0/24" | An address behind `--client` is wrong | Write IP addresses, no names |
| … is IPv4 written as IPv6. Write the plain IPv4 address … | An address such as `::ffff:192.0.2.11` | Write it as the message says |
| … can mean two things. Write "…" for the whole network or "…" for one machine | An address such as `192.0.2.11/24` | Choose one of the two |
| cannot create the certificates: … | Unexpected | [Report it](#messages-that-point-to-a-defect) |

The rules for the settings are the same as [for a changed `agent.toml`](#when-the-agent-does-not-start).

### When the agent does not start

Seen in `sudo docker logs --tail 50 ugreen-csi-agent`. Docker starts the container again and again, so the
message repeats until its cause is gone. **Correct it soon:** volumes in use keep working, but meanwhile nobody
[watches the firewall table](security.md#1-the-firewall-table-on-the-nas) that protects them. If the NAS has the
command `nft`, `sudo nft list table inet ugreen_csi_agent` shows whether the table is still there.

| Message | Cause | What to do |
|---|---|---|
| there is no marker in … yet, waiting for the NAS volume | The volume of the NAS is not mounted yet, or the directory was never prepared | Wait a minute after a restart of the NAS |
| … is missing. Is the NAS volume mounted? Only if this directory was never prepared, run `agent init` | As above, but the agent has given up waiting (exit code 3) | If the agent has worked before, **do not run `agent init` again.** `findmnt --mountpoint /volume1` shows nothing if the NAS volume is not mounted. Then look at the storage pool in UGOS. If it is mounted, compare the directory in the Compose file with the one of `agent init` |
| another `agent run` or `agent init` is working in …, and only one may. Stop it first | A second agent for the same directory (exit code 4) | Keep only one container |
| … belongs to the user with the ID …, who could replace the settings and keys of the agent in it | The directory or its `tls` has the wrong owner | Run the `chown` command that the message ends with |
| everybody who may write to … could replace the settings and keys of the agent in it | The directory or its `tls` can be changed by others | Run the `chmod` command that the message ends with |
| … is damaged: … | The file `marker.json` cannot be read as what it should be | Bring it back from [your copy](#copies-of-the-agents-directory) |
| … has the unknown format version … | The directory was written by a newer version | Use the newer version again |
| … `agent.toml`: … | A mistake in the settings. The rest of the message names the line and the entry | Correct it |
| storage_address = "…" is an IPv4 address written as IPv6 | An address such as `::ffff:192.0.2.10` | Write the address that the message names |
| storage_address = "…" cannot be the address of one machine | An address such as `0.0.0.0` | Write the fixed address of the NAS |
| … must not be 0 | A port is 0 | Write the port, usually 4420 for `nvme_port` and 7420 for `agent_port` |
| nvme_port and agent_port are both … | They have to differ | Change one of them |
| allowed_clients is empty, so no node could reach its volumes | No node is allowed | List the addresses of the nodes |
| no entry of allowed_clients has the same IP version as storage_address = "…" | IPv4 and IPv6 are mixed | Use the same kind for the NAS and the nodes |
| the NAS does not have what the agent needs. These checks have failed: … | The lines `check …` above it say more | See [In `agent status`](#in-agent-status) |
| … Put the old storage_address and nvme_port back into agent.toml, start the agent, and detach all volumes before you change them. Or restart the NAS: that ends all attachments | You have changed the address or port while volumes were attached. The first part of the message says `the storage port is still open at …` | One of the two ways in the message. See [Change the settings](#change-the-settings-of-the-agent) |
| the storage port is already open with other settings: … | Another program on the NAS uses the kernel's NVMe target | Stop that program, then restart the NAS |
| … is left over from the check script | `nas-check.sh` was not cleaned up | `sudo bash nas-check.sh cleanup` |
| … belongs to this driver, but this version cannot read the name | A newer version has made attachments | Use the newer version again, or restart the NAS |
| the kernel exports volumes of another agent, with the instance ID … | Another agent, with another directory, was or is active on this NAS | As the message says: keep one of them. To keep the new one, stop the other and restart the NAS |
| cannot apply the firewall table: … | `nft` failed. The rest says why | Look whether the Compose file is unchanged: `privileged: true` and `network_mode: host` |
| the firewall table … was applied, but the kernel shows another one | Other software on the NAS changes firewall tables | Find it. If it is the UGOS firewall, please [tell us](https://github.com/christianhuening/ugreen-csi/issues) |
| … does not contain a certificate: … | A file in `tls` is damaged | Bring it back from a copy, or [replace the certificates](security.md#replace-the-certificates) |
| cannot listen on … for the controller: … | Port 7420 is used by another program, or the NAS does not have this address | Correct the address, or choose another `agent_port` |
| cannot listen on …: … | The socket for the owner's commands cannot be created | Recreate the container. If it stays, report it |
| told to end. Attached volumes keep working without the agent | The container was stopped. This is no error | Nothing |

### In `agent status`

The same checks run when the agent starts. In its log the lines begin with `check`.

| Line and message | Cause | What to do |
|---|---|---|
| `architecture`: this machine is …, but the agent needs an x86-64 model | An ARM model of UGREEN | This NAS cannot be used |
| `kernel`: the kernel is …, but the agent needs … or newer. Update UGOS | An old UGOS | Update UGOS |
| `nvmet`, `nvmet_tcp`: cannot load the kernel module …: … | The container is not privileged, `/lib/modules` is not there, or the firmware lacks the module | Compare with [compose.yaml](../deploy/compose/compose.yaml). If that is unchanged, this NAS or its firmware is not supported |
| `configfs`: cannot mount configfs at …: … | The container is not privileged. `something else covers it` means that the container has another mount there | Compare with [compose.yaml](../deploy/compose/compose.yaml) |
| `volume`: … lies in the container itself and would be lost with it | The directory is not mounted into the container | Mount it at the same path as on the NAS, as in the Compose file |
| `volume`: cannot find out on which volume … lies: … | As above, or the system hides the mount. The rest says `the kernel does not name the mount`, `its mount is not in /proc/self/mountinfo` or `the device has no name` | As above. If the Compose file is unchanged, report it |
| `volume`: … is on a volume with …, but the agent needs ext4 | The NAS volume has btrfs, for example | Use a directory on an ext4 volume |
| `volume`: … is on an ext4 volume without write barriers (`nobarrier`), so a power failure could destroy data that was reported as safe | Somebody has changed the mount options | Mount the volume with `barrier` |
| `volume`, warning: … its mount options do not switch off write barriers, but the complete options cannot be read: … | The kernel does not show all options | Nothing, if you have not changed the options |
| `storage address`: the NAS cannot use the address …: … | The NAS has another address, or the container has no host networking | Give the NAS the fixed address, or correct `storage_address` |
| `firewall`, warning: the agent does not protect …, because agent.toml says firewall = "external" | Your setting | Nothing, if you protect the ports yourself |
| `firewall`: only the allowed clients reach …. Ignored entries of allowed_clients, because they have another IP version than storage_address: … | IPv4 and IPv6 are mixed | Remove these entries, or write the right addresses of these nodes |
| `firewall`: the table … is missing or differs from agent.toml | Something has removed or changed the table. The agent looks every 30 seconds and puts it back | Run `agent status` again after a minute. If the message comes back, look for the program that does it |
| `firewall`: the agent cannot protect …: … | `nft` does not work in the container | As the message says |
| `settings`, warning: agent.toml has changed since the agent started, and the agent still uses the old settings | You have not restarted the container | `sudo docker restart ugreen-csi-agent` |
| `settings`, warning: the agent still uses the settings from its start, but it could not start again: … | The changed file has a mistake | Correct it before the next restart |
| `storage port`: … is closed, so no node reaches its volumes | Something has closed it. The agent looks every 30 seconds and opens it again | Run `agent status` again after a minute |
| `free space`, warning: the NAS volume is too full to create or grow volumes, because … have to stay free | See [The NAS volume is full](#the-nas-volume-is-full) | Free some space |
| `spare file`, warning: … has the name of the agent's spare file, but does not belong to this agent | Something else is named `spare` in the agent's directory | Move it away. The agent then creates its own file |
| `spare file`, warning: … Without this file, volumes cannot be attached or detached when the NAS volume is full | The NAS volume was full. The first part says more | Free some space. The agent creates the file again |
| `spare file`, warning: a disk of the NAS does not answer, so the spare file cannot be checked | See [Not fenced](#not-fenced) | Look at the disks in UGOS |
| the checks have not finished in time. Probably a disk of the NAS does not answer | See [Not fenced](#not-fenced) | Look at the disks in UGOS |
| not everything is as it should be, see above | At least one line says `FAILED` | See that line |

### From the other commands on the NAS

| Message | Cause | What to do |
|---|---|---|
| No such container: ugreen-csi-agent, or container … is not running | This comes from Docker: the agent's container does not run | [Start it](installation.md#start-it) |
| Container … is restarting, wait until the container is running | This comes from Docker too: the agent starts and ends again and again | `sudo docker logs --tail 50 ugreen-csi-agent` says why. See [When the agent does not start](#when-the-agent-does-not-start) |
| cannot exec in a stopped container, or a Docker command for the agent's container never ends | The agent has ended, but a disk of the NAS does not answer | See [Not fenced](#not-fenced) |
| cannot reach the agent at …: … | Right after the start, the agent is still checking the NAS. Otherwise it does not run, or you have not run the command in its container | Try again for half a minute. If the message stays, `sudo docker logs --tail 50 ugreen-csi-agent` says why the agent does not run |
| the agent has not answered in time. It may still be working on it | A disk of the NAS probably does not answer | `agent status` shows what is going on |
| error: … For more information, try '--help' | The command is not written correctly | The line names the part that is wrong |
| … is not a valid ID | You have given another name, for example the one of the PersistentVolume, which begins with `pvc-` | Take the ID from the column `VOLUME` of `agent volumes` |
| there is no volume … | A wrong ID, or the volume is deleted already | Compare with `agent volumes` |
| there is no such volume | The same | The same |
| the volume ID was not repeated, so nothing was deleted | You have typed something else, or `--interactive` is missing behind `docker exec` | Repeat the command |
| the volume belongs to node … and has to be detached first | `agent delete` for a volume that is in use, or that a pod will use again after the restart of the NAS | If nobody needs it, scale the program to zero. Only if the volume belongs to no cluster any more: `agent detach` |
| The same, after `agent accept-write-loss` | The volume is still attached | Scale the program to zero, wait for `detached`, and repeat the command. See [LOCKED](#locked-the-nas-could-not-write-to-its-disks) |
| an earlier operation on the volume has not finished yet | The agent still works on the volume | Repeat the command after a minute. If it stays, see [Not fenced](#not-fenced) |
| the volume is not fenced: a disk of the NAS does not answer, and the node may still write | See [Not fenced](#not-fenced) | Look at the disks in UGOS |
| the NAS reported an error when it wrote volume … to its disks, so the last writes may be lost | See [LOCKED](#locked-the-nas-could-not-write-to-its-disks) | Decide between a backup and `agent accept-write-loss` |
| volume … is not locked, so nothing was changed | `agent accept-write-loss` is not needed here | Nothing |
| cannot use the terminal: … | The output or the input of the command was closed | Repeat the command |

These appear behind `UNUSABLE:` in the list, and also in the cluster when somebody wants to use the volume. The
other volumes are not affected.

| Message | Cause | What to do |
|---|---|---|
| cannot use the volume's data: … | The file `data.img` of the volume `is missing`, `is not a regular file`, `is not in a real directory`, or `has … bytes instead of the recorded …` | Somebody or something has changed the file. The agent never makes a new one. Bring the file back from a copy. If it is missing or has the wrong size, you can also delete the volume. In the other two cases, `agent delete` refuses with the same message until the file itself is in its place again, and not a link |
| cannot use the volume's record: … | The file `volume.json` beside it `is missing`, `cannot be read`, `is damaged`, or `belongs to volume …`. The data itself is probably intact | `agent delete` refuses too. See [A volume whose record is damaged](#a-volume-whose-record-is-damaged) |
| volume.json has format version …, but this agent only knows version … | It was written by a newer version of the driver | Use the newer version again |

### When a claim stays pending or does not grow

Seen at the end of `kubectl describe persistentvolumeclaim NAME`. Kubernetes repeats the request by itself, so
it goes on when the cause is gone.

| Message | Cause | What to do |
|---|---|---|
| no connection to the agent on the NAS: … | The NAS is off, the agent does not run, the address in the Secret is wrong, or a firewall is in between. With `certificate` in the rest: the Secret belongs to another agent | Run `agent status` on the NAS. Is the controller's node in `allowed_clients`? Does the Secret come from this agent? Does your [pod network](#change-the-settings-of-the-agent) keep its addresses? |
| the agent on the NAS has not answered within … seconds | A disk of the NAS does not answer, or a large volume takes long | It goes on by itself. If not, run `agent status` |
| this is not the certificate that `agent init` has created for the controller | The Secret is older than the certificates of the agent | [Give the Secret to the cluster](installation.md#5-give-the-cluster-its-access) again and restart the controller |
| there are too many connections | More than 64 connections to the agent at the same time. Something in your network opens them | Find it. The agent's log names an address |
| the NAS volume is too full: volumes can take only … more bytes, because … have to stay free | See [The NAS volume is full](#the-nas-volume-is-full) | Ask for less, or free some space |
| cannot reserve … bytes: the NAS volume has only … bytes left beside the space that has to stay free | The same, found a moment later | The same |
| cannot store the record in …: the NAS volume is completely full | See [The NAS volume is full](#the-nas-volume-is-full) | Free some space |
| the file system of … cannot reserve space (fallocate). Volumes need ext4 | The directory is not on ext4 | Move to an ext4 volume |
| the file system of … takes no changes any more: … | The file system of the NAS has switched itself to read-only after an error | Look at the storage pool in UGOS |
| mkfs.ext4 failed (…): … | The volume could not be formatted | Read the rest, and look at the disks in UGOS |
| the volume exists already with another size | Two claims cannot get the same volume. Unexpected | Delete the claim and create it again |
| … bytes is not a possible volume size | Smaller than 16 MiB, or larger than ext4 can be | Choose another size |
| a volume cannot have … bytes | The same | The same |
| the volume would have … bytes, which does not fit the request (required: …, limit: …; 0 means none) | The claim has a limit that is below the next full MiB | Use sizes in full MiB |
| a size cannot be negative | A wrong size in the claim | Correct it |
| unknown StorageClass parameter …: this driver has no parameters | Your own StorageClass has `parameters` | Remove them |
| VolumeAttributesClass parameters are not supported | The claim names a VolumeAttributesClass | Remove it |
| raw block volumes are not supported: use volumeMode Filesystem | `volumeMode: Block` | Use `Filesystem` |
| access mode … is not supported: use ReadWriteOncePod or ReadWriteOnce | For example `ReadWriteMany` | Use one of the two, or NFS |
| the access mode is missing or unknown | The same | The same |
| file system … is not supported: use ext4 | Your own StorageClass asks for another file system | Remove `csi.storage.k8s.io/fstype`, or write `ext4` |
| a volume cannot be created from a snapshot or from another volume | The claim has a `dataSource` | Remove it. There are no snapshots and clones |
| topology is not supported | Your own StorageClass has `allowedTopologies` | Remove it |
| the volume is mounted read-only, so its file system cannot grow | The only pod mounts the volume read-only | Mount it for writing once |
| … still has … instead of … bytes | The node does not see the new size yet | Wait. It goes on by itself |
| cannot grow the file system on …: … | `resize2fs` failed on the node | Read the rest. If it speaks of damage, see [A volume with a damaged file system](#a-volume-with-a-damaged-file-system) |

### When a pod does not start or end

If a pod does not start, the message is at the end of `kubectl describe pod NAME`, or in
`kubectl describe volumeattachment`. If a pod does not end, it is only in [the log of the node
plugin](#when-a-pod-does-not-end) on that node, behind `reason=`. If a volume does not leave its node, it is in one of
the last two. Kubernetes repeats these requests too.

| Message | Cause | What to do |
|---|---|---|
| Multi-Attach error for volume … | This comes from Kubernetes: another node still has the volume | If that node is dead, see [When a node is dead](#when-a-node-is-dead). If it lives, see [When a pod does not end](#when-a-pod-does-not-end) |
| the volume is attached to node … | The same. Or the agent still has a note from an old cluster | The same. But waiting does not help if `kubectl get volumeattachments` shows no line for this volume with the node that the message names. The line with the new node and `false` does not count. Make sure that nothing on the named node uses the volume any more, or that the node is off. Then [cut it off on the NAS](#cut-the-node-off-on-the-nas) |
| PersistentVolume … is marked for deletion | Somebody has deleted the PersistentVolume while it was in use | See [A PersistentVolume that is marked for deletion](#a-persistentvolume-that-is-marked-for-deletion) |
| CSINode … does not contain driver ugreen-csi.huenix.de | The node plugin does not run on this node. Normal for a moment after its start | If it stays, see [When a node pod is not ready](#when-a-node-pod-is-not-ready) |
| the agent attaches no volumes at the moment: … | `it is just starting`, `the firewall table is not in place`, or it cannot be read | Wait a minute. If it stays, run `agent status` on the NAS |
| the fence could not run: … or the fence has failed: … | The agent could not cut the old node off. It tries again with every request, and no other node gets the volume before it has worked | Read the rest. If it stays, restart the NAS, which ends all connections |
| the volume is not fenced: … | See [Not fenced](#not-fenced) | Look at the disks in UGOS |
| the NAS reported an error when it wrote volume … to its disks | See [LOCKED](#locked-the-nas-could-not-write-to-its-disks) | Decide between a backup and `agent accept-write-loss` |
| cannot use the volume's data: … or cannot use the volume's record: … | See [the table above](#from-the-other-commands-on-the-nas) | The same |
| read-only attachments are not supported | The PersistentVolume has `readOnly: true` | Remove it there. A pod can mount the volume read-only |
| this node cannot take volumes at the moment: … | The node lacks something | See [When a node pod is not ready](#when-a-node-pod-is-not-ready) |
| the disk is gone, most likely because the NAS has restarted | This is normal after a restart of the NAS, for some minutes | Wait. If it stays, see [When a pod does not come back](#when-a-pod-does-not-come-back). A volume that has only moved to another node can show it too |
| this call comes late: the node already has a newer attachment of the volume than … | A request from before the last attachment. Normal for a moment | Wait |
| another call for the volume … is still running | Kubernetes has repeated its request, and the first one still runs, for example a check of a large file system | Wait |
| … of … has not finished in time and is still running | The NAS does not answer | Wait for the NAS |
| cannot connect to … at …: … | The node does not reach the NAS on port 4420, or the attachment is old | Is the node in `allowed_clients`? Does `agent status` show the port as open? Otherwise see [When a pod does not come back](#when-a-pod-does-not-come-back) |
| the connection to … was lost as soon as it was made | The network, or the NAS is just restarting | Wait. If it stays, look at the network |
| another connection of the volume is in the way: … | An older connection is still being ended | Wait up to some minutes |
| the connection is still being deleted: … | The same, while the NAS does not answer | Wait |
| no disk with the ID … has appeared for … | The connection works, but the disk has not appeared yet | Wait. If it stays, see [When a pod does not come back](#when-a-pod-does-not-come-back) |
| the volume is attached at … port …, but the node plugin was started for a NAS at … port … | `storage.address` or `storage.nvmePort` of the chart differs from `agent.toml` | Use the same values in both places |
| only one pod may use this volume, and it is already mounted at … | A second pod wants a `ReadWriteOncePod` volume | Use the volume in one pod only |
| the file system is damaged and has to be repaired by hand: … | See [A volume with a damaged file system](#a-volume-with-a-damaged-file-system) | Restore a backup, or repair it |
| the check of … did not work: … | `e2fsck` could not do its work, for example because the connection broke | Wait. If it stays, read the rest |
| the disk has no ext4 file system. The NAS formats every volume when it creates it, so its content is damaged or was replaced | The start of the volume is overwritten or damaged | Restore a backup to a new volume. The driver never formats a disk again |
| the file system has stopped after an error. It can still be read, but nothing reaches the NAS any more | ext4 on the node has found an error, or a write has failed | Copy what you still need. Then scale the program to zero and run [`node abandon`](#node-abandon-give-up-what-is-not-written). The next start checks and repairs the file system |
| not everything has reached the NAS yet: … | A pod has ended while the NAS or the network is away, and [waits](#when-a-pod-does-not-end) | Wait for the NAS. If it does not restart, everything arrives then. Only if it never comes back: [`node abandon`](#node-abandon-give-up-what-is-not-written) |
| cannot set the time limit for requests to …: … | `node abandon` was interrupted and has left a short time limit, and the NAS does not answer just now | Wait. The driver tries it again with every call |
| something that was written to this volume could not be stored and is lost: … | The NAS has refused a write. Waiting does not bring it back | Look at the disks in UGOS. Then run [`node abandon`](#node-abandon-give-up-what-is-not-written), and check the data. After a restart of the NAS, the volume comes back without this command, and only a warning in the node plugin's log still tells of the loss |
| something on this node still has the volume mounted, for example a monitoring pod, or an earlier unmount is still waiting for the NAS: … | A program outside of the pod holds the file system, or the NAS does not answer | If the NAS is away, wait for it. Otherwise end the program. It is often a pod that has the whole disk of the node mounted |
| the mount option … is not supported, only … | A mount option of the PersistentVolume or the StorageClass | See [Limits](#limits) |
| the volume mount group … is not the number of a group | A wrong `fsGroup` | Correct it |
| the disk that is mounted at … does not belong to this volume | Something else was mounted by hand at the place of the volume | Remove that mount on the node |

### When a node pod is not ready

Seen in `kubectl --namespace ugreen-csi logs POD --container driver`, behind `this node cannot take volumes:`.
The plugin looks again regularly. When it finds everything, it says `this node can take volumes`.

| Message | Cause | What to do |
|---|---|---|
| the kernel is …, but the node plugin needs … or newer | An old kernel | Update the node, or [leave it out](installation.md#if-a-node-cannot-have-this) |
| /sys/module/nvme_core/parameters/multipath does not exist | `nvme_tcp` is not loaded, or the kernel has no NVMe multipath | [Prepare the node](installation.md#3-prepare-the-nodes) |
| NVMe multipath is switched off | A parameter of the kernel | Remove `nvme_core.multipath=N` from the kernel's parameters and [restart the node](#kubernetes-and-the-nodes) |
| /dev/nvme-fabrics does not exist. Load the kernel module nvme_tcp when the node starts | The module is not loaded | [Load it at every start](installation.md#load-the-module-at-every-start) |
| the firewall table … that keeps pods away from the NAS cannot be applied: … | The node's kernel has no nftables, or refuses it | Look for the module `nf_tables` on the node |
| the firewall table … does not look as it should right after it was applied | Other software on the node changes firewall tables | Find it |
| the kubelet's directory cannot be used: … | `kubeletDirectory` in the chart's values is wrong | [Find the right one](installation.md#find-the-kubelets-directory) |
| mounts below … would not reach the pods | The same, or the chart was changed | The same |
| the first check has not ended yet | The plugin has just started | Wait |
| … is not an IP address, … is an IPv4 address written as IPv6, or … cannot be the address of one machine | `storage.address` in the chart's values is wrong | Write the fixed address of the NAS |

### From `node abandon`

| Message | Cause | What to do |
|---|---|---|
| failed to exec in container, or cannot exec in a stopped … | The node plugin has ended while it was waiting for the NAS | See [When the command cannot start](#when-the-command-cannot-start) |
| The volume … is not on this node. There is nothing to give up | The wrong node, or it is done already | Look for the node with `kubectl get volumeattachments` |
| this is not the ID of the volume, so nothing was changed | You have typed something else | Repeat the command |
| the node has connected or mounted the volume again while this command waited for the answer, so nothing was changed | The volume has come back meanwhile | Run it again only if you still need it |
| … Run the command again to go on waiting | The kernel needs long to end the connection | Do that |
| Left … alone, because a new disk is mounted there by now | The volume was repaired meanwhile. This is no error | Nothing |
| The pods named above now get errors from the volume | They still have the dead disk | Delete these pods |
| cannot open the records of the node plugin in …: … | The command does not run in the container `driver` | Add `--container driver` |

### From `helm`

| Message | Cause | What to do |
|---|---|---|
| chart requires kubeVersion: >=1.37.0-0 which is incompatible with Kubernetes … | Your Kubernetes is too old | Update the cluster |
| values don't meet the specifications of the schema(s) … | A value has a wrong name or form, or `storage.address` is missing. The lines below it name the value | Correct it |

### Only in the logs

These are warnings, or say what the program does. The agent's log is on the NAS, the others are in the cluster.

| Message | What it means |
|---|---|
| … was missing or changed. The agent has put it back | Something had removed the agent's firewall table or closed its port. If it happens often, look for the program that does it. If it was the storage port, and pods now get `Input/output error`, see step 4 of [When a pod does not come back](#when-a-pod-does-not-come-back) |
| … is in place now | The agent has applied its firewall table or opened its port at its start. This is normal |
| no volume can be attached until this is solved: … | The agent cannot protect its ports. Afterwards it says `volumes can be attached again` |
| removed the agent's own firewall table …, because agent.toml says firewall = "external" | What you wanted |
| cannot find out whether the agent's own firewall table is still there from earlier settings: … | Remove the table with the command that the message names. Otherwise new nodes do not reach the ports |
| more than … connections to the agent's API, the last one from … | Something in your network opens many connections. The controller keeps its place |
| refused a call with another certificate | Somebody has called the agent with a certificate of the same authority that is not the controller's |
| volume … loses node …: … | The agent has found an attachment that is not complete, for example after a restart of the NAS. Kubernetes attaches the volume again |
| removing the export …, which belongs to no attachment | The agent cleans up after an interruption |
| volume … is not fenced yet, a disk of the NAS hangs | See [Not fenced](#not-fenced) |
| volume … has lost a part of its reserved space: … | The file of the volume was copied or changed. The volume works, but can meet a full NAS volume. Free some space |
| the node is cut off, but its last writes may be lost: … | See [LOCKED](#locked-the-nas-could-not-write-to-its-disks) |
| cannot write … back to the disk, so its last writes may be lost: … | The same |
| volume …: the owner has accepted that writes may be lost | Somebody has run `agent accept-write-loss` |
| cannot remove everything that interrupted calls have left: … | Old remains take some space in the agent's directory. The agent tries again at its next start |
| cannot raise the limit of open files: … | Harmless with fewer than some hundred volumes |
| the agent cannot read the record of a volume, so it is listed without a node | One volume is `UNUSABLE`, see `agent volumes` |
| … failed | A call of Kubernetes has failed. `reason=` in the same line is one of the messages above |
| the firewall table … was missing or different and has been applied | The node plugin has repaired its table |
| the check has repaired errors in the file system: … | The check before the mount has changed the file system of a volume, for example after `node abandon`. If the rest says only `recovering journal` and a number of files, nothing was wrong. Otherwise files can be missing, so check the data of this volume |
| the disk is gone. Whatever had not reached the NAS before that is lost, or the disk has disappeared while it was written back: … | The connection was already over. This is normal after a restart of the NAS. See [What can get lost](#what-can-get-lost) |
| waiting for the work on this volume before the end | The node plugin was told to end, and finishes a volume first |
| cannot wait for the running work: … | The node plugin was told to end and could not wait. The next one continues |

### Errors of the operating system

Many messages have the form `cannot … <file>: <reason>`, for example `cannot read`, `cannot write`,
`cannot open`, `cannot create`, `cannot remove`, `cannot rename`, `cannot list`, `cannot look at`,
`cannot resolve`, `cannot lock`, `cannot sync`, `cannot store the record in`, `cannot reserve space for`,
`cannot set the size of`, `cannot change the mode of`, `cannot read the free space of`, `cannot mount … at`,
`cannot show … at`, `cannot unmount`, `cannot set the group of`, `cannot write back`,
`cannot use the backing file` or `cannot serve on`. If the file is below `/sys/kernel/config`, the action is a
step in the kernel's NVMe target, for example `cannot allow the host of`. The kernel has refused something, and
the reason is at the end:

| Reason | What to do |
|---|---|
| Input/output error | A disk has failed, or the connection to the NAS has broken. Look at the disks in UGOS. After a restart of the NAS it goes away by itself |
| No space left on device | Free some space, on the NAS or on the node, wherever the file is |
| Read-only file system | The file system has stopped after an error. If the agent says it, look at the storage pool in UGOS. If a program in a pod says it, and the pod does not mount the volume read-only on purpose, the file system of the volume has stopped on the node: scale the program to zero, look [why the pod does not end](#when-a-pod-does-not-end), and run `node abandon` |
| Permission denied, Operation not permitted | The container is not privileged. Compare with [compose.yaml](../deploy/compose/compose.yaml), or install the chart again |
| No such file or directory | The agent's directory is not mounted into the container, or somebody has deleted something in it |
| Device or resource busy | Something else uses it. Usually it goes away by itself |

`cannot start …` or `cannot read the result of …` with the name of a program, and `nft … failed: …`, mean the
same for a program that the driver uses.

### Messages that point to a defect

You should never see these. If one stays, please [report
it](https://github.com/christianhuening/ugreen-csi/issues) with the lines before it. You can restart the agent's
container and the controller's pod at any time, unless a volume is [not fenced](#not-fenced). Restart a pod of
the node plugin only while the NAS answers. Otherwise it can [hang](#when-the-command-cannot-start).

- **The driver has crashed or lost track:** `the agent has crashed`,
  `the agent does not get any calls any more`, `the operation has crashed`, `the work was broken off`,
  `it is not known what has become of volume`, `cannot watch for signals`, `cannot read the boot ID of the NAS`,
  `cannot serve the controller`, `cannot use the agent's answer`, `no process ID`,
  `process … has not finished in time and is still running`.
- **The kernel shows something else than the driver has set:** `the kernel has … instead of …`,
  `… is … instead of …`, `the storage port is closed`, `… has several disks`, `… is no longer the disk of …`,
  `unknown state … of an NVMe controller`, `unknown answer … about …`, `… has no usable value`,
  `… was mounted at …, but it is not on top there`, `something new has been mounted at … in the meantime`,
  `the disk there is … instead of …`, `cannot understand … in /proc/self/mountinfo`,
  `cannot tell which mount at … is visible`, `the mount of … is unknown`, `… has no ext4`,
  `the superblock has no valid block size`, `too many levels of directories`, `… is not a device number`.
- **Kubernetes has sent something that it never should:** `the name is missing`, `the volume ID is missing` and
  other messages with `is missing`, `… is not the name of a Kubernetes node`, `… is not an absolute path`,
  `… is not a complete path`, `the directory above … does not exist`, `the volume is not mounted at …`,
  `nothing is mounted there`, `the number of entries cannot be negative`, `… is not a token of this driver`,
  `the connection data has no …`, `the connection data has an invalid …`,
  `the connection data contradicts itself`, `the connection data belongs to the volume … and not to …`,
  `… does not belong to this driver`, `… belongs to this driver but does not name the export of a volume`.
- **The chart or the container was changed:** `the options of ugreen-csi node are missing`,
  `… must contain an IP address and a port`, `cannot use the certificates in …`. The last two mean that the
  Secret was changed: [give it to the cluster](installation.md#5-give-the-cluster-its-access) again.
