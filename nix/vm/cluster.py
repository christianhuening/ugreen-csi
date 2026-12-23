# Shared by the failure tests, which put it behind exports.py, agent.py and csi_client.py. It makes the calls that
# Kubernetes would make: to the controller, which runs on `client`, and to the node plugin of every node. The nodes need
# the modules of agent.nix and cluster.nix.

import time

CONTROLLER_SOCKET = "/run/controller/csi.sock"
KUBELET = "/var/lib/kubelet"
# What a node needs to notice that the NAS has gone, or to try again to connect.
RECONNECT = timedelta(seconds=60)


def set_up_cluster(nodes: list[BaseMachine]) -> None:
    """Starts everything. Afterwards each node has a node plugin, and `client` the controller."""
    set_up(NAS_ADDRESS)
    addresses = [node.succeed("ip -4 -brief address show eth1").split()[2] for node in nodes]
    # Without the length of the prefix, which would admit the whole network.
    allowed = " ".join(f"--client {address.split('/')[0]}" for address in addresses)
    nas.succeed(f"ugreen-csi agent init --directory {DIRECTORY} --storage-address {NAS_ADDRESS} {allowed}")
    wait_until_ready()
    bring_secret_to_client()
    client.succeed("systemctl start controller")
    client.wait_until_succeeds(f"test -S {CONTROLLER_SOCKET}", timeout=SOON)
    for node in nodes:
        node.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)


def start_plugin(node: BaseMachine, **environment: str) -> None:
    """Starts the node plugin again, with these environment variables."""
    lines = "".join(f"{name}={value}\\n" for name, value in environment.items())
    node.succeed(f"printf '{lines}' > /run/node-plugin.env", "systemctl restart node-plugin")
    node.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)


def kill_plugin(node: BaseMachine) -> None:
    """Ends the node plugin and all of its processes without a warning, and starts the next one."""
    node.succeed("systemctl kill --signal KILL node-plugin", "systemctl restart node-plugin")
    node.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)


def plugin_log(node: BaseMachine) -> str:
    """What the running plugin has said since its start."""
    invocation = node.succeed("systemctl show --property InvocationID --value node-plugin").strip()
    return node.succeed(f"journalctl --sync; journalctl --output cat _SYSTEMD_INVOCATION_ID={invocation}")


def start_waiting_plugin(node: BaseMachine, step: str) -> None:
    """Starts a node plugin in which every call waits right before this step, see src/node/step.rs."""
    node.succeed("rm --force /run/go-on")
    start_plugin(node, UGREEN_CSI_TEST_WAIT_AT=step)


def wait_until_step(node: BaseMachine, step: str) -> None:
    """A call has reached the step at which the plugin waits."""
    deadline = time.monotonic() + 30
    while f"waiting before the step {step} as asked" not in plugin_log(node):
        t.assertLess(time.monotonic(), deadline, f"no call has reached the step {step}")


def let_plugin_go_on(node: BaseMachine) -> None:
    node.succeed("touch /run/go-on")


def call_controller(method: str, request: dict, seconds: float = 120) -> dict:
    return call_csi(client, f"Controller/{method}", request, seconds, CONTROLLER_SOCKET)


def call_controller_in_background(method: str, request: dict) -> CallInBackground:
    return CallInBackground(client, f"Controller/{method}", request, socket=CONTROLLER_SOCKET)


def repeat_while_down(call: Callable[[], object]) -> None:
    """Makes a call to a node again and again until it succeeds, as Kubernetes does while the node has no connection to the
    NAS. Every other error is a failure of the test."""
    deadline = time.monotonic() + RECONNECT.total_seconds()
    while True:
        try:
            call()
            return
        except CsiError as error:
            t.assertEqual(error.code, "Unavailable", error.message)
            t.assertIn("the connection to the NAS is down", error.message)
            t.assertLess(time.monotonic(), deadline, error.message)
            time.sleep(0.1)


CAPABILITY = {"mount": {"fs_type": "ext4"}, "access_mode": {"mode": "SINGLE_NODE_MULTI_WRITER"}}


def provision(name: str, mebibytes: int) -> str:
    """Creates a volume like the provisioner, and returns its ID."""
    request = {
        "name": name,
        "capacity_range": {"required_bytes": mebibytes * MEBIBYTE},
        "volume_capabilities": [CAPABILITY],
    }
    return call_controller("CreateVolume", request)["volume"]["volumeId"]


def published_nodes(volume_id: str) -> list[str]:
    """What the attacher sees when it compares."""
    entries = call_controller("ListVolumes", {})["entries"]
    [status] = [entry["status"] for entry in entries if entry["volume"]["volumeId"] == volume_id]
    return status.get("publishedNodeIds", [])


class PodVolume(Volume):
    """A volume on one node. `context` is what the controller has said about the last attachment to this node."""

    context: dict[str, str]

    def __init__(self, node: BaseMachine, volume_id: str) -> None:
        plugin = f"{KUBELET}/plugins/kubernetes.io/csi/ugreen-csi.huenix.de"
        super().__init__(node, volume_id, f"{plugin}/{volume_id}/globalmount")
        self.node_name = node.name.lower()
        self.capability = CAPABILITY

    def pod(self, name: str) -> str:
        """The directory of the volume in a pod."""
        return f"{KUBELET}/pods/{name}/volumes/kubernetes.io~csi/{self.volume_id}/mount"

    def attach_request(self) -> dict:
        return {
            "volume_id": self.volume_id,
            "node_id": self.node_name,
            "volume_capability": self.capability,
        }

    def attach(self, seconds: float = 120) -> dict[str, str]:
        answer = call_controller("ControllerPublishVolume", self.attach_request(), seconds)
        self.context = answer["publishContext"]
        return self.context

    def detach_request(self) -> dict:
        return {"volume_id": self.volume_id, "node_id": self.node_name}

    def detach(self, seconds: float = 120) -> None:
        call_controller("ControllerUnpublishVolume", self.detach_request(), seconds)

    def generation(self) -> int:
        return int(self.context["generation"])

    def mount(self, *pods: str) -> None:
        """Brings the volume to these pods, from the first call to the last."""
        self.attach()
        self.node.succeed(f"mkdir --parents {self.staging}")
        self.stage(self.context)
        for name in pods:
            self.show(name)

    def show(self, name: str, context: dict[str, str] | None = None) -> None:
        """The call that Kubernetes repeats for as long as the pod runs."""
        target = self.pod(name)
        self.node.succeed(f"mkdir --parents {target.removesuffix('/mount')}")
        self.publish(context or self.context, target)

    def release(self, *pods: str) -> None:
        """Takes the volume off the node, in the order of Kubernetes."""
        for name in pods:
            self.unpublish(self.pod(name))
        self.unstage()
        self.detach()

    def unstage_in_background(self) -> CallInBackground:
        return CallInBackground(self.node, "Node/NodeUnstageVolume", self.unstage_request())

    def unpublish_in_background(self, name: str, seconds: float = 120) -> CallInBackground:
        request = {"volume_id": self.volume_id, "target_path": self.pod(name)}
        return CallInBackground(self.node, "Node/NodeUnpublishVolume", request, seconds)

    def expect_kept(self, reason: str) -> None:
        """The node does not give the volume up. It says why, and what a person can do."""
        self.expect_refused(self.unstage, reason)

    def expect_kept_by_pod(self, name: str, reason: str) -> None:
        """Not even the pod can go. As long as its directory has the volume, Kubernetes does not forget it."""
        layers = self.layers(self.pod(name))
        t.assertGreater(layers, 0)
        self.expect_refused(lambda: self.unpublish(self.pod(name)), reason)
        t.assertEqual(self.layers(self.pod(name)), layers)

    def expect_refused(self, call: Callable[[], object], reason: str) -> None:
        message = expect_error("Unavailable", call)
        t.assertIn(reason, message)
        t.assertIn(f"ugreen-csi node abandon {self.volume_id}", message)
        t.assertEqual(self.connections(), [self.context["subsystemNqn"]])

    def recover(self, *pods: str) -> int:
        """Does what Kubernetes does by itself after a restart of the NAS, but without its long pauses: the attacher
        compares and attaches, and kubelet repeats the publish calls, whatever they answer. Returns how many calls
        have failed."""
        failed_calls = 0
        waiting = list(pods)
        deadline = time.monotonic() + 90
        while waiting:
            t.assertLess(time.monotonic(), deadline, "the volume does not come back")
            # The old attachment data reaches the node until the attacher has compared.
            for name in list(waiting):
                try:
                    self.show(name)
                    if self.is_alive(name):
                        waiting.remove(name)
                except CsiError as error:
                    # After every other code, Kubernetes could forget the mount.
                    t.assertEqual(error.code, "Unavailable", error.message)
                    failed_calls += 1
            if self.node_name not in published_nodes(self.volume_id):
                self.attach()
        return failed_calls

    def is_alive(self, name: str) -> bool:
        """Whether an application can read from the disk."""
        status, _ = self.node.execute(
            f"timeout 5 dd if={self.pod(name)}/identity of=/dev/null iflag=direct bs=4096 status=none"
        )
        return status == 0

    def layers(self, path: str) -> int:
        """The number of mounts that the node sees there."""
        table = self.node.succeed("cat /proc/self/mountinfo")
        return [line.split()[4] for line in table.splitlines()].count(path)

    def connections(self) -> list[str]:
        """The names of the exports to which the node has a connection for this volume."""
        names = self.node.succeed("cat /sys/class/nvme/*/subsysnqn 2> /dev/null || true").split()
        return [name for name in names if self.volume_id in name]

    def expect_gone(self) -> None:
        """Nothing of the volume is left on the node."""
        t.assertEqual(self.connections(), [])
        t.assertNotIn(self.volume_id, self.node.succeed("cat /proc/self/mountinfo"))
        t.assertEqual(self.node.succeed(f"ls /var/lib/plugin/volumes | grep {self.volume_id} || true"), "")

    def read(self, name: str, file: str) -> str:
        return self.node.succeed(f"cat {self.pod(name)}/{file}").strip()

    def write(self, name: str, file: str, content: str) -> None:
        """Returns when the file has reached the NAS for certain."""
        path = f"{self.pod(name)}/{file}"
        self.node.succeed(f"echo {shlex.quote(content)} > {path} && sync {path} {self.pod(name)}")


def start_writing(volume: PodVolume, name: str, run: str) -> None:
    """Starts writer.py on the node, in the directory `run` of the volume. The log is on the machines' shared disk."""
    volume.node.wait_until_fails("systemctl is-active writer", timeout=SOON)
    volume.node.succeed(
        f"systemd-run --quiet --unit writer --collect $(which python3) /etc/programs/writer.py"
        f" {volume.pod(name)}/{run} /tmp/shared/{run}"
    )


def wait_for_flushed_files(volume: PodVolume, run: str, number: int) -> None:
    volume.node.wait_until_succeeds(f"[ $(wc --lines < /tmp/shared/{run}.files) -ge {number} ]", timeout=SOON)


def check_flushed(volume: PodVolume, name: str, run: str) -> int:
    """Everything that writer.py has noted is there, whichever node wrote it. Returns the number of files."""
    directory = f"{volume.pod(name)}/{run}"
    forget_cached(volume.node)
    volume.node.succeed(f"cd {directory} && sha256sum --check --quiet /tmp/shared/{run}.files")
    numbers = volume.node.succeed(
        f"od --output-duplicates --address-radix=n --format=u8 --endian=big --width=8 {directory}/counter | sort --unique"
    ).split()
    t.assertEqual(len(numbers), 1, "the block has parts of two writes")
    confirmed = int(volume.node.succeed(f"cat /tmp/shared/{run}.counter"))
    # One more write can have been under way.
    t.assertIn(int(numbers[0]), [confirmed, confirmed + 1])
    files = int(volume.node.succeed(f"wc --lines < /tmp/shared/{run}.files"))
    log.info(f"{run}: {files} flushed files and {confirmed} flushed blocks are there")
    return files


def forget_cached(node: BaseMachine) -> None:
    """What the node reads next comes from the NAS, except for what it has not written yet."""
    node.succeed("echo 3 > /proc/sys/vm/drop_caches")


def expect_fenced(volume_id: str) -> None:
    """No write has reached the volume's file on the NAS since the agent has reported the last detach as done.

    Looking at the file only after the call would miss the first tenth of a second. So this compares two times of the NAS's
    clock: the agent's line in the log, which it writes right before the answer, and that of the last write.

    The kernel gives a file its new time when a write begins. So this does not see a write that was already under way and
    has reached the disk only after the detach. failures-hanging-disk and the slow rounds of failures-fence look for that."""
    line = (
        f"journalctl --unit agent --output cat | grep 'volume {volume_id}: not attached to' | tail --lines 1"
    )
    detached, written = nas.succeed(
        f"sleep 1; journalctl --sync; date --date $({line} | cut --delimiter ' ' --fields 1) +%s.%N; {last_write(volume_id)}"
    ).split()
    t.assertLess(float(written), float(detached))


def wait_for_write(volume_id: str) -> None:
    """Somebody writes to the volume's file right now, and `expect_fenced` would see it."""
    nas.succeed(
        f"before=$({last_write(volume_id)});"
        f" timeout 30 bash -c 'while [ $({last_write(volume_id)}) = '$before' ]; do sleep 0.01; done'"
    )


def last_write(volume_id: str) -> str:
    return f"stat --format=%.9Y {data_file(volume_id)}"


def start_watching(volume: PodVolume, *pods: str) -> None:
    """Starts watcher.py in these pods. It needs the file `identity`."""
    for name in pods:
        volume.write(name, "identity", "the volume")
        volume.node.succeed(
            f"systemd-run --quiet --unit watcher-{name} --collect $(which python3) /etc/programs/watcher.py"
            f" {volume.pod(name)} /run/watcher-{name}"
        )


def stop_watching(volume: PodVolume, *pods: str) -> None:
    """The watchers have seen the volume, or errors of a dead disk, and nothing else."""
    for name in pods:
        volume.node.succeed("sleep 0.5")
        seen = json.loads(volume.node.succeed(f"cat /run/watcher-{name}"))
        volume.node.succeed(f"systemctl stop watcher-{name}")
        log.info(f"the watcher in pod {name} has seen: {seen}")
        for look in ["read", "list", "create"]:
            t.assertGreater(seen.get(f"{look}: right", 0), 0)
        harmless = {
            f"{look}: {outcome}"
            for look in ["read", "list", "create"]
            for outcome in ["right", "EIO", "EROFS"]
        }
        t.assertLessEqual(set(seen), harmless)
    expect_nothing_on_own_disk(volume.node)


def expect_nothing_on_own_disk(node: BaseMachine) -> None:
    """No pod has written to the node's own disk, below the mounts."""
    node.succeed("mkdir --parents /run/own-disk && mount --bind / /run/own-disk")
    t.assertEqual(node.succeed(f"find /run/own-disk{KUBELET} -type f"), "")
    node.succeed("umount /run/own-disk")
