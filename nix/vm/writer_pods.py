# Pods that write one line after the other, and what has become of the lines. For the tests nix/tests/kubernetes-*.nix,
# which put it behind kubernetes.py.

# Prints every line that is stored. It ends at the first error, so Kubernetes restarts the container. A dead disk still
# shows files that are in the node's memory, but it takes no new line.
LINE_WRITER = """
set -e
start=$(date +%s%N)
number=0
while true; do
  number=$((number + 1))
  echo "$start $number" >> /data/lines
  sync /data/lines
  echo "$start $number"
  sleep 0.1
done
"""


def writer(name: str, node: BaseMachine, claim_name: str) -> dict[str, Any]:
    """A pod that writes to the volume of a claim."""
    return pod(name, node, claim_name, LINE_WRITER)


def confirmed_lines(pod_pattern: str) -> set[str]:
    """The lines that pods have printed as stored, also those of pods that are gone."""
    entries = pod_logs(f"default_{pod_pattern}_*/main").splitlines()
    # Before the text there are the time, the stream and a mark for a complete line.
    printed = [entry.split(" ", maxsplit=3) for entry in entries]
    return {text for _, stream, _, text in printed if stream == "stdout"}


def wait_for_more_lines(pod_pattern: str, timeout: timedelta = SOON) -> None:
    """Waits until pods have stored some more lines."""
    count = len(confirmed_lines(pod_pattern))
    deadline = time.monotonic() + timeout.total_seconds()
    while len(confirmed_lines(pod_pattern)) < count + 10:
        t.assertLess(
            time.monotonic(), deadline, f"{pod_pattern} does not write any more"
        )
        time.sleep(1)


def check_lines(pod_name: str, pod_pattern: str) -> list[str]:
    """Checks that a pod sees every line that the pods of a volume have stored, and returns what it sees."""
    confirmed = confirmed_lines(pod_pattern)
    status, content = in_pod(pod_name, "cat /data/lines")
    t.assertEqual(status, 0, content)
    lines = content.splitlines()
    print(f"RESULT {pod_name}: {len(confirmed)} confirmed lines, {len(lines)} lines")
    t.assertEqual(confirmed - set(lines), set())
    return lines


def connections(node: BaseMachine) -> list[str]:
    """The names of the subsystems with which a node is connected."""
    return node.succeed(
        "cat /sys/class/nvme/*/subsysnqn 2> /dev/null || true"
    ).splitlines()


def check_nothing_left(node: BaseMachine) -> None:
    """Checks that a node has no volume of the driver any more, neither a connection nor a mount."""
    t.assertEqual(connections(node), [])
    node.fail("grep ' /dev/nvme' /proc/self/mountinfo")
