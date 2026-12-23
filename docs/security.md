# Security

What protects the volumes, where that protection ends, and which risks remain. The words agent, controller and
node plugin are explained in [the installation guide](installation.md#the-words-in-this-guide). To report a
security problem, see [SECURITY.md](../SECURITY.md).

Unofficial project. Not affiliated with UGREEN.

**In short:** the network between the NAS and the nodes has to be one that you trust. Keep the file
`kubernetes-secret.yaml` secret. The best protection is a separate network or VLAN, in which there are only the
NAS and the nodes.

## The two ports of the NAS

| Port | For | Protection |
|---|---|---|
| TCP 4420 | The volumes, from the NAS's kernel to the nodes | The three barriers below. **No password and no encryption** |
| TCP 7420 | The commands of the controller to the agent | Encrypted. The agent answers only the certificate of the controller, and the first barrier applies too |

NVMe over TCP has a login of its own, but in the Linux version of the NAS (6.18.15) it can be bypassed. The same
version has mistakes that anybody who reaches port 4420 can trigger without a login. Later versions have
corrected them, and UGREEN has not published which corrections its kernel contains. So this driver does not
offer the login. It makes sure that as few machines as possible reach the port.

## The three barriers

### 1. The firewall table on the NAS

The agent keeps a firewall table of its own, `ugreen_csi_agent`. It admits only the addresses in
`allowed_clients` to the two ports. The port of the volumes opens only when the table is in place. The agent
looks every 30 seconds whether it is still there and puts it back. While it cannot do that, it attaches no
volumes.

**Its limits:**

- It goes by the address. A machine in your network that takes the address of a node gets through.
- Everything on an allowed node gets through, not only the driver. That is what the second barrier is for.
- If something removes the table, the port can be open to others for up to 30 seconds. That holds only while the
  agent runs. If its container is stopped or does not start, the table stays, but nobody puts it back when
  something removes it.
- With `firewall = "external"` in `agent.toml` there is no table. Then you protect the ports yourself.

### 2. The firewall table on every node

The traffic of ordinary pods usually leaves with the address of their node, so the NAS cannot tell it from the
node's. The node plugin therefore keeps a table `ugreen_csi_node`, which stops ordinary pods on their way to
port 4420 of the NAS.

**Its limits:**

- It does not stop pods with `hostNetwork: true` and privileged pods. Whoever may create such pods controls the
  node anyway.
- It does not cover port 7420. Ordinary pods can reach it, but without the certificate they get no answer.
- It exists only on nodes with the node plugin. A node that you have [left
  out](installation.md#if-a-node-cannot-have-this) has no such table, but its address is allowed, because the
  controller may run there.
- After a start of the node, the table is missing until the node plugin runs. Until then, ordinary pods on this
  node can reach the port. On a new node, this includes the time for loading the image, and if that fails, it lasts
  until somebody corrects it. To close this gap, add a rule of your own to the node's firewall that is loaded at
  boot and drops forwarded traffic to port 4420 of the NAS.
- Some networks for pods go around it, see [below](#when-a-barrier-is-missing).

### 3. One allowed node per volume

For every volume, the NAS's kernel admits only the name of the one node that has it. **This prevents mistakes,
not attacks**, because the name is no secret, and anybody who reaches the port can claim it.

## When a barrier is missing

- **kube-proxy in IPVS mode:** the second barrier still stops direct traffic from a pod to the NAS. But a
  Kubernetes Service that somebody points at the NAS leads around it. Allow only people you trust to create
  Services with addresses of their own (EndpointSlices).
- **Cilium with eBPF host routing, and similar networks:** the traffic of the pods does not pass the node's
  firewall tables at all, so the second barrier does nothing.
- **Nodes that are left out:** the same for the pods there.
- **Pod networks without masquerading:** the pods keep their own addresses. As long as only the nodes are in
  `allowed_clients`, the first barrier stops the pods, which is good. But it stops the controller too, because
  it is a pod. If you add the pod network to `allowed_clients`, the first barrier admits every pod, and only the
  second one still stops them.

With Cilium and similar networks, on nodes that are left out, and on the way through a Service in IPVS mode,
only the third barrier is left, and that one does not stop an attacker. Add a network policy that forbids the
pods to reach port 4420 of the NAS. A separate network for NAS and nodes does not help here, because the traffic of
the pods leaves with the address of their node.

## What the agent may do on the NAS

The agent's container is privileged and uses the network of the NAS. **That makes it as powerful as the
administrator of the NAS.** It needs this to load kernel modules, to tell the kernel which files to serve, and
to set the firewall. Docker offers no smaller right that would be enough.

What it actually does:

- It reads and writes in its own directory, for example `/volume1/ugreen-csi`. No other directory of your
  volumes is mounted into the container.
- It loads the modules `nvmet` and `nvmet_tcp`, and sets up the kernel's NVMe target.
- It keeps its own firewall table. It does not touch others.

It knows no account and no password of UGOS. The agent refuses to start if somebody else on the NAS could change
its settings or keys.

## What the node plugin may do

The pods of the node plugin are privileged and use the network of the node. **That makes them as powerful as
root on every node.** They need this to connect disks, to mount them, to check file systems, and to set the
firewall table. Whoever may run commands in these pods, or may change them, controls the nodes. So do not give
others rights in the namespace `ugreen-csi`.

The node plugin gets no certificate, so it cannot give commands to the agent. **But whoever controls the node on
which the controller runs can read [the Secret](#the-secret) there,** and that can be any node. The driver's own
containers have no access to the Kubernetes API. Only the helpers of the Kubernetes project beside the
controller have it, and only for volumes, claims and what belongs to them.

## The Secret

`agent init` writes the file `kubernetes-secret.yaml`. It contains the address of the agent, the certificate of
the controller with its private key, and the certificate with which the controller recognises the agent.

**Whoever has it and reaches port 7420** can create, attach, detach and delete every volume. From an allowed
address, or with control over a node, they can also read and change what is on them. And because the agent is so
powerful, a mistake in it could give them the whole NAS.

The same holds for the directory `tls` on the NAS, and for everybody who may read Secrets in the namespace
`ugreen-csi`. Kubernetes stores Secrets without encryption unless you have switched that on. So:

- delete every copy of the file when the cluster has it, except for [a safe
  backup](operations.md#copies-of-the-agents-directory),
- never post it, also not in an issue.

[Replace the certificates](#replace-the-certificates) if somebody may have seen it, or if somebody else had
control over one of your nodes.

## Replace the certificates

They are valid for ten years, and nothing renews them. There is no command of its own for this. You create new
ones in a new directory and put them in place of the old ones. Volumes in use keep working meanwhile. The steps
follow from how the agent works, but nobody has tried them as a whole on a NAS.

On the NAS, with your version and your addresses:

```
sudo docker run --rm --network host --volume /volume1/ugreen-csi-new:/volume1/ugreen-csi-new \
  ghcr.io/christianhuening/ugreen-csi:0.1.0-test.14 agent init --directory /volume1/ugreen-csi-new \
  --storage-address 192.0.2.10 --client 192.0.2.11 --client 192.0.2.12
sudo cp -r /volume1/ugreen-csi-new/tls/. /volume1/ugreen-csi/tls/
sudo cp /volume1/ugreen-csi-new/kubernetes-secret.yaml /volume1/ugreen-csi/kubernetes-secret.yaml
sudo rm -r /volume1/ugreen-csi-new
sudo docker restart ugreen-csi-agent
```

From the last command on, the old certificate is worth nothing. If you have changed `agent_port`, change the
port in the new `kubernetes-secret.yaml` too.

Then [give the new Secret to the cluster](installation.md#5-give-the-cluster-its-access). The namespace is there
already. The controller reads the Secret only when it starts, so restart it:

```
kubectl --namespace ugreen-csi rollout restart deployment/ugreen-csi-controller
kubectl --namespace ugreen-csi rollout status deployment/ugreen-csi-controller --timeout=5m
```

Until then, no volume can be created, attached or detached.

## No encryption

**The traffic of the volumes is not encrypted.** Whoever can listen between the NAS and the nodes can read what
programs read and write. Whoever can change the traffic can change the data without anybody noticing. The files
on the NAS are not encrypted by this driver either. If your data needs that, encrypt it in the program, or use
an encrypted connection between the machines.

## Risks that stay

The driver cannot rule these out.

- **Writes that are only partly done.** In Linux 6.18.15 the NAS can report success for a large write of which
  only a part has arrived, if it is short of memory at that moment. Linux 6.18.67 has corrected this. Whether
  UGREEN's kernel has the correction is not known. The driver removes the most common causes, but cannot correct
  the kernel.
- **Late writes.** If a disk of the NAS hangs and the network breaks at the same moment, an old copy of a write
  could reach the disk after a newer one. Long waiting times make this unlikely, but not impossible.
  [`node abandon`](operations.md#node-abandon-give-up-what-is-not-written) while a disk of the NAS hangs has the same
  risk.
- **Cutting a node off.** The kernel's own code has a tiny gap in which a last write could slip through. The
  agent ends the connection first, which makes this very unlikely.
- **Two pods on one node.** `ReadWriteOnce` allows that, and two database servers on one volume destroy the
  data. Use `ReadWriteOncePod`.
- **Two machines with the same node name.** The agent takes them for one node, and both could write. Switch a
  machine off before another one gets its name.
- **A power cut.** Nobody has tested what the disks and the SSD cache of a real NAS keep when the power fails.
  This is one more reason for [backups](operations.md#backups) on another device.
