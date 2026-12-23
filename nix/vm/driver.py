# Shared by the VM tests of the whole driver, behind exports.py, agent.py and csi_client.py. It makes the calls of
# Kubernetes to the controller and to the node plugin. See driver.nix.

CONTROLLER_SOCKET = "/run/ugreen-csi-controller/csi.sock"
KUBELET = "/var/lib/kubelet"


def start_driver() -> None:
    """Starts controller and node plugin on `client`. The Secret has to be there."""
    client.succeed("systemctl start controller node-plugin")
    for socket in [CONTROLLER_SOCKET, CSI_SOCKET]:
        client.wait_until_succeeds(f"test -S {socket}", timeout=SOON)


def set_up_driver() -> None:
    set_up(NAS_ADDRESS)
    set_up_agent()
    start_driver()


def call_controller(method: str, request: dict, seconds: int = 120) -> dict:
    """Calls for example `ControllerPublishVolume` and returns the answer."""
    return call_csi(client, f"Controller/{method}", request, seconds, CONTROLLER_SOCKET)


def crash_nas() -> None:
    """Nobody can read afterwards what the kernel has reported, so that is checked here."""
    t.assertEqual(kernel_problems(), "")
    nas.crash()


def start_nas_after_crash() -> None:
    """Goes on after `crash_nas()`, until the controller reaches the next agent."""
    nas.start()
    nas.wait_for_unit("multi-user.target")
    nas.succeed("dmesg --clear")
    wait_until_ready()
    # The controller learns only from a call that its old connection is dead, and Kubernetes repeats such a call.
    for _ in range(10):
        try:
            call_controller("ListVolumes", {})
            return
        except CsiError as error:
            t.assertEqual(error.code, "Unavailable", error.message)
            client.succeed("sleep 1")
    raise Exception("the controller does not reach the agent")


def volume_ids() -> list[str]:
    """All volumes that the controller tells Kubernetes about."""
    entries = call_controller("ListVolumes", {}).get("entries", [])
    return [entry["volume"]["volumeId"] for entry in entries]


class Attached(Export):
    """A volume that the controller has attached to a node. `context` is what Kubernetes hands on to the node."""

    def __init__(self, volume: Volume) -> None:
        request = {
            "volume_id": volume.volume_id,
            "node_id": volume.node.name.lower(),
            "volume_capability": volume.capability,
        }
        self.context = call_controller("ControllerPublishVolume", request)[
            "publishContext"
        ]
        self.node = volume.node
        self.volume_id = volume.volume_id
        self.nqn = self.context["subsystemNqn"]
        self.host_nqn = self.context["hostNqn"]
        self.host_id = self.context["hostId"]


class ClaimedVolume(Volume):
    """A volume with all calls that Kubernetes makes for it, the first one being `CreateVolume`."""

    def __init__(
        self, name: str, mebibytes: int, group: int | None = None, seconds: int = 120
    ) -> None:
        staging = f"{KUBELET}/plugins/kubernetes.io/csi/ugreen-csi.huenix.de/{name}/globalmount"
        super().__init__(client, "", staging, group)
        self.name = name
        self.volume_id = self.create(mebibytes, seconds)
        client.succeed(f"mkdir --parents {staging}")

    def create(self, mebibytes: int, seconds: int = 120) -> str:
        """Kubernetes repeats this call until it has succeeded. Returns the volume's ID."""
        request = {
            "name": self.name,
            "capacity_range": {"required_bytes": mebibytes * MEBIBYTE},
            "volume_capabilities": [self.capability],
        }
        return call_controller("CreateVolume", request, seconds)["volume"]["volumeId"]

    def attachment(self, export: Any) -> dict:
        """`export` is what `attach` has returned."""
        assert isinstance(export, Attached)
        return export.context

    def attach(self) -> Attached:
        return Attached(self)

    def detach(self) -> None:
        request = {"volume_id": self.volume_id, "node_id": self.node.name.lower()}
        call_controller("ControllerUnpublishVolume", request)

    def grow_on_nas(self, mebibytes: int) -> dict:
        request = {
            "volume_id": self.volume_id,
            "capacity_range": {"required_bytes": mebibytes * MEBIBYTE},
            "volume_capability": self.capability,
        }
        return call_controller("ControllerExpandVolume", request)

    def delete(self) -> None:
        call_controller("DeleteVolume", {"volume_id": self.volume_id})

    def pod_directory(self, pod: str) -> str:
        """The directory of a pod for this volume. Kubernetes creates the one above it, and the plugin this one."""
        above = f"{KUBELET}/pods/{pod}/volumes/kubernetes.io~csi/{self.name}"
        self.node.succeed(f"mkdir --parents {above}")
        return f"{above}/mount"
