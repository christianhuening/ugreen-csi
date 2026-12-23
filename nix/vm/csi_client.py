# Shared by the VM tests of the node plugin, which put it in front of their test script, after exports.py.
# A small CSI client: it calls the plugin on its unix socket, as Kubernetes does. The node needs grpcurl.
#
# The test sets CSI_INTERFACE, the directory with csi.proto.

import json
import re
import shlex

CSI_SOCKET = "/run/ugreen-csi/csi.sock"


class CsiError(Exception):
    """An answer that is an error. `code` is written as in `Unavailable`."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


def call_csi(
    node: BaseMachine, method: str, request: dict, seconds: int = 120, socket: str = CSI_SOCKET
) -> dict:
    """Calls for example `Node/NodeStageVolume` and returns the answer. Like Kubernetes, gives up after two minutes."""
    command = (
        f"grpcurl -plaintext -unix -max-time {seconds} -import-path {CSI_INTERFACE} -proto csi.proto"
        f" -d {shlex.quote(json.dumps(request))} {socket} csi.v1.{method} 2>&1"
    )
    status, output = node.execute(command, timeout=timedelta(seconds=seconds + 30))
    if status == 0:
        return json.loads(output)
    found = re.search(r"Code: (\w+)\n\s*Message: (.*)", output, re.DOTALL)
    if found is None:
        raise Exception(f"{method}: {output}")
    raise CsiError(found[1], found[2].strip())


class Volume:
    """A volume on one node. Every method is one call; `export` says which attachment it is for."""

    def __init__(self, node: BaseMachine, volume_id: str, staging: str, group: int | None = None) -> None:
        self.node = node
        self.volume_id = volume_id
        self.staging = staging
        mount = {"fs_type": "ext4"}
        if group is not None:
            mount["volume_mount_group"] = str(group)
        self.capability: dict = {"mount": mount, "access_mode": {"mode": "SINGLE_NODE_MULTI_WRITER"}}

    def attachment(self, export: Export) -> dict:
        """What Kubernetes gets from the controller and passes on to the node."""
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

    def stage(self, export: Export, seconds: int = 120) -> None:
        request = {
            "volume_id": self.volume_id,
            "publish_context": self.attachment(export),
            "staging_target_path": self.staging,
            "volume_capability": self.capability,
        }
        call_csi(self.node, "Node/NodeStageVolume", request, seconds)

    def publish(self, export: Export, target: str, read_only: bool = False) -> None:
        request = {
            "volume_id": self.volume_id,
            "publish_context": self.attachment(export),
            "staging_target_path": self.staging,
            "target_path": target,
            "volume_capability": self.capability,
            "readonly": read_only,
        }
        call_csi(self.node, "Node/NodePublishVolume", request)

    def unpublish(self, target: str) -> None:
        request = {"volume_id": self.volume_id, "target_path": target}
        call_csi(self.node, "Node/NodeUnpublishVolume", request)

    def unstage(self) -> None:
        request = {"volume_id": self.volume_id, "staging_target_path": self.staging}
        call_csi(self.node, "Node/NodeUnstageVolume", request)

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
