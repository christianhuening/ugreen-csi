# Shared by the VM tests of the node plugin, which put it in front of their test script, after exports.py.
# A small CSI client: it calls the plugin on its unix socket, as Kubernetes does. The node needs grpcurl.
#
# The test sets CSI_INTERFACE, the directory with csi.proto.

# A test can have agent.py in front of this, which imports the same.
import json  # noqa: F811
import re  # noqa: F811
import shlex  # noqa: F811

CSI_SOCKET = "/run/ugreen-csi/csi.sock"


class CsiError(Exception):
    """An answer that is an error. `code` is written as in `Unavailable`."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


def csi_command(method: str, request: dict, seconds: float, socket: str) -> str:
    return (
        f"grpcurl -plaintext -unix -max-time {seconds} -import-path {CSI_INTERFACE} -proto csi.proto"
        f" -d {shlex.quote(json.dumps(request))} {socket} csi.v1.{method} 2>&1"
    )


def csi_answer(method: str, status: int, output: str) -> dict:
    if status == 0:
        return json.loads(output)
    found = re.search(r"Code: (\w+)\n\s*Message: (.*)", output, re.DOTALL)
    if found is None and "context deadline exceeded" in output:
        # The time was up before the call had reached the driver.
        raise CsiError("DeadlineExceeded", output.strip())
    if found is None:
        raise Exception(f"{method}: {output}")
    code, message = found[1], found[2].strip()
    if (code, message) == ("Canceled", "Timeout expired"):
        # The driver knows the time limit too, and here it has noticed the end before the client did.
        code = "DeadlineExceeded"
    raise CsiError(code, message)


def call_csi(
    node: BaseMachine, method: str, request: dict, seconds: float = 120, socket: str = CSI_SOCKET
) -> dict:
    """Calls for example `Node/NodeStageVolume` and returns the answer. Like Kubernetes, gives up after two minutes."""
    command = csi_command(method, request, seconds, socket)
    status, output = node.execute(command, timeout=timedelta(seconds=seconds + 30))
    return csi_answer(method, status, output)


class CallInBackground:
    """A call that goes on while the test does something else."""

    def __init__(
        self, node: BaseMachine, method: str, request: dict, seconds: float = 120, socket: str = CSI_SOCKET
    ) -> None:
        self.node = node
        self.method = method
        self.directory = node.succeed("mktemp --directory").strip()
        command = csi_command(method, request, seconds, socket)
        node.succeed(
            f"(({command}) > {self.directory}/output && echo 0 > {self.directory}/status"
            f" || echo $? > {self.directory}/status) > /dev/null 2>&1 &"
        )

    def is_running(self) -> bool:
        status, _ = self.node.execute(f"test -e {self.directory}/status")
        return status != 0

    def answer(self) -> dict:
        """Waits for the end."""
        self.node.wait_until_succeeds(f"test -s {self.directory}/status", timeout=timedelta(seconds=150))
        status = int(self.node.succeed(f"cat {self.directory}/status"))
        return csi_answer(self.method, status, self.node.succeed(f"cat {self.directory}/output"))


class Volume:
    """A volume on one node. Every method is one call; `export` says which attachment it is for. It is an export of
    target-tool, or what the controller has answered."""

    def __init__(self, node: BaseMachine, volume_id: str, staging: str, group: int | None = None) -> None:
        self.node = node
        self.volume_id = volume_id
        self.staging = staging
        mount = {"fs_type": "ext4"}
        if group is not None:
            mount["volume_mount_group"] = str(group)
        self.capability: dict = {"mount": mount, "access_mode": {"mode": "SINGLE_NODE_MULTI_WRITER"}}

    def attachment(self, export: Export | dict) -> dict:
        """What Kubernetes gets from the controller and passes on to the node."""
        if isinstance(export, dict):
            return export
        return {
            "generation": export.attachment.split()[1],
            "transport": "nvme-tcp",
            "address": storage_address,
            "port": "4420",
            "subsystemNqn": export.nqn,
            "volumeUuid": export.volume_id,
            "hostNqn": export.host_nqn,
            "hostId": export.host_id,
        }

    def stage(self, export: Export | dict, seconds: float = 120) -> None:
        request = {
            "volume_id": self.volume_id,
            "publish_context": self.attachment(export),
            "staging_target_path": self.staging,
            "volume_capability": self.capability,
        }
        call_csi(self.node, "Node/NodeStageVolume", request, seconds)

    def publish(
        self, export: Export | dict, target: str, seconds: float = 120, read_only: bool = False
    ) -> None:
        request = {
            "volume_id": self.volume_id,
            "publish_context": self.attachment(export),
            "staging_target_path": self.staging,
            "target_path": target,
            "volume_capability": self.capability,
            "readonly": read_only,
        }
        call_csi(self.node, "Node/NodePublishVolume", request, seconds)

    def unpublish(self, target: str, seconds: float = 120) -> None:
        request = {"volume_id": self.volume_id, "target_path": target}
        call_csi(self.node, "Node/NodeUnpublishVolume", request, seconds)

    def unstage(self, seconds: float = 120) -> None:
        call_csi(self.node, "Node/NodeUnstageVolume", self.unstage_request(), seconds)

    def unstage_request(self) -> dict:
        return {"volume_id": self.volume_id, "staging_target_path": self.staging}

    def expand(self, target: str, required_bytes: int) -> int:
        request = {
            "volume_id": self.volume_id,
            "volume_path": target,
            "staging_target_path": self.staging,
            "capacity_range": {"required_bytes": required_bytes},
            "volume_capability": self.capability,
        }
        return int(call_csi(self.node, "Node/NodeExpandVolume", request)["capacityBytes"])

    def bytes_used_and_total(self, target: str) -> tuple[int, int]:
        request = {"volume_id": self.volume_id, "volume_path": target}
        usage = call_csi(self.node, "Node/NodeGetVolumeStats", request)["usage"]
        [in_bytes] = [entry for entry in usage if entry["unit"] == "BYTES"]
        return int(in_bytes["used"]), int(in_bytes["total"])


def expect_error(code: str, call, *arguments) -> str:
    """Makes a call that has to fail with this code, and returns the message."""
    try:
        call(*arguments)
    except CsiError as error:
        t.assertEqual(error.code, code, error.message)
        print(f"as expected: {error}")
        return error.message
    raise Exception(f"the call succeeded instead of failing with {code}")
