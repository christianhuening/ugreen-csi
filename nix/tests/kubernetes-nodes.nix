# A node is cut off while a pod writes to its volume, and for Kubernetes it is dead. With the commands of
# docs/operations.md, the volume moves to the other node. Then the dead node comes back with writes that it still wants
# to do, and none of them may arrive. At the end, a node without the node plugin gets no pod with a volume.
{
  lib,
  pkgs,
  machines,
  self,
  ...
}:

let
  kubernetes = import ../vm/kubernetes.nix {
    inherit
      lib
      pkgs
      machines
      self
      ;
  };
in
{
  nodes = {
    nas = kubernetes.nas;
    node1.imports = [
      kubernetes.server
      kubernetes.guide
    ];
    node2 = kubernetes.worker;
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/writer_pods.py}

    WRITERS = "pods --selector app=writer --field-selector spec.nodeName="


    def writer_for_any_node() -> dict[str, Any]:
        """A Deployment with one pod that writes, on the node that Kubernetes chooses."""
        spec = writer("writer", node1, "data")["spec"]
        del spec["nodeSelector"]
        labels = {"app": "writer"}
        return {
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "writer"},
            "spec": {
                "replicas": 1,
                "strategy": {"type": "Recreate"},
                "selector": {"matchLabels": labels},
                "template": {"metadata": {"labels": labels}, "spec": spec},
            },
        }


    def wait_for_writer(node: BaseMachine) -> str:
        """Waits until the writer runs on a node and has stored something, and returns the name of its pod."""
        pods = f"{WRITERS}{node.name}"
        node1.wait_until_succeeds(
            f"kubectl wait {pods} --for=condition=Ready --timeout=1s", timeout=timedelta(minutes=3)
        )
        name = kubectl(f"get {pods} --output jsonpath='{{.items[*].metadata.name}}'")
        wait_for_more_lines(name)
        return name


    def use_node_plugin_on(nodes: list[BaseMachine]) -> None:
        """Changes the chart's setting for the nodes that get the node plugin, as the guide for the installation says."""
        names = [node.name for node in nodes]
        expression = {"key": "kubernetes.io/hostname", "operator": "In", "values": names}
        terms = {"nodeSelectorTerms": [{"matchExpressions": [expression]}]}
        affinity = {"nodeAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": terms}}
        node1.succeed(
            f"helm upgrade ugreen-csi {CHART} --namespace {NAMESPACE} --reuse-values"
            f" --set-json {shlex.quote(f'node.affinity={json.dumps(affinity)}')}"
        )
        for node in cluster_nodes():
            drivers = f"kubectl get csinode {node.name} --output jsonpath='{{.spec.drivers[*].name}}'"
            expected = DRIVER if node in nodes else ""
            node1.wait_until_succeeds(f'[ "$({drivers})" = "{expected}" ]', timeout=timedelta(minutes=2))


    with explained():
        with subtest("a pod writes on node2, and node2 is cut off"):
            install()
            apply(claim("data", "100Mi"))
            kubectl("cordon node1")
            apply(writer_for_any_node())
            first_pod = wait_for_writer(node2)
            kubectl("uncordon node1")
            volume = volume_of("data")
            directory = pod_directory(first_pod, "data")
            node2.block()
            # Waits in the memory of node2.
            node2.succeed(f"echo queued > {directory}/queued")

        with subtest("Kubernetes takes the node for dead, but does not move the volume by itself"):
            kubectl("wait node node2 --for=condition=Ready=unknown --timeout=150s", timeout=timedelta(minutes=3))
            t.assertEqual(listed_volume(volume)["STATE"], "attached to node2")
            t.assertEqual(attachments().count(" true\n"), 1)
            first_lines = confirmed_lines(first_pod)

        with subtest("with the mark for a dead node, the pod starts on the other one, with everything that was stored"):
            marked_at = time.monotonic()
            node1.succeed(guide_command("kubectl taint nodes node-2", "NoExecute", {"node-2": "node2"}))
            second_pod = wait_for_writer(node1)
            print(f"RESULT the pod writes on node1 {time.monotonic() - marked_at:.0f} s after the mark")
            t.assertEqual(listed_volume(volume)["STATE"], "attached to node1")
            check_lines(second_pod, "writer-*")
            # node2 does not know anything of all this yet, and still wants to write.
            t.assertEqual(len(connections(node2)), 1)
            node2.succeed("ps -C sync -o state= | grep D")

        with subtest("node2 comes back, is refused and drops the disk"):
            node2.unblock()
            returned_at = time.monotonic()
            node2.wait_until_fails("cat /sys/class/nvme/*/subsysnqn", timeout=timedelta(minutes=3))
            print(f"RESULT node2 has dropped the disk {time.monotonic() - returned_at:.0f} s after its return")
            node2.wait_until_fails("grep ' /dev/nvme' /proc/self/mountinfo", timeout=timedelta(minutes=3))
            node2.wait_until_fails("pgrep --full '[/]data/lines'", timeout=SOON)
            t.assertEqual(confirmed_lines(first_pod), first_lines)
            wait_for_more_lines(second_pod)

        with subtest("node2 can be used again, and nothing that it still wanted to write has arrived"):
            kubectl("wait node node2 --for=condition=Ready --timeout=120s", timeout=timedelta(minutes=3))
            node1.succeed(guide_command("kubectl taint nodes node-2", "NoExecute-", {"node-2": "node2"}))
            kubectl("cordon node1")
            kubectl(f"delete pod {second_pod}")
            third_pod = wait_for_writer(node2)
            kubectl("uncordon node1")
            t.assertEqual(in_pod(third_pod, "ls /data"), (0, "lines\nlost+found\n"))
            lines = check_lines(third_pod, "writer-*")
            [start] = {line.split()[0] for line in first_lines}
            from_first_pod = [line for line in lines if line.startswith(start)]
            t.assertEqual(lines[: len(from_first_pod)], from_first_pod)
            # The line that was on its way when the network was cut may have arrived without an answer.
            t.assertIn(len(from_first_pod) - len(first_lines), [0, 1])
            check_answers_to_kubelet()
            kubectl("delete deployment writer")

        with subtest("a node without the node plugin gets no pod with a volume"):
            use_node_plugin_on([node1])
            for name, node in {"pending": node2, "running": node1}.items():
                apply(claim(name, "100Mi"))
                apply(pod(name, node, name, "sleep infinity"))
            wait_until_ready("running")
            why = kubectl("get pod pending --output jsonpath='{.status.conditions[?(@.type==\"PodScheduled\")].message}'")
            print(f"RESULT {why}")
            t.assertIn("CSI", why)
            t.assertNotIn("nodeName", get("pod/pending")["spec"])

        with subtest("as soon as the node has the node plugin, the pod starts"):
            use_node_plugin_on([node1, node2])
            wait_until_ready("pending", timeout=timedelta(minutes=3))
  '';
}
