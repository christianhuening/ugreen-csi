# The NAS crashes while pods write, and somebody deletes pods in the middle of it: by force while the NAS is away, and
# before the volume is back, to start the pod on another node. After the repair, the only pod of a volume is replaced on
# its node, and one of two pods that share a volume is deleted. Every stored line stays, and nothing is left behind.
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
      kubernetes.shortBackOff
    ];
    node2.imports = [
      kubernetes.worker
      kubernetes.shortBackOff
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}
    ${builtins.readFile ../vm/writer_pods.py}

    # After the NAS has answered. The pauses between two starts of a container are limited to 20 seconds.
    REPAIR = timedelta(minutes=5)


    with explained():
        with subtest("five pods write to four volumes"):
            install()
            for name in ["forced", "moved", "replaced"]:
                apply(claim(name, "100Mi"))
            shared = claim("shared", "100Mi")
            shared["spec"]["accessModes"] = ["ReadWriteOnce"]
            apply(shared)
            apply(writer("forced", node1, "forced"))
            for name, claim_name in {
                "moved": "moved",
                "replaced": "replaced",
                "shared-first": "shared",
                "shared-second": "shared",
            }.items():
                apply(writer(name, node2, claim_name))
            for name in ["forced", "moved", "replaced", "shared-first", "shared-second"]:
                wait_until_ready(name, timeout=timedelta(minutes=3))
                wait_for_more_lines(name)
            before = {name: pod_state(name) for name in ["replaced", "shared-first", "shared-second"]}

        with subtest("the NAS crashes, and meanwhile a pod is deleted by force and created again"):
            nas.crash()
            kubectl("delete pod forced --force")
            apply(writer("forced", node1, "forced"))
            time.sleep(20)
            t.assertFalse(get("pod/forced")["status"].get("containerStatuses", [{}])[0].get("ready", False))
            nas.start()
            wait_until_nas_answers()

        with subtest("before its volume is back, a pod is deleted and starts on the other node"):
            moved_volume = volume_of("moved")
            kubectl("delete pod moved --wait=false")
            apply(writer("moved-away", node1, "moved"))
            # The first attachment has the generation 1.
            t.assertNotIn(f"{moved_volume}:2", "\n".join(connections(node2)))

        with subtest("all pods write again, and nothing that was stored is lost"):
            answered_at = time.monotonic()
            for name in ["forced", "moved-away", "replaced", "shared-first", "shared-second"]:
                wait_for_more_lines(name, timeout=REPAIR)
                print(f"RESULT {name} writes {time.monotonic() - answered_at:.0f} s after the NAS or earlier")
            check_lines("forced", "forced")
            check_lines("moved-away", "moved*")
            check_lines("replaced", "replaced")
            check_lines("shared-first", "shared-*")
            check_lines("shared-second", "shared-*")
            for name, (uid, _, _) in before.items():
                t.assertEqual(pod_state(name)[0], uid)
            t.assertEqual(listed_volume(moved_volume)["STATE"], "attached to node1")

        with subtest("after the repair, the only pod of a volume is replaced on its node"):
            kubectl("delete pod replaced")
            apply(writer("replaced", node2, "replaced"))
            wait_for_more_lines("replaced", timeout=timedelta(minutes=2))
            check_lines("replaced", "replaced")

        with subtest("after the repair, one of two pods is deleted, and the other one goes on"):
            second = pod_state("shared-second")
            kubectl("delete pod shared-first")
            wait_for_more_lines("shared-second")
            t.assertEqual(pod_state("shared-second"), second)
            check_lines("shared-second", "shared-*")

        with subtest("nothing is left on the nodes when all pods are gone"):
            kubectl("delete pod forced moved-away replaced shared-second")
            node1.wait_until_fails("kubectl get volumeattachments --output name | grep .", timeout=timedelta(minutes=2))
            for node in cluster_nodes():
                check_nothing_left(node)
            for claim_name in ["forced", "moved", "replaced", "shared"]:
                t.assertEqual(listed_volume(volume_of(claim_name))["STATE"], "detached")
            check_answers_to_kubelet()
  '';
}
