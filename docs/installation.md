# Installation

This guide leads from an empty cluster to a PostgreSQL database on your UGREEN NAS. Take the steps in order.
After each command it says what you should see. If you see something else, look it up in [the table of
messages](operations.md#messages).

Unofficial project. Not affiliated with UGREEN.

**Nothing here has run on a real UGREEN NAS yet, only in virtual machines.** Do not store data that you cannot
lose. If you try it on a NAS, please [tell us](https://github.com/christianhuening/ugreen-csi/issues) how far
you got, also if everything worked.

## The words in this guide

- **Volume:** a disk that lies as one large file on the NAS.
- **Node:** a machine of your Kubernetes cluster.
- **Agent:** the container on the NAS that manages the volumes.
- **Controller:** the one pod in the cluster that talks to the agent.
- **Node plugin:** the pod on every node that connects and mounts the volumes.
- **Claim:** short for PersistentVolumeClaim, the Kubernetes object with which a pod asks for a volume.

The commands run in one of three places:

- **on the NAS**, over SSH, with an account that may use `sudo`,
- **on every node**, also over SSH,
- **on your computer**, which needs the programs `kubectl`, `helm`, `ssh`, `scp`, `curl` and `openssl`.

Stay in the same directory in each place, because later commands use the files of earlier ones. On the NAS that has
to be the one in which you are after the login: `scp` looks for the files there.

In the examples, the NAS has the address 192.0.2.10 and the account `admin`, and the nodes have 192.0.2.11 and
192.0.2.12. Use your own values. Everything else works as it is printed.

## 1. Check the NAS

Follow [Checking your NAS](nas-check.md). Its step 1 changes nothing, takes a minute, and says whether your NAS
has what the driver needs. Do not go on with a `FAIL`.

Step 2 there is worth its time too: it shows with a throwaway disk whether your NAS can really serve one. Run
`sudo bash nas-check.sh cleanup` afterwards. The agent does not start while something of this check is left.

## 2. Choose a version

There is no release yet. There are test versions with the name `0.1.0-test.<number>`. Take the one with the
highest number. You find it in either of these places:

- [the list of the container image's
  versions](https://github.com/christianhuening/ugreen-csi/pkgs/container/ugreen-csi),
- the summary of the newest green run of [`ci` on the branch
  `main`](https://github.com/christianhuening/ugreen-csi/actions/workflows/ci.yml?query=branch%3Amain).

A published version never changes. Every version has a container image and a Helm chart, and they belong
together. So **use the same version in three places**: in the command `agent init`, in the Compose file and for
the chart.

In this guide the version is `0.1.0-test.19`. That is only an example. Replace it with yours.

**Do not use a version before `0.1.0-test.14`.** With an older one, data can get lost when k3s or the kubelet restarts
while a pod ends.

## 3. Prepare the nodes

Every node needs

- Kubernetes 1.37 or newer,
- Linux 6.10 or newer,
- the kernel module `nvme_tcp`, with which Linux uses disks over the network,
- NVMe multipath in its kernel. It is an option from the time when the kernel was built, so you cannot add it
  later.

Nothing else has to be installed, also not `nvme-cli`.

First look at your nodes, on your computer:

<!-- test: node-overview on workstation -->
```
kubectl get nodes --output wide
```

`VERSION` has to be `v1.37` or higher, and `KERNEL-VERSION` 6.10 or higher. `INTERNAL-IP` is the address that
you need in step 4. If a node has several, take the one with which it reaches the NAS.

Then run this on every node:

<!-- test: node-kernel on node -->
```
sudo modprobe nvme_tcp
cat /sys/module/nvme_core/parameters/multipath
```

You should see nothing but a `Y`.

- `Module nvme_tcp not found`: this kernel does not have the module.
- `No such file or directory`: this kernel has no NVMe multipath.
- `N`: multipath is switched off. Remove `nvme_core.multipath=N` from the kernel's parameters and restart the
  node.

This is what we found in the kernels of some systems for ARM computers, in December 2026. We looked into the
packages and have not tried them on a machine:

| System | `nvme_tcp` | Multipath | Can use the driver |
|---|---|---|---|
| Debian 13, Debian's own kernel | yes | yes | yes |
| NixOS, its standard kernel | yes | yes | yes |
| Raspberry Pi OS, kernel 6.12 and 6.18 | no | no | **no** |
| Ubuntu 26.04 for the Raspberry Pi | yes | no | **no** |
| Ubuntu 24.04 for the Raspberry Pi | not checked | not checked | **no**, its kernel 6.8 is too old |

On a Raspberry Pi with Raspberry Pi OS you therefore need another system, or a kernel that you [build
yourself](https://www.raspberrypi.com/documentation/computers/linux_kernel.html) with `CONFIG_NVME_TCP=m` and
`CONFIG_NVME_MULTIPATH=y`. We have tried neither. If only some of your nodes are like this, [leave them
out](#if-a-node-cannot-have-this).

### Load the module at every start

On every node:

<!-- test: node-start on node -->
```
echo nvme_tcp | sudo tee /etc/modules-load.d/ugreen-csi.conf
```

You should see `nvme_tcp`. This works on Debian, Ubuntu and most other systems. On NixOS, write
`boot.kernelModules = [ "nvme_tcp" ];` into the configuration instead.

### Find the kubelet's directory

The kubelet is the program that starts the pods on a node. The driver has to know where it keeps its files:

| Kubernetes | Directory |
|---|---|
| k3s, kubeadm and most others | `/var/lib/kubelet`. You do not have to set it |
| k0s | `/var/lib/k0s/kubelet` |
| MicroK8s | `/var/snap/microk8s/common/var/lib/kubelet` |

You need the second or third one in [step 6](#6-install-the-chart). To check it, look into the directory on a
node:

<!-- test: node-kubelet on node -->
```
sudo ls /var/lib/kubelet
```

You should see `pods`, `plugins` and some more names.

### Forbid Kubernetes to detach by force

This is optional, but we recommend it. Kubernetes can [give up what a node has not written
yet](operations.md#when-kubernetes-detaches-by-force), if the node is `NotReady` at the wrong moment. One option
forbids that, for all volumes in the cluster. The price: the volumes of a dead node then never move to another node
before you have [marked the dead one by hand](operations.md#when-a-node-is-dead).

With k3s, create the directory `/etc/rancher/k3s/config.yaml.d` on every node with the role `control-plane`, and write
this into the file `ugreen-csi.yaml` in it. **Do not do that on the other nodes: k3s does not start there with this
file.**

```yaml
kube-controller-manager-arg+:
  - disable-force-detach-on-timeout=true
```

Then restart k3s on this node, and see whether it uses the option:

<!-- not tested: optional, and tried by hand in a virtual machine -->
```
sudo systemctl restart k3s
sudo journalctl --unit k3s | grep --only-matching 'disable-force-detach-on-timeout=true'
```

You should see `disable-force-detach-on-timeout=true`. If you see nothing, k3s has not read the file. Compare its name
and its directory.

In other clusters, give the program `kube-controller-manager` the option `--disable-force-detach-on-timeout=true`.

## 4. Start the agent on the NAS

### Choose a directory

The volumes need a directory of their own, directly on a volume of the NAS, for example `/volume1/ugreen-csi`.
Do not use a shared folder. The volume has to be ext4. Look on the NAS:

<!-- test: nas-volume on nas -->
```
findmnt --target /volume1 --output TARGET,FSTYPE
```

You should see `/volume1` and `ext4`.

If you want another volume, write for example `/volume2/ugreen-csi` everywhere below, also in the Compose file.

### Prepare it

This creates the directory with the settings and the certificates. Do it only once. Give `--client` once for
every node of the cluster, also for nodes that cannot use volumes, because the controller may run there. Only
these addresses will reach the volumes:

<!-- test: agent-init on nas -->
```
sudo docker run --rm --network host --volume /volume1/ugreen-csi:/volume1/ugreen-csi \
  ghcr.io/christianhuening/ugreen-csi:0.1.0-test.19 agent init --directory /volume1/ugreen-csi \
  --storage-address 192.0.2.10 --client 192.0.2.11 --client 192.0.2.12
```

You should see that `/volume1/ugreen-csi` is ready, and where the settings and the file for the cluster are.

The address of the NAS has to stay the same for ever. Give the NAS a fixed address in UGOS or in your router.
You can [add nodes later](operations.md#change-the-settings-of-the-agent).

### Start it

Download the Compose file to the NAS:

<!-- test: compose-download on nas -->
```
curl --fail --remote-name https://raw.githubusercontent.com/christianhuening/ugreen-csi/main/deploy/compose/compose.yaml
```

Put your version into it:

<!-- test: compose-version on nas -->
```
sed --in-place 's|christianhuening/ugreen-csi:[^ ]*|christianhuening/ugreen-csi:0.1.0-test.19|' compose.yaml
grep image: compose.yaml
```

You should see your version behind `image:`. If your directory is not `/volume1/ugreen-csi`, change it behind
`x-directory:` too. Then start the agent:

<!-- test: agent-start on nas -->
```
sudo docker compose --file compose.yaml up --detach
```

You should see that the container `ugreen-csi-agent` has started. From now on, Docker starts it again after
every restart of the NAS.

**UGREEN's Docker app** may be able to start the same file as a project, for example if your NAS does not know
the command `docker compose`. Nobody has tried that yet. It may refuse the line `x-directory`. In that case
write the directory itself in place of each `*directory`, and remove
`x-directory: &directory /volume1/ugreen-csi`. Use either the app or the command, not both.

### See whether it works

<!-- test: agent-status on nas -->
```
sudo docker exec ugreen-csi-agent ugreen-csi agent status
```

You should see something like this. Every line starts with `ok`:

```text
ugreen-csi agent 0.1.0, instance e47b4eb1-157e-41da-83dd-364632e93286

ok       architecture     x86_64
ok       kernel           6.18.15
ok       nvmet            loaded
ok       nvmet_tcp        loaded
ok       configfs         mounted at /sys/kernel/config
ok       volume           /volume1/ugreen-csi is on ext4 with write barriers
ok       storage address  192.0.2.10
ok       firewall         only the allowed clients reach ports 4420 and 7420 of 192.0.2.10
ok       settings         the agent uses what is in agent.toml
ok       storage port     open at 192.0.2.10:4420
ok       free space       volumes can take 47 GiB more
ok       spare file       volumes can be attached and detached even when the NAS volume is full

The NAS volume has 97.0 GiB free of 97.9 GiB.

There are no volumes.
```

A test version calls itself `0.1.0` here, without its number.

- `FAILED`: the text behind it says what to do.
- `cannot reach the agent`: right after its start, the agent is still checking the NAS. Try again for half a
  minute. If the message stays, the agent does not run, and `sudo docker logs --tail 50 ugreen-csi-agent` says
  why.

**If the UGOS firewall is on**, it may need a rule that lets your nodes reach the TCP ports 4420 and 7420.
Whether it does is one of the things that nobody has tried on a NAS.

## 5. Give the cluster its access

`agent init` has written a Kubernetes Secret with an address and a certificate. **Whoever has this file can read
and delete all volumes**, so do not leave copies of it anywhere.

On the NAS, make a copy that your account may read:

<!-- test: secret-copy on nas -->
```
sudo install --owner "$(id --user)" --mode 600 /volume1/ugreen-csi/kubernetes-secret.yaml kubernetes-secret.yaml
```

On your computer, fetch it, give it to the cluster, and delete both copies:

<!-- test: secret-apply on workstation -->
```
scp admin@192.0.2.10:kubernetes-secret.yaml .
kubectl create namespace ugreen-csi
kubectl label namespace ugreen-csi pod-security.kubernetes.io/enforce=privileged
kubectl --namespace ugreen-csi apply --filename kubernetes-secret.yaml
rm kubernetes-secret.yaml
ssh admin@192.0.2.10 rm kubernetes-secret.yaml
```

You should see `secret/ugreen-csi-agent created`.

The label allows privileged pods in this namespace. Some clusters refuse the node plugin without it. In the
others it does no harm. [Security](security.md#what-the-node-plugin-may-do) says why the plugin needs this.

## 6. Install the chart

On your computer:

<!-- test: chart-install on workstation -->
```
helm install ugreen-csi oci://ghcr.io/christianhuening/charts/ugreen-csi --version 0.1.0-test.19 \
  --namespace ugreen-csi --set storage.address=192.0.2.10
```

You should see `STATUS: deployed` and some notes.

On k0s or MicroK8s, add the kubelet's directory from step 3, for example
`--set kubeletDirectory=/var/lib/k0s/kubelet`. All other settings are explained in
[values.yaml](../deploy/helm/ugreen-csi/values.yaml). If you use some, write them into a file of your own and
give it to `helm` with `--values`. You need the same file again for every update.

Wait until everything runs:

<!-- test: chart-ready on workstation -->
```
kubectl --namespace ugreen-csi rollout status deployment/ugreen-csi-controller --timeout=5m
kubectl --namespace ugreen-csi rollout status daemonset/ugreen-csi-node --timeout=5m
kubectl --namespace ugreen-csi get pods
```

You should see one pod `ugreen-csi-controller-…` with `5/5` and one pod `ugreen-csi-node-…` with `3/3` for every
node.

- **A node pod stays at `2/3`:** this node lacks something. The log of the pod says what:
  `kubectl --namespace ugreen-csi logs POD --container driver`, with the name of the pod in place of `POD`. The
  pod becomes ready by itself when the node has it.
- **A node pod stays at `ContainerCreating`:** the [kubelet's directory](#find-the-kubelets-directory) is wrong.
  `kubectl --namespace ugreen-csi describe pod POD` names the path that does not exist.
- **The controller stays at `ContainerCreating`:** the Secret from step 5 is missing.
- **There are no node pods:** the label from step 5 is missing.

### If a node cannot have this

Leave the node out. Otherwise its pod never becomes ready, and later updates stop there **for all nodes**,
because Kubernetes updates one node pod at a time and waits for each. `helm upgrade` does not tell you.

Write this into a file `my-values.yaml`, with the names from `kubectl get nodes`:

```yaml
node:
  affinity:
    nodeAffinity:
      requiredDuringSchedulingIgnoredDuringExecution:
        nodeSelectorTerms:
          - matchExpressions:
              - key: kubernetes.io/hostname
                operator: NotIn
                values: [node-3, node-4]
```

and add `--values my-values.yaml` to `helm install`, or run this if the chart is installed already:

<!-- test: chart-leave-out on workstation -->
```
helm upgrade ugreen-csi oci://ghcr.io/christianhuening/charts/ugreen-csi --version 0.1.0-test.19 \
  --namespace ugreen-csi --set storage.address=192.0.2.10 --values my-values.yaml
```

Kubernetes then starts no pods with volumes of this driver on these nodes. Pods with such volumes that run there
already have to be moved away first. The driver does not protect the NAS from the pods on these nodes, see
[Security](security.md#2-the-firewall-table-on-every-node).

## 7. The first volume

Create a claim for 1 GiB and a pod that uses it, on your computer:

<!-- test: first-volume on workstation -->
```
cat > first-volume.yaml <<'EOF_FILE'
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: first-volume
spec:
  storageClassName: ugreen-csi
  # Only one pod at a time can use the volume.
  accessModes: [ReadWriteOncePod]
  resources:
    requests:
      storage: 1Gi
---
apiVersion: v1
kind: Pod
metadata:
  name: first-volume
spec:
  terminationGracePeriodSeconds: 1
  containers:
    - name: shell
      image: docker.io/library/busybox:1.37
      command: [sleep, infinity]
      volumeMounts:
        - name: data
          mountPath: /data
  volumes:
    - name: data
      persistentVolumeClaim:
        claimName: first-volume
EOF_FILE
kubectl apply --filename first-volume.yaml
kubectl wait pod/first-volume --for=condition=Ready --timeout=5m
```

You should see `pod/first-volume condition met`. If not, `kubectl describe pod first-volume` and
`kubectl describe persistentvolumeclaim first-volume` say why, at the end of their output.

### See that it really works

Is it a disk of the NAS? Write something and look:

<!-- test: first-volume-write on workstation -->
```
kubectl exec first-volume -- sh -c 'date > /data/written && sync && cat /data/written'
kubectl exec first-volume -- df -h /data
```

You should see the time, and a disk with a name such as `/dev/nvme0n1` and a little less than 1 GiB.

Does the NAS know it? Ask the agent, on the NAS:

<!-- test: first-volume-list on nas -->
```
sudo docker exec ugreen-csi-agent ugreen-csi agent volumes
```

You should see one line, with your claim and the node of the pod:

```text
VOLUME                                SIZE     CLAIM                 AGE  STATE
c49f7492-b056-5a64-bf87-0008eb674168  1.0 GiB  default/first-volume  2m   attached to node-1
```

Does the data survive the pod? Delete the pod and start it again:

<!-- test: first-volume-again on workstation -->
```
kubectl delete pod first-volume
kubectl apply --filename first-volume.yaml
kubectl wait pod/first-volume --for=condition=Ready --timeout=5m
kubectl exec first-volume -- cat /data/written
```

You should see the same time as before.

The best test is a restart of the NAS while a pod uses a volume. Do it with the database from step 8, while
there is nothing in it that you need. [Operations](operations.md#when-the-nas-restarts) says what to expect.
This small pod would not notice that its volume is back: it lacks [what a pod needs for
that](operations.md#what-your-pods-need).

### Remove it again

Deleting a claim does not delete the data on the NAS. That takes a step in the cluster and one on the NAS. On
your computer:

<!-- test: first-volume-remove on workstation -->
```
volume_name=$(kubectl get persistentvolumeclaim first-volume --output jsonpath='{.spec.volumeName}')
kubectl delete --filename first-volume.yaml
kubectl delete persistentvolume "$volume_name"
```

You should see three times `deleted`. On the NAS:

<!-- test: first-volume-delete on nas -->
```
volume=$(sudo docker exec ugreen-csi-agent ugreen-csi agent volumes | awk '/ default\/first-volume / { print $1 }')
sudo docker exec ugreen-csi-agent ugreen-csi agent delete "$volume" --confirm "$volume"
```

You should see `Volume … is deleted.`

## 8. A PostgreSQL database

[deploy/examples/postgres.yaml](https://github.com/christianhuening/ugreen-csi/blob/main/deploy/examples/postgres.yaml)
is a complete example: one PostgreSQL 18 on a volume of the NAS. Download it on your computer:

<!-- test: postgres-download on workstation -->
```
curl --fail --remote-name https://raw.githubusercontent.com/christianhuening/ugreen-csi/main/deploy/examples/postgres.yaml
```

The file has no password yet, and the database does not start without one. This writes a copy with a random
password:

<!-- test: postgres-password on workstation -->
```
sed "s|password: \"\"|password: \"$(openssl rand -hex 24)\"|" postgres.yaml > my-postgres.yaml
grep 'password: "' my-postgres.yaml
```

You should see your password, 48 digits and letters. If you see `password: ""`, the program `openssl` is missing
on your computer. Install it and repeat this step. Keep the file as safe as the password itself.

The volume has 10 GiB, which the NAS reserves at once. If you want another size, change `storage: 10Gi` in
`my-postgres.yaml`. A volume can grow later but never shrink. If you want to move an existing database into it,
look first [how large that is](#look-at-the-old-database). Then start the database:

<!-- test: postgres-start on workstation -->
```
kubectl create namespace postgres
kubectl --namespace postgres apply --filename my-postgres.yaml
kubectl --namespace postgres rollout status statefulset/postgres --timeout=10m
kubectl --namespace postgres exec postgres-0 -- psql --username postgres --command 'SELECT version()'
```

You should see `PostgreSQL 18` and the full version.

If the NAS restarts before the database was ready for the first time, the database may never start, or it
refuses every login over the network with `no pg_hba.conf entry`. Nothing is stored in it yet, so [start again
with an empty database](#start-again-with-an-empty-database).

Programs in the cluster reach it at the address `postgres.postgres.svc`, port 5432, as the user `postgres` with
your password. Programs outside of the cluster do not reach it. If they have to, give the Service in the file
the type `LoadBalancer` or `NodePort`.

If you write your own file for another database, take these things over from the example. The comments there say
more:

- **`ReadWriteOncePod`** in the claim. With `ReadWriteOnce`, Kubernetes allows two pods on the same node, and
  two database servers on one volume destroy the data.
- **A liveness probe that reads a file of the database.** Without it, the database may not come back after a
  restart of the NAS, see [What your pods need](operations.md#what-your-pods-need).
- **`replicas: 1`**, always.

This is no backup. Set one up before you use the database for anything real: [Backups](operations.md#backups).

## 9. Move an existing database into it

This is for a PostgreSQL that runs today as a single container, for example on the NAS. The data is copied, and
nothing in the old container changes. **Keep the old container and its data** until the new database has proven
itself. As long as you use a test version, the old one should stay the one that counts.

In the examples, the old container has the name `old-postgres`, runs on the NAS, and its administrator is
`postgres`. If it was created with another `POSTGRES_USER`, use that name in the commands for the old container.

**Rehearse it first.** Everything up to the comparison works while your programs still use the old database.
Before the real move, [start again](#start-again-with-an-empty-database) with an empty one.

### Look at the old database

On the NAS:

<!-- test: move-look on nas -->
```
sudo docker exec old-postgres psql --username postgres --dbname postgres --command 'SELECT version()'
sudo docker exec old-postgres psql --username postgres --dbname postgres --command '\list+'
sudo docker exec old-postgres psql --username postgres --dbname postgres \
  --command "SELECT rolname FROM pg_authid WHERE rolpassword LIKE 'md5%'"
```

You should see its version, its databases, and a list of users that is often empty (`(0 rows)`).

- **The version** may be the same as the new one or older, but not newer.
- **The size:** add up the column `Size`. The new volume should have at least twice as much, because the copying
  needs space too. If 10 GiB are not enough, [make the volume larger](operations.md#make-a-volume-larger) before
  you go on.
- **The users in the list** have a password in an old form, MD5, the usual one up to version 13. The new
  database does not let them in over the network until you [set their passwords
  again](#set-old-passwords-again).
- **Extensions** such as PostGIS are not in the image of the example. `\dx` in `psql` lists the ones that a
  database uses. If there are more than `plpgsql`, the new database needs an image that has them.

### Copy the data

For the real move, stop every program that uses the old database now, but not the database itself. What is
written after the next command would be missing in the new one. On the NAS:

<!-- test: move-dump on nas -->
```
umask 077
sudo docker exec old-postgres pg_dumpall --username postgres > old-postgres.sql
grep --count 'PostgreSQL database cluster dump complete' old-postgres.sql
```

You should see `1`. With `0`, the copy is not complete, for example because the disk is full. Do not go on with
it.

`old-postgres.sql` has all databases and all users with their passwords, in a form that `psql` can read. Next,
count the rows of all tables, to compare them later:

<!-- test: move-count-old on nas -->
```
cat > count-rows.sql <<'EOF_FILE'
SELECT format('SELECT %L, count(*) FROM %I.%I', schemaname || '.' || tablename, schemaname, tablename)
FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
ORDER BY schemaname, tablename \gexec
EOF_FILE
for database in $(sudo docker exec old-postgres psql --username postgres --dbname postgres \
  --tuples-only --no-align --command 'SELECT datname FROM pg_database WHERE NOT datistemplate ORDER BY datname'); do
  echo "database $database"
  sudo docker exec --interactive old-postgres psql --username postgres --dbname "$database" \
    --tuples-only --no-align < count-rows.sql
done > rows-old.txt
cat rows-old.txt
```

You should see every database with its tables and their numbers of rows.

### Put it into the new database

On your computer:

<!-- test: move-restore on workstation -->
```
umask 077
scp admin@192.0.2.10:old-postgres.sql admin@192.0.2.10:count-rows.sql admin@192.0.2.10:rows-old.txt .
grep -v '^CREATE ROLE postgres;$' old-postgres.sql |
  kubectl --namespace postgres exec --stdin postgres-0 -- \
  psql --username postgres --quiet --set ON_ERROR_STOP=on --output /dev/null
```

You should see nothing, or the warning `setting an MD5-encrypted password` with two more lines for each user in
[the list from before](#look-at-the-old-database).

**After an `ERROR`, nothing more is copied,** but the command often does not end by itself. Press Ctrl+C. Solve what
the error says, [start again](#start-again-with-an-empty-database) with an empty database, and repeat this step.

The `grep` leaves out one line, because the new database has its user `postgres` already.

**All users now have the passwords from the old database,** also `postgres`. The one in `my-postgres.yaml` was
only for the first start. If the old administrator had another name, that user now exists beside `postgres`, and
`postgres` keeps the password from `my-postgres.yaml`.

### Set old passwords again

Only for users in [the list from before](#look-at-the-old-database). Do this for each of them, here for the user
`shop`, on your computer:

<!-- test: move-old-passwords on workstation -->
```
kubectl --namespace postgres exec --stdin --tty postgres-0 -- \
  psql --username postgres --command '\password shop'
```

It asks twice for the password. If you type the same one as before, you do not have to change your programs. You
should see no message after it.

### Compare

On your computer:

<!-- test: move-compare on workstation -->
```
for database in $(kubectl --namespace postgres exec postgres-0 -- psql --username postgres --tuples-only --no-align \
  --command 'SELECT datname FROM pg_database WHERE NOT datistemplate ORDER BY datname'); do
  echo "database $database"
  kubectl --namespace postgres exec --stdin postgres-0 -- psql --username postgres --dbname "$database" \
    --tuples-only --no-align < count-rows.sql
done > rows-new.txt
diff rows-old.txt rows-new.txt && echo 'Every table has all of its rows.'
```

You should see `Every table has all of its rows.` Otherwise you see the lines that differ. In a rehearsal, some
may differ because your programs went on writing.

The commands so far ran inside the pod, where `psql` needs no password. So log in once over the network too, as
your programs do, with the user and the database of each program in place of the two `shop`:

<!-- test: move-login on workstation -->
```
kubectl --namespace postgres exec --stdin --tty postgres-0 -- \
  psql --host postgres-0 --username shop --dbname shop --command 'SELECT current_user'
```

It asks for the password that the program uses. You should see the name of the user. With
`password authentication failed`, the password is wrong, or you have to [set it
again](#set-old-passwords-again).

### Switch over

Stop the old container, so that nothing writes to it by mistake. On the NAS:

<!-- test: move-stop on nas -->
```
sudo docker inspect --format '{{.HostConfig.RestartPolicy.Name}}' old-postgres
sudo docker update --restart=no old-postgres
sudo docker stop old-postgres
```

You should see one word, for example `unless-stopped`, and then the name of the container twice. The word says
when Docker starts the container by itself. Write it down for the way back. The data of the container stays.
Then

1. give your programs the new address and start them. In the cluster it is `postgres.postgres.svc:5432`.
   Programs outside of it, for example in other containers on the NAS, need [another
   one](#8-a-postgresql-database),
2. delete `old-postgres.sql` on both machines, or store it safely, because it contains everything,
3. set up [backups](operations.md#backups) of the new database.

**The way back** is easy as long as nothing important has been written to the new database. On the NAS, with
your word in place of `unless-stopped`:

<!-- test: move-back on nas -->
```
sudo docker update --restart=unless-stopped old-postgres
sudo docker start old-postgres
```

Then give your programs the old address.

Delete the old container and its data only when all of this is true:

- your programs have run well with the new database for some weeks,
- the new database has come back by itself after a restart of the NAS,
- you have restored a backup of the new database once, and it was complete.

### Start again with an empty database

**This takes everything out of the new database,** also databases that you moved into it earlier, and what your
programs have written there since. On your computer:

<!-- test: move-again on workstation -->
```
kubectl --namespace postgres delete statefulset/postgres persistentvolumeclaim/postgres
kubectl --namespace postgres apply --filename my-postgres.yaml
kubectl --namespace postgres rollout status statefulset/postgres --timeout=10m
```

This gives the database a new volume. The old one stays on the NAS until you [delete it
there](operations.md#delete-a-volume-for-good), unless you have set `storageClass.reclaimPolicy` to `Delete`.

### Move only one of several databases

`pg_dump` copies a single database, without its user. This example is for the database `shop` with the user
`shop`. On the NAS:

<!-- test: move-one-dump on nas -->
```
umask 077
sudo docker exec old-postgres pg_dump --username postgres --create shop > shop.sql
grep --count 'PostgreSQL database dump complete' shop.sql
```

You should see `1`. Then create the user in the new database, on your computer:

<!-- test: move-one-user on workstation -->
```
kubectl --namespace postgres exec postgres-0 -- \
  psql --username postgres --command "CREATE ROLE shop LOGIN PASSWORD 'choose-a-password'"
```

You should see `CREATE ROLE`. The error `role "shop" already exists` does no harm if the user is there from an
earlier move. It keeps the password that it has.

Then copy the database, also on your computer:

<!-- test: move-one-restore on workstation -->
```
umask 077
scp admin@192.0.2.10:shop.sql .
kubectl --namespace postgres exec --stdin postgres-0 -- \
  psql --username postgres --quiet --set ON_ERROR_STOP=on --output /dev/null < shop.sql
```

You should see nothing but the progress of the download. **After any other message, the copy is not complete.** Press
Ctrl+C if the command does not end by itself. Do **not** start again with an empty database if other databases have
moved already, because they would be gone too. Instead:

- `database "shop" already exists`: this attempt has changed nothing. There is a `shop` from an earlier move or a
  rehearsal. **If your programs use it already, leave it alone.** If not, remove it and repeat the copy.
- Every other message, also about a broken connection: the new `shop` is not complete. Solve what the message says.
  For example, `role "…" does not exist` names another user with rights in this database, so create that user too.
  Then remove the incomplete `shop` and repeat the copy.

This removes the database `shop` from the new PostgreSQL, and nothing else. On your computer:

<!-- test: move-one-again on workstation -->
```
kubectl --namespace postgres exec postgres-0 -- psql --username postgres --command 'DROP DATABASE shop'
```

You should see `DROP DATABASE`.

## 10. Uninstall

**First copy all data that you still need to another place.** Then keep this order, because the driver has to
run while Kubernetes gives the volumes back.

Does Kubernetes keep the data when you delete a claim? Look on your computer:

<!-- test: uninstall-policy on workstation -->
```
kubectl get persistentvolume
```

You should see `Retain` in the column `RECLAIM POLICY`. **With `Delete`, the next command deletes the data on
the NAS for good.** That is so only if you have set `storageClass.reclaimPolicy` to `Delete`.

Then delete everything that uses a volume of the NAS. For the example that is:

<!-- test: uninstall-workloads on workstation -->
```
kubectl delete namespace postgres
```

This deletes the claim, and with `Retain` the data stays on the NAS. Then delete the PersistentVolumes. They are
only the cluster's notes about the volumes:

<!-- test: uninstall-volumes on workstation -->
```
for volume_name in $(kubectl get persistentvolume \
  --output jsonpath='{.items[?(@.spec.storageClassName=="ugreen-csi")].metadata.name}'); do
  kubectl delete persistentvolume "$volume_name"
done
kubectl get volumeattachments
```

You should see no line with `ugreen-csi.huenix.de` at the end. If the command hangs, a pod still uses one of the
volumes. Then remove the driver:

<!-- test: uninstall-chart on workstation -->
```
helm uninstall ugreen-csi --namespace ugreen-csi --wait --timeout 15m
kubectl delete namespace ugreen-csi
```

You should see `release "ugreen-csi" uninstalled`. If the NAS is off at this moment, a node pod can need up to
ten minutes to end.

On every node, remove what the driver has left there. On k0s or MicroK8s, write [the kubelet's directory from
step 3](#find-the-kubelets-directory) in place of `/var/lib/kubelet`:

<!-- test: uninstall-node on node -->
```
sudo rm -r /var/lib/kubelet/plugins/ugreen-csi.huenix.de
sudo rm /etc/modules-load.d/ugreen-csi.conf
```

On the NAS, remove the agent:

<!-- test: uninstall-agent on nas -->
```
sudo docker compose --file compose.yaml down
```

**The next command deletes all volumes with all of their data, for good.** Leave it out if you want to keep
them, for example for [a new cluster](operations.md#use-the-volumes-in-a-new-cluster):

<!-- test: uninstall-data on nas -->
```
sudo rm -r /volume1/ugreen-csi
```

### What stays

| Where | What | How it goes away |
|---|---|---|
| Nodes | The firewall table `ugreen_csi_node` | With the next restart of the node, or with `sudo nft delete table inet ugreen_csi_node` |
| NAS | The open port 4420, which now leads to nothing, and the firewall table `ugreen_csi_agent` that protects it | With the next restart of the NAS |
| NAS and nodes | The container images | `sudo docker image rm` with the image's name on the NAS. The nodes delete unused images themselves |
