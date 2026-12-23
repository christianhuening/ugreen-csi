# Only the storage port of the NAS is cut off while a pod is deleted that has written something without waiting for the
# NAS. Then the kubelet restarts. It knows only the volumes that it finds in the directories of pods, and Kubernetes
# detaches every other one, so the pod has to keep its directory until everything has arrived. Afterwards the same, but a
# person gives the volume up.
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
    node1 = kubernetes.server;
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}


    def leave_unwritten(pod_name: str, line: str) -> None:
        """Cuts the storage port off, and deletes a pod that has written a line since. The agent still answers, so
        Kubernetes could detach the volume at any time."""
        node1.succeed(
            "nft 'add table inet test; add chain inet test output { type filter hook output priority 0; }'",
            f"nft add rule inet test output ip daddr {NAS_ADDRESS} tcp dport 4420 drop",
        )
        t.assertEqual(in_pod(pod_name, f"echo {line} >> /data/file"), (0, ""))
        node1.wait_until_succeeds("grep connecting /sys/class/nvme/*/state", timeout=SOON)
        failures = failed_calls("NodeUnpublishVolume")
        kubectl(f"delete pod {pod_name} --wait=false")
        wait_for_another("NodeUnpublishVolume", failures)


    def open_storage_port() -> None:
        node1.succeed("nft delete table inet test")


    def failed_calls(call: str) -> list[str]:
        """What the node plugin has said about them."""
        return [line for line in node_plugin_log().splitlines() if f" {call} failed " in line]


    def wait_for_another(call: str, before: list[str]) -> None:
        """Waits until the kubelet has asked once more, in vain."""
        deadline = time.monotonic() + 150
        while len(failures := failed_calls(call)) == len(before):
            t.assertLess(time.monotonic(), deadline, f"{call} did not fail")
            time.sleep(0.5)
        t.assertIn("the connection to the NAS is down", failures[-1])
        t.assertIn(f"`ugreen-csi node abandon {volume}`", failures[-1])


    def expect_held(pod_name: str) -> None:
        """The deleted pod is still there, and with it the volume."""
        t.assertIn("deletionTimestamp", get(f"pod/{pod_name}")["metadata"])
        t.assertIn(volume, str(get("node/node1")["status"].get("volumesInUse")))
        t.assertEqual(attachments(), attached)
        t.assertEqual(listed_volume(volume)["STATE"], "attached to node1")
        t.assertNotIn("ControllerUnpublishVolume", controller_log())


    def wait_until_released(pod_name: str) -> None:
        """Waits until the pod and the attachment are gone."""
        started = time.monotonic()
        # The kubelet asks again after two minutes at the latest.
        kubectl(f"wait pod {pod_name} --for=delete --timeout=180s", timeout=timedelta(minutes=4))
        print(f"RESULT the pod {pod_name} is gone after {time.monotonic() - started:.0f} s")
        wait_until_detached(volume_name)
        print(f"RESULT its volume is detached after {time.monotonic() - started:.0f} s")


    with explained():
        with subtest("a pod uses a volume"):
            install()
            apply(claim("data", "100Mi"))
            apply(pod("first", node1, "data", "echo first > /data/file && sync /data/file && sleep infinity"))
            wait_until_ready("first")
            volume = volume_of("data")
            volume_name = get("persistentvolumeclaim/data")["spec"]["volumeName"]
            attached = attachments()
            t.assertEqual(attached.count(" true\n"), 1)

        with subtest("the pod is deleted while its last line has not reached the NAS, and it stays"):
            leave_unwritten("first", "second")
            expect_held("first")
            print(f"RESULT {kubectl('get pod first')}\n{kubectl('describe pod first')}")

        with subtest("the kubelet restarts and does not forget the volume"):
            failures = failed_calls("NodeUnpublishVolume")
            node1.succeed("systemctl restart k3s", timeout=timedelta(minutes=3))
            node1.wait_until_succeeds("kubectl get node node1", timeout=timedelta(minutes=2))
            wait_for_another("NodeUnpublishVolume", failures)
            # When the volume was forgotten, Kubernetes detached it 16 to 37 seconds after the restart.
            time.sleep(60)
            expect_held("first")

        with subtest("when the NAS can be reached again, the pod goes, and the next one has everything"):
            open_storage_port()
            wait_until_released("first")
            apply(pod("next", node1, "data", "sleep infinity"))
            wait_until_ready("next", timeout=timedelta(minutes=2))
            t.assertEqual(in_pod("next", "cat /data/file"), (0, "first\nsecond\n"))
            attached = attachments()

        with subtest("the next pod stays as well, until a person gives its last line up"):
            leave_unwritten("next", "third")
            t.assertIn("deletionTimestamp", get("pod/next")["metadata"])
            t.assertEqual(attachments(), attached)
            output = kubectl(
                f"--namespace {NAMESPACE} exec daemonset/ugreen-csi-node --container driver --"
                f" ugreen-csi node abandon {volume} --confirm {volume}",
                timeout=timedelta(minutes=4),
            )
            t.assertIn("IS LOST", output)
            wait_until_released("next")
            t.assertIn("the disk is gone. Whatever had not reached the NAS before that is lost", node_plugin_log())

        with subtest("the volume works again, without the line that was given up"):
            open_storage_port()
            apply(pod("last", node1, "data", "sleep infinity"))
            wait_until_ready("last", timeout=timedelta(minutes=2))
            t.assertEqual(in_pod("last", "cat /data/file"), (0, "first\nsecond\n"))
  '';
}
