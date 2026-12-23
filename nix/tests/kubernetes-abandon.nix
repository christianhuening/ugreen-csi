# The NAS stays away while a volume has unwritten data, and somebody ends the node plugin. The process that writes back
# hangs in the kernel, so Kubernetes can neither restart the plugin's container nor end its pod. Nothing may get lost by
# that, and `node abandon`, the only way to give such a volume up, has to stay possible with the commands of
# docs/operations.md, without a restart of the node.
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
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/writer_pods.py}

    # A process that waits in the kernel and cannot be killed.
    HANGING_WRITE_BACK = "ps -eo state,args | grep '^D .*node-helper sync'"
    # What the guide has in its commands.
    EXAMPLE_NODE_POD = "ugreen-csi-node-abcde"
    EXAMPLE_VOLUME = "c49f7492-b056-5a64-bf87-0008eb674168"


    def node_pod() -> str:
        """The name of the only node pod."""
        [name] = kubectl(
            f"--namespace {NAMESPACE} get pods --selector app.kubernetes.io/component=node --output name"
        ).split()
        return name.removeprefix("pod/")


    def abandon(answer: str) -> tuple[int, str]:
        """Runs `node abandon` as the guide says, and types an answer."""
        command = guide_command(
            "kubectl --namespace ugreen-csi exec",
            EXAMPLE_VOLUME,
            {EXAMPLE_NODE_POD: node_pod(), EXAMPLE_VOLUME: volume},
        )
        return node1.execute(f"{command} 2>&1 <<< {answer}", timeout=timedelta(minutes=4))


    def start_pod(name: str) -> str:
        """Starts a pod with the volume and returns what is in its file."""
        apply(pod(name, node1, "data", "sleep infinity"))
        wait_until_ready(name, timeout=timedelta(minutes=5))
        status, content = in_pod(name, "touch /data/file && cat /data/file")
        t.assertEqual(status, 0, content)
        return content


    def leave_unwritten(pod_name: str, line: str) -> None:
        """Deletes a pod that has written a line, and cuts the NAS off while the node writes everything back. The line
        waits in the node's memory."""
        # Linux writes the large file back first. That takes 40 seconds, longer than the pod needs to end.
        node1.succeed("tc qdisc add dev eth1 root netem rate 4mbit")
        command = f"dd if=/dev/zero of=/data/large bs=1M count=20 status=none && echo {line} >> /data/file"
        t.assertEqual(in_pod(pod_name, command), (0, ""))
        kubectl(f"delete pod {pod_name} --wait=false")
        node1.wait_until_succeeds("pgrep --full '[n]ode-helper sync'", timeout=SOON)
        nas.block()
        node1.succeed("tc qdisc delete dev eth1 root")
        node1.wait_until_succeeds(HANGING_WRITE_BACK, timeout=timedelta(minutes=2))


    def kill_plugin() -> None:
        """Kills the node plugin. After that, `node abandon` cannot start in its container, as the guide says."""
        node1.succeed("kill -KILL $(pgrep --full '^/bin/ugreen-csi node ')")
        # Something harmless first: as long as the container can be entered, the command would give the volume up.
        node1.wait_until_fails(
            f"kubectl --namespace {NAMESPACE} exec {node_pod()} --container driver -- ugreen-csi --version", timeout=SOON
        )
        status, message = abandon(volume)
        t.assertNotEqual(status, 0)
        t.assertRegex(message, "failed to exec in container|cannot exec in a stopped")


    def replace_node_pod() -> None:
        """Deletes the node pod by force, as the guide says, and waits for the next one."""
        old_pod = node_pod()
        node1.succeed(
            guide_command("kubectl --namespace ugreen-csi delete pod", "--force", {EXAMPLE_NODE_POD: old_pod})
        )
        node1.wait_until_succeeds(
            f"kubectl --namespace {NAMESPACE} get pods --output name"
            f" | grep ugreen-csi-node- | grep --invert-match {old_pod}",
            timeout=SOON,
        )
        wait_until_ready(node_pod(), NAMESPACE)


    with explained():
        with subtest("a volume has unwritten data, and the NAS is away"):
            install()
            apply(claim("data", "100Mi"))
            t.assertEqual(start_pod("first"), "")
            volume = volume_of("data")
            t.assertEqual(in_pod("first", "echo stored >> /data/file && sync /data/file"), (0, ""))
            leave_unwritten("first", "waiting")

        with subtest("the node plugin is killed, and its container cannot start again"):
            kill_plugin()
            # Kubernetes notices that the plugin does not answer.
            kubectl(
                f"--namespace {NAMESPACE} wait --for=condition=Ready=false pod/{node_pod()} --timeout=90s",
                timeout=timedelta(minutes=2),
            )

        with subtest("a new node pod starts beside the old one, and nothing gets lost by that"):
            replace_node_pod()
            # The new plugin gives nothing up either.
            log_of_new_plugin = f"/var/lib/pod-logs/{NAMESPACE}_{node_pod()}_*/driver/*.log"
            node1.wait_until_succeeds(
                f"grep 'NodeUnpublishVolume failed .*code=Unavailable' {log_of_new_plugin}", timeout=timedelta(minutes=3)
            )
            node1.succeed(HANGING_WRITE_BACK)
            t.assertEqual(len(connections(node1)), 1)
            nas.unblock()
            t.assertEqual(start_pod("second"), "stored\nwaiting\n")
            # Until here the pod may have read that from the node's memory.
            t.assertEqual(in_pod("second", "sync /data/file"), (0, ""))

        with subtest("the same when a node pod was deleted without force, as in an update, and its plugin has ended"):
            leave_unwritten("second", "given-up")
            kubectl(f"--namespace {NAMESPACE} delete pod {node_pod()} --wait=false")
            # Kubernetes does the same when the plugin takes too long to end.
            kill_plugin()
            node1.succeed(HANGING_WRITE_BACK)
            replace_node_pod()

        with subtest("the volume is given up only after a confirmation"):
            status, message = abandon("yes")
            t.assertNotEqual(status, 0)
            t.assertIn("this is not the ID of the volume, so nothing was changed", message)
            t.assertEqual(len(connections(node1)), 1)
            status, message = abandon(volume)
            t.assertEqual(status, 0, message)
            t.assertIn("Done. What had not reached the NAS is lost.", message)

        with subtest("nothing of the volume stays on the node, also not in the old node pods"):
            # The pod keeps its directory until the kubelet asks again, which takes two minutes at most.
            kubectl("wait pod second --for=delete --timeout=180s", timeout=timedelta(minutes=4))
            check_nothing_left(node1)
            node1.wait_until_fails("pgrep --full '[n]ode-helper'", timeout=SOON)
            node1.wait_until_succeeds(
                "[ $(k3s crictl pods --quiet --namespace ugreen-csi --name ugreen-csi-node- | wc --lines) = 1 ]",
                timeout=timedelta(minutes=2),
            )

        with subtest("when the NAS is back, the volume can be used again, without what was given up"):
            nas.unblock()
            t.assertEqual(start_pod("third"), "stored\nwaiting\n")

        with subtest("a volume that is given up under a running pod comes back to it and can still grow"):
            status, message = abandon(volume)
            t.assertEqual(status, 0, message)
            t.assertIn("The pods named above now get errors", message)
            t.assertNotEqual(in_pod("third", "cat /data/file")[0], 0)
            request = {"spec": {"resources": {"requests": {"storage": "200Mi"}}}}
            kubectl(f"patch persistentvolumeclaim data --patch '{json.dumps(request)}'")
            kubectl(
                "wait persistentvolumeclaim data --for=jsonpath='{.status.capacity.storage}'=200Mi --timeout=300s",
                timeout=timedelta(minutes=6),
            )
            kubectl("delete pod third")
            t.assertEqual(start_pod("fourth"), "stored\nwaiting\n")
            check_answers_to_kubelet()
  '';
}
