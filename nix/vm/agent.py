# Shared by the VM tests of the running agent, which put it behind exports.py. They need the modules of agent.nix on
# `nas` and `client`. The name of a node is the name of its machine in lower case.

import json
import re
import shlex
from typing import Any

DIRECTORY = "/volume1/ugreen-csi"
NAS_ADDRESS = "192.0.2.10"
INIT = f"ugreen-csi agent init --directory {DIRECTORY} --storage-address {NAS_ADDRESS} --client 192.0.2.11"
MEBIBYTE = 1 << 20
# The agent looks at the firewall and the port every 30 seconds.
NEXT_CHECK = timedelta(seconds=60)

CREDENTIALS = (
    "-cacert /tmp/secret/ca.crt -cert /tmp/secret/tls.crt -key /tmp/secret/tls.key"
)


def wait_until_ready() -> None:
    """Waits for the agent. It opens the socket for the owner last."""
    nas.wait_until_succeeds("ugreen-csi agent volumes", timeout=NEXT_CHECK)


def bring_secret_to_client() -> str:
    """Stores the Secret of `agent init` like Kubernetes does, one file for every field. Returns the address."""
    secret = json.loads(
        nas.succeed(f"yq --output-format=json {DIRECTORY}/kubernetes-secret.yaml")
    )
    t.assertEqual(secret["kind"], "Secret")
    t.assertEqual(secret["metadata"], {"name": "ugreen-csi-agent"})
    fields = secret["stringData"]
    t.assertEqual(sorted(fields), ["address", "ca.crt", "tls.crt", "tls.key"])
    client.succeed("mkdir --parents /tmp/secret")
    for name, content in fields.items():
        client.succeed(f"printf %s {shlex.quote(content)} > /tmp/secret/{name}")
    return fields["address"]


def set_up_agent() -> None:
    nas.succeed(INIT)
    wait_until_ready()
    bring_secret_to_client()


def agent_process() -> str:
    return nas.succeed("systemctl show --property=MainPID --value agent").strip()


def replace_agent(command: str) -> None:
    """Runs a command that ends the agent, and waits for the next one."""
    old_process = agent_process()
    nas.succeed(command)
    nas.wait_until_succeeds(
        f"[ $(systemctl show --property=MainPID --value agent) -gt 0 ] && [ ! -e /proc/{old_process} ]",
        timeout=SOON,
    )
    wait_until_ready()


def agent_log() -> str:
    return nas.succeed("journalctl --boot --unit=agent --output=cat")


def is_open(node: BaseMachine, port: int) -> bool:
    status, _ = node.execute(f"timeout 5 bash -c '</dev/tcp/{NAS_ADDRESS}/{port}'")
    return status == 0


def grpcurl(
    method: str, request: dict[str, str | int], options: str = CREDENTIALS
) -> tuple[int, str]:
    """Calls the agent from `client`, and returns the exit code and the output."""
    return client.execute(
        f"grpcurl {options} -authority ugreen-csi-agent -max-time 100 -emit-defaults"
        f" -import-path /etc -proto agent.proto -d {shlex.quote(json.dumps(request))}"
        f" {NAS_ADDRESS}:7420 ugreencsi.agent.v1.Agent/{method} 2>&1"
    )


def call(method: str, **request: str | int) -> dict[str, Any]:
    status, output = grpcurl(method, request)
    t.assertEqual(status, 0, output)
    return json.loads(output)


def refused(
    method: str, options: str = CREDENTIALS, **request: str | int
) -> tuple[str, str]:
    """Calls the agent, which has to refuse it, and returns the code and the message."""
    status, output = grpcurl(method, request, options)
    t.assertNotEqual(status, 0, output)
    answer = re.search(r"Code: (\w+)\n *Message: (.*)", output)
    assert answer, output
    return answer[1], answer[2]


def create_volume(name: str, mebibytes: int) -> str:
    """Creates a volume and returns its ID."""
    volume = call(
        "CreateVolume",
        name=name,
        size_bytes=mebibytes * MEBIBYTE,
        claim_namespace="databases",
        claim_name=name,
    )
    return volume["volumeId"]


def listed_volume(volume: str) -> dict[str, Any]:
    volumes = call("ListVolumes")["volumes"]
    [found] = [candidate for candidate in volumes if candidate["volumeId"] == volume]
    return found


def data_file(volume: str) -> str:
    return f"{DIRECTORY}/volumes/{volume}/data.img"


def exports() -> list[str]:
    """The names of everything that the kernel exports, without the agent's placeholder."""
    names = nas.succeed(f"ls {NVMET}/subsystems 2> /dev/null || true").split()
    return [name for name in names if not name.endswith(":placeholder")]


class Attachment(Connection):
    """A volume that the agent has attached to a node."""

    def __init__(self, volume: str, node: BaseMachine) -> None:
        self.node = node
        self.answer = call("Attach", volume_id=volume, node_name=node.name.lower())
        transport = self.answer["nvmeTcp"]
        self.nqn = transport["subsystemNqn"]
        self.host_nqn = transport["hostNqn"]
        self.host_id = transport["hostId"]


def detach(volume: str, node: BaseMachine) -> None:
    call("Detach", volume_id=volume, node_name=node.name.lower())
