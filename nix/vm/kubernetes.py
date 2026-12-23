# Shared by the tests nix/tests/kubernetes-*.nix, which put it in front of their test script. It needs the machines of
# kubernetes.nix. All commands for the cluster run on `node1`.

import json
import re
import shlex
import time
from collections.abc import Generator
from contextlib import contextmanager
from datetime import timedelta
from typing import Any

NAS_ADDRESS = "192.0.2.10"
DIRECTORY = "/volume1/ugreen-csi"
DRIVER = "ugreen-csi.huenix.de"
NAMESPACE = "ugreen-csi"
CHART = "/etc/ugreen-csi/chart --values /etc/ugreen-csi/values-without-digests.yaml"
SOON = timedelta(seconds=60)
# A start of all machines and programs at the same time on a busy computer.
START = timedelta(minutes=5)
# The longest that the design expects after a restart of the NAS, and one minute for each of its three waits, because
# the machines of the test can be slow.
RECOVERY = timedelta(minutes=8 + 3)


def cluster_nodes() -> list[BaseMachine]:
    return [machine for machine in machines if machine.name != "nas"]


def kubectl(arguments: str, timeout: timedelta = SOON) -> str:
    return node1.succeed(f"kubectl {arguments}", timeout=timeout)


def get(what: str, namespace: str = "default") -> dict[str, Any]:
    """An object, for example `pod/writer`."""
    return json.loads(kubectl(f"--namespace {namespace} get {what} --output json"))


def apply(manifest: dict[str, Any] | str, namespace: str = "default") -> None:
    text = manifest if isinstance(manifest, str) else json.dumps(manifest)
    node1.succeed(
        f"kubectl --namespace {namespace} apply --filename - << 'END'\n{text}\nEND"
    )


def documented_command(beginning: str) -> str:
    """A command from the comments of the Compose file, exactly as an owner reads it there."""
    text = nas.succeed("cat /etc/ugreen-csi/compose.yaml")
    comments = [
        line.removeprefix("#").strip()
        for line in text.splitlines()
        if line.startswith("#")
    ]
    [first] = [
        number for number, line in enumerate(comments) if line.startswith(beginning)
    ]
    last = next(
        number
        for number in range(first, len(comments))
        if not comments[number].endswith("\\")
    )
    return "\n".join(comments[first : last + 1])


def install_agent() -> None:
    """Installs the agent on the NAS as the Compose file describes it."""
    nas.wait_for_unit("docker.service")
    # Stands for the download.
    nas.succeed("docker load --quiet --input /etc/ugreen-csi/image.tar.gz")
    nas.succeed(documented_command("sudo docker run"))
    nas.succeed("docker compose --file /etc/ugreen-csi/compose.yaml up --detach 2>&1")
    wait_for_agent()


def wait_for_agent() -> None:
    """Waits until the agent runs and finds everything in place."""
    nas.wait_until_succeeds(
        documented_command("sudo docker exec"), timeout=timedelta(seconds=90)
    )


def install_chart() -> None:
    """Installs the chart as its notes describe it. Its only setting is the address of the NAS."""
    node1.wait_for_unit("k3s.service", timeout=START)
    for node in cluster_nodes():
        node1.wait_until_succeeds(f"kubectl get node {node.name}", timeout=START)
    # On a slow computer, k3s takes minutes to load the images, and can end and begin again meanwhile.
    kubectl(
        "wait --for=condition=Ready node --all --timeout=600s",
        timeout=timedelta(minutes=11),
    )
    kubectl(f"create namespace {NAMESPACE}")
    apply(nas.succeed(f"cat {DIRECTORY}/kubernetes-secret.yaml"), NAMESPACE)
    node1.succeed(
        f"helm install ugreen-csi {CHART} --namespace {NAMESPACE} --set storage.address={NAS_ADDRESS}"
    )
    wait_for_driver()


def wait_for_driver() -> None:
    for workload in ["daemonset/ugreen-csi-node", "deployment/ugreen-csi-controller"]:
        kubectl(
            f"--namespace {NAMESPACE} rollout status {workload} --timeout=300s",
            timeout=START,
        )


def install() -> None:
    """Starts the machines and installs everything."""
    start_all()
    install_agent()
    install_chart()
    # A NAS that crashes in a test has been running for longer than half a minute.
    nas.succeed("sync")


def agent(command: str) -> str:
    """One of the owner's commands on the NAS. It has to succeed."""
    return nas.succeed(f"docker exec ugreen-csi-agent ugreen-csi agent {command} 2>&1")


def guide_command(beginning: str, end: str, values: dict[str, str]) -> str:
    """The command of docs/operations.md that begins and ends like this, with values instead of its examples."""
    guide = node1.succeed("cat /etc/ugreen-csi/operations.md")
    blocks = [block.strip() for block in guide.split("```")[1::2]]
    [command] = {
        block for block in blocks if block.startswith(beginning) and block.endswith(end)
    }
    for example, value in values.items():
        t.assertIn(example, command)
        command = command.replace(example, value)
    return command


def volume_of(claim: str, namespace: str = "default") -> str:
    """The ID of the volume that belongs to a claim."""
    name = get(f"persistentvolumeclaim/{claim}", namespace)["spec"]["volumeName"]
    return get(f"persistentvolume/{name}")["spec"]["csi"]["volumeHandle"]


def volume_record(volume: str) -> dict[str, Any]:
    """What the agent has stored about a volume."""
    return json.loads(nas.succeed(f"cat {DIRECTORY}/volumes/{volume}/volume.json"))


def listed_volume(volume: str) -> dict[str, str]:
    """What `agent volumes` shows the owner about a volume, by the title of the column."""
    title, *rows = agent("volumes").splitlines()
    [row] = [row for row in rows if row.startswith(volume)]
    # Only the last column can contain more than one blank in a row.
    columns = re.split(r"  +", title)
    return dict(zip(columns, re.split(r"  +", row, maxsplit=len(columns) - 1)))


def claim(name: str, size: str) -> dict[str, Any]:
    return {
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": {"name": name},
        "spec": {
            "storageClassName": "ugreen-csi",
            "accessModes": ["ReadWriteOncePod"],
            "resources": {"requests": {"storage": size}},
        },
    }


def pod(name: str, node: BaseMachine, claim_name: str, script: str) -> dict[str, Any]:
    """A pod that is no root and runs a script, with the volume of a claim at /data for the group 2000."""
    return {
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name},
        "spec": {
            "nodeSelector": {"kubernetes.io/hostname": node.name},
            "securityContext": {
                "runAsUser": 1000,
                "runAsGroup": 1000,
                "fsGroup": 2000,
            },
            "terminationGracePeriodSeconds": 1,
            "containers": [
                {
                    "name": "main",
                    "image": "test.local/tools:1",
                    "command": ["bash", "-c", script],
                    "volumeMounts": [{"name": "data", "mountPath": "/data"}],
                }
            ],
            "volumes": [
                {"name": "data", "persistentVolumeClaim": {"claimName": claim_name}}
            ],
        },
    }


def wait_until_ready(
    pod_name: str, namespace: str = "default", timeout: timedelta = SOON
) -> None:
    kubectl(
        f"--namespace {namespace} wait --for=condition=Ready pod/{pod_name}"
        f" --timeout={int(timeout.total_seconds())}s",
        timeout=timeout + SOON,
    )


def wait_until_detached(volume_name: str) -> None:
    """Waits until Kubernetes has taken a volume off its node. Takes the name of the PersistentVolume."""
    attached = "kubectl get volumeattachments --output jsonpath='{.items[*].spec.source.persistentVolumeName}'"
    node1.wait_until_fails(
        f"{attached} | grep --word-regexp {volume_name}", timeout=SOON
    )


def attachments() -> str:
    """Every VolumeAttachment of the cluster and whether it is attached. Kubernetes makes a new one to attach again."""
    return kubectl(
        "get volumeattachments --output"
        " jsonpath='{range .items[*]}{.metadata.uid} {.status.attached}{\"\\n\"}{end}'"
    )


def in_pod(pod_name: str, command: str, namespace: str = "default") -> tuple[int, str]:
    """Runs a command in a pod, and returns the exit code and the output."""
    return node1.execute(
        f"kubectl --namespace {namespace} exec {pod_name} -- bash -c {shlex.quote(command)} 2>&1",
        timeout=SOON,
    )


def pod_state(pod_name: str, namespace: str = "default") -> tuple[str, int, bool]:
    """The pod's UID, how often its container was restarted, and whether it is ready."""
    found = get(f"pod/{pod_name}", namespace)
    [container] = found["status"]["containerStatuses"]
    return found["metadata"]["uid"], container["restartCount"], container["ready"]


def pod_directory(pod_name: str, claim_name: str, namespace: str = "default") -> str:
    """Where the kubelet has a volume for a pod."""
    uid = get(f"pod/{pod_name}", namespace)["metadata"]["uid"]
    volume_name = get(f"persistentvolumeclaim/{claim_name}", namespace)["spec"][
        "volumeName"
    ]
    return f"/var/lib/kubelet/pods/{uid}/volumes/kubernetes.io~csi/{volume_name}/mount"


def pod_logs(pattern: str) -> str:
    """What containers have written, also those that are gone. The pattern is that of NAMESPACE_POD_UID/CONTAINER."""
    return "".join(
        node.succeed(
            f"cat $(ls -d /var/lib/pod-logs/{pattern}/*.log 2> /dev/null) < /dev/null"
        )
        for node in cluster_nodes()
    )


def controller_log() -> str:
    return pod_logs(f"{NAMESPACE}_ugreen-csi-controller-*/driver")


def node_plugin_log() -> str:
    return pod_logs(f"{NAMESPACE}_ugreen-csi-node-*/driver")


def wait_for_failed_call(call: str) -> None:
    """Waits until the controller has once more failed to reach the agent for a call of Kubernetes."""

    def failures() -> list[str]:
        lines = controller_log().splitlines()
        return [line for line in lines if f" {call} failed " in line]

    count = len(failures())
    # The attacher compares every minute, and the controller waits up to 20 seconds for a connection.
    deadline = time.monotonic() + 150
    while len(failures()) == count:
        t.assertLess(time.monotonic(), deadline, f"{call} did not fail")
        time.sleep(0.5)
    t.assertIn("code=Unavailable", failures()[-1])


def check_answers_to_kubelet() -> set[str]:
    """Checks the codes of all failed stage and publish calls, and returns them.

    After every other code than these, the kubelet takes a failed call for finished.
    """
    codes = re.findall(
        r"Node(?:Stage|Publish)Volume failed.* code=(\w+)", node_plugin_log()
    )
    print(
        f"RESULT failed stage and publish calls: { {code: codes.count(code) for code in set(codes)} }"
    )
    t.assertLessEqual(set(codes), {"Unavailable", "Aborted"})
    return set(codes)


def host_reaches(node: BaseMachine, port: int) -> bool:
    status, _ = node.execute(f"timeout 30 bash -c '</dev/tcp/{NAS_ADDRESS}/{port}'")
    return status == 0


@contextmanager
def explained() -> Generator[None]:
    """Shows what is needed to understand a failure."""
    try:
        yield
    except Exception:
        for title, show in {
            "agent": lambda: nas.execute("docker logs ugreen-csi-agent 2>&1")[1],
            "volumes": lambda: nas.execute(
                "docker exec ugreen-csi-agent ugreen-csi agent status 2>&1"
            )[1],
            "controller": controller_log,
            "sidecars": lambda: pod_logs(f"{NAMESPACE}_ugreen-csi-controller-*/*er"),
            "node plugin": node_plugin_log,
            "objects": lambda: node1.execute(
                "kubectl get --all-namespaces --output wide"
                " pods,persistentvolumes,persistentvolumeclaims,volumeattachments,events 2>&1"
            )[1],
        }.items():
            try:
                print(f"=== {title}\n{show()}")
            except Exception as error:
                print(f"=== {title}: {error}")
        raise
