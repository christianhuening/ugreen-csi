# Shared by the VM tests of the kernel target, which put it in front of their test script and call set_up().
# It needs a machine `nas` that has target-tool.

from datetime import timedelta

NVMET = "/sys/kernel/config/nvmet"
SOON = timedelta(seconds=30)
storage_address = ""


def set_up(address: str) -> None:
    global storage_address
    storage_address = address
    start_all()
    for machine in machines:
        machine.wait_for_unit("multi-user.target")
    # From here on, only what the tests cause.
    nas.succeed("dmesg --clear")


def kernel_problems() -> str:
    return nas.succeed("dmesg | grep -E 'BUG|WARNING|Oops|blocked for' || true")


def within_5_seconds(machine: BaseMachine, command: str) -> str:
    """Runs a command that must not hang, and returns its output.

    `timeout` is not enough: it waits for the command that it has stopped, and a command that hangs in the
    kernel cannot be stopped.
    """
    return machine.succeed(
        f"read -t 5 status < <(({command}) > /tmp/output && echo 0 || echo $?);"
        " cat /tmp/output; exit $status"
    )


def target_tool(arguments: str) -> str:
    """Runs target-tool on the NAS. Nothing that it does here may take long, also while a disk hangs."""
    return within_5_seconds(nas, f"target-tool {storage_address} {arguments}").strip()


class Connection:
    """What a node needs to connect to an export. The node is the machine that connects."""

    node: BaseMachine
    nqn: str
    host_nqn: str
    host_id: str

    def connect_command(self) -> str:
        return (
            f"nvme connect --transport=tcp --traddr={storage_address} --trsvcid=4420"
            f" --nqn={self.nqn} --hostnqn={self.host_nqn} --hostid={self.host_id}"
            " --ctrl-loss-tmo=-1 --reconnect-delay=5 --nr-io-queues=4"
        )

    def connect(self) -> str:
        """Connects the node and returns the name of its disk."""
        within_5_seconds(self.node, self.connect_command())
        # The kernel looks for the disk only after the connection stands.
        find_disk = (
            f"cd $(dirname $(grep --files-with-matches --line-regexp {self.nqn}"
            " /sys/class/nvme-subsystem/*/subsysnqn)) && ls -d nvme*n*"
        )
        return self.node.wait_until_succeeds(find_disk, timeout=SOON).strip()

    def disconnect(self) -> None:
        within_5_seconds(self.node, f"nvme disconnect --nqn={self.nqn}")


class Export(Connection):
    """One volume for one node, for one attachment."""

    def __init__(
        self, volume: str, generation: int, node: BaseMachine, file: str
    ) -> None:
        self.attachment = f"{volume} {generation}"
        self.node = node
        self.file = file
        names = target_tool(f"names {self.attachment} {node.name}")
        self.nqn, self.volume_id, self.host_nqn, self.host_id = names.split()

    def create(self) -> None:
        target_tool(f"export {self.attachment} {self.node.name} {self.file}")

    def status(self) -> str:
        return target_tool(f"status {self.attachment} {self.node.name} {self.file}")

    def withdraw(self) -> None:
        target_tool(f"withdraw {self.attachment} {self.file}")

    def checksum(self) -> str:
        return nas.succeed(f"sha256sum {self.file}").split()[0]


# Fills the first 32 MiB of a disk with new random data again and again, four writes at a time.
WRITER = """
while true; do
  writers=()
  for region in 0 1 2 3; do
    dd if=/dev/urandom of=/dev/$1 bs=64k count=128 seek=$((region * 128)) oflag=direct status=none &
    writers+=($!)
  done
  for writer in "${writers[@]}"; do
    wait $writer || exit 1
  done
  echo round >> /tmp/rounds
done
"""


def start_writer(node: BaseMachine, disk: str) -> None:
    """Starts the unit `writer`, which writes until a write fails."""
    node.succeed(
        f"cat > /tmp/writer << 'END'\n{WRITER}\nEND",
        ": > /tmp/rounds",
        f'systemd-run --unit=writer --collect --setenv=PATH="$PATH" bash /tmp/writer {disk}',
    )
    wait_for_more_writes(node)


def wait_for_more_writes(node: BaseMachine) -> None:
    rounds = int(node.succeed("wc --lines < /tmp/rounds"))
    node.wait_until_succeeds(
        f"[ $(wc --lines < /tmp/rounds) -gt {rounds + 1} ]", timeout=SOON
    )
