# The normal life of a volume in Kubernetes, with everything installed as an owner does it.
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
    node2 = kubernetes.worker;
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}

    # Adds the time as a new line to a file about ten times per second, and ends when that fails.
    WRITER = "while date +%s.%N >> /data/lines && sync /data/lines; do sleep 0.1; done"


    def lines(pod_name: str) -> list[str]:
        status, output = in_pod(pod_name, "cat /data/lines")
        t.assertEqual(status, 0, output)
        return output.split()


    def longest_pause(times: list[str]) -> float:
        seconds = [float(line) for line in times]
        return max(later - earlier for earlier, later in zip(seconds, seconds[1:]))


    def node_pods() -> set[str]:
        pods = kubectl(f"--namespace {NAMESPACE} get pods --output name")
        return {name for name in pods.split() if "ugreen-csi-node-" in name}


    with explained():
        with subtest("everything is installed as an owner does it, and is in place"):
            install()
            status = agent("status")
            print(status)
            checks = status.split("\n\n")[1].splitlines()
            t.assertGreaterEqual(len(checks), 12)
            for check in checks:
                t.assertRegex(check, "^ok ")
            for node in cluster_nodes():
                [registered] = get(f"csinode/{node.name}")["spec"]["drivers"]
                t.assertEqual((registered["name"], registered["nodeID"]), (DRIVER, node.name))

        with subtest("a claim and a pod are enough to get a volume, which belongs to the pod's group"):
            apply(claim("data", "100Mi"))
            apply(claim("other", "50Mi"))
            apply(pod("writer", node1, "data", WRITER))
            apply(pod("other", node2, "other", WRITER))
            for name in ["writer", "other"]:
                wait_until_ready(name)
            volume, other_volume = volume_of("data"), volume_of("other")
            listed = listed_volume(volume)
            t.assertRegex(listed.pop("AGE"), "^[0-9]+m$")
            t.assertEqual(
                listed,
                {"VOLUME": volume, "SIZE": "100 MiB", "CLAIM": "default/data", "STATE": "attached to node1"},
            )
            # The pod runs as user 1000. The directory and what is new in it belong to the group.
            t.assertEqual(in_pod("writer", "stat --format='%u %g %A' /data"), (0, "0 2000 drwxrwsr-x\n"))
            t.assertEqual(in_pod("writer", "stat --format='%u %g' /data/lines"), (0, "1000 2000\n"))

        with subtest("an ordinary pod does not reach the storage port, but its node does"):
            t.assertNotEqual(in_pod("writer", f"timeout 5 bash -c '</dev/tcp/{NAS_ADDRESS}/4420'")[0], 0)
            t.assertTrue(host_reaches(node1, 4420))
            # So it is the port that is closed to the pod, and not the way to the NAS.
            t.assertEqual(in_pod("writer", f"timeout 30 bash -c '</dev/tcp/{NAS_ADDRESS}/7420'"), (0, ""))

        with subtest("the volume grows while the pod uses it"):
            before = pod_state("writer")
            request = {"spec": {"resources": {"requests": {"storage": "200Mi"}}}}
            kubectl(f"patch persistentvolumeclaim data --patch '{json.dumps(request)}'")
            kubectl(
                "wait persistentvolumeclaim data --for=jsonpath='{.status.capacity.storage}'=200Mi --timeout=180s",
                timeout=timedelta(minutes=4),
            )
            status, mebibytes = in_pod("writer", "df --output=size --block-size=1M /data | tail --lines=1")
            t.assertGreater(int(mebibytes), 150)
            t.assertEqual(listed_volume(volume)["SIZE"], "200 MiB")
            t.assertEqual(pod_state("writer"), before)

        with subtest("an update of the node pods does not disturb a pod that uses a volume"):
            old_pods = node_pods()
            count = len(lines("writer"))
            # A busy computer can stop the whole machine for some seconds. This clock stands still then as well.
            node1.succeed(
                "systemd-run --unit=clock --setenv=PATH=\"$PATH\""
                " bash -c 'while date +%s.%N >> /run/clock; do sleep 0.1; done'"
            )
            node1.succeed(
                f"helm upgrade ugreen-csi {CHART} --namespace {NAMESPACE} --set storage.address={NAS_ADDRESS}"
                " --set node.resources.requests.memory=17Mi"
            )
            wait_for_driver()
            t.assertEqual(len(node_pods()), 2)
            t.assertEqual(node_pods() & old_pods, set())
            # A pause that still lasts would not be seen.
            node1.wait_until_succeeds(
                f"kubectl exec writer -- bash -c '[ $(wc --lines < /data/lines) -gt {len(lines('writer')) + 10} ]'",
                timeout=SOON,
            )
            times = lines("writer")[count - 1 :]
            pause = longest_pause(times)
            pause_of_machine = longest_pause(node1.succeed("cat /run/clock").split())
            print(f"RESULT the longest pause during the update: writer {pause:.1f} s, machine {pause_of_machine:.1f} s")
            # After a broken connection, the kernel waits for 5 seconds before it connects again.
            t.assertLess(pause - pause_of_machine, 4)
            t.assertEqual(pod_state("writer"), before)

        # What follows for this volume takes minutes. The rest of the test goes on meanwhile.
        with subtest("the owner detaches a volume that is in use"):
            other_before = pod_state("other")
            other_lines = lines("other")
            t.assertIn("is detached", agent(f"detach {other_volume}"))
            detached_at = time.monotonic()

        with subtest("the data moves with the pod to the other node, and nothing stays behind"):
            written = lines("writer")
            kubectl("delete pod writer")
            apply(pod("moved", node2, "data", WRITER))
            wait_until_ready("moved", timeout=timedelta(minutes=2))
            t.assertEqual(lines("moved")[: len(written)], written)
            t.assertEqual(listed_volume(volume)["STATE"], "attached to node2")
            t.assertEqual(node1.succeed("ls /sys/class/nvme"), "")
            t.assertEqual(node1.succeed("grep ' /dev/nvme' /proc/self/mountinfo || true"), "")
            t.assertEqual(node1.succeed(f"find /var/lib/kubelet -name '*{volume}*'"), "")

        with subtest("a deleted claim leaves its volume on the NAS until the owner deletes it there"):
            delete = f"docker exec --interactive ugreen-csi-agent ugreen-csi agent delete {volume} 2>&1 <<< "
            t.assertIn("has to be detached first", nas.fail(delete + volume))
            volume_name = get("persistentvolumeclaim/data")["spec"]["volumeName"]
            kubectl("delete pod moved")
            kubectl("delete persistentvolumeclaim data")
            kubectl(f"wait persistentvolume {volume_name} --for=jsonpath='{{.status.phase}}'=Released --timeout=50s")
            wait_until_detached(volume_name)
            kubectl(f"delete persistentvolume {volume_name}")
            t.assertEqual(listed_volume(volume)["STATE"], "detached")
            t.assertIn("nothing was deleted", nas.fail(delete + other_volume))
            t.assertIn("is deleted", nas.succeed(delete + volume))
            t.assertNotIn(volume, agent("volumes"))
            nas.fail(f"test -e {DIRECTORY}/volumes/{volume}")

        with subtest("Kubernetes brings the detached volume back to its pod"):
            node1.wait_until_succeeds(
                f"kubectl exec other -- bash -c '[ $(wc --lines < /data/lines) -gt {len(other_lines) + 50} ]'",
                timeout=RECOVERY,
            )
            print(f"RESULT back {time.monotonic() - detached_at:.0f} s after `agent detach`")
            t.assertEqual(lines("other")[: len(other_lines)], other_lines)
            t.assertEqual(pod_state("other")[0], other_before[0])
            # So it really was detached.
            t.assertEqual(volume_record(other_volume)["last_generation"], 2)
            t.assertEqual(listed_volume(other_volume)["STATE"], "attached to node2")

        with subtest("no call was refused for a missing right, and none got an answer that the kubelet misreads"):
            sidecars = pod_logs(f"{NAMESPACE}_ugreen-csi-controller-*/*er")
            t.assertIn("ugreen-csi.huenix.de", sidecars)
            t.assertNotIn("forbidden", sidecars)
            check_answers_to_kubelet()
  '';
}
