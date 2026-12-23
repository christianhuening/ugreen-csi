# The network between the cluster and the NAS is cut for longer than any call may take, while the NAS keeps running. A
# database waits, and so do the kubelet's probe, a volume that is being mounted and one that is being unmounted.
# Afterwards everything goes on, the database in the same container, and nothing is lost.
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
      kubernetes.postgres
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}

    # Longer than every time limit: the controller waits 110 seconds for the agent, the node plugin up to 60 seconds for
    # each step, and the kubelet 120 seconds for the plugin. But after six and a half minutes, the kubelet would give
    # the container with the hanging probe up.
    LENGTH_OF_CUT = 200


    with explained():
        database = Database("database")
        with subtest("a database and a pod use volumes of the NAS, and there is a third volume"):
            install()
            for name in ["leaving", "starting"]:
                apply(claim(name, "100Mi"))
            apply(pod("leaving", node1, "leaving", "echo first > /data/file && sync /data/file && sleep infinity"))
            database.create()
            database.wait_until_created()
            database.start_writing()
            wait_until_ready("leaving")
            kubectl("wait persistentvolumeclaim starting --for=jsonpath='{.status.phase}'=Bound --timeout=60s")
            before = database.state()

        with subtest("the network is cut while a volume is being mounted"):
            # Makes the check of the file system take long enough.
            node1.succeed(
                "tc qdisc add dev eth1 root netem delay 100ms",
                "nft 'add table inet test; add chain inet test output { type filter hook output priority 0; }'",
            )
            apply(pod("starting", node1, "starting", "echo first > /data/file && sync /data/file && sleep infinity"))
            node1.succeed(
                "until pgrep --exact e2fsck; do sleep 0.01; done"
                f" && nft add rule inet test output ip daddr {NAS_ADDRESS} drop",
                timeout=timedelta(minutes=2),
            )
            nas.block()
            cut_at = time.monotonic()
            node1.succeed("pgrep --exact e2fsck", "tc qdisc delete dev eth1 root")
            # Stays in the node's memory.
            t.assertEqual(in_pod("leaving", "echo second >> /data/file"), (0, ""))
            t.assertEqual(in_pod(POSTGRES_POD, FORGET_PROBE_FILE, database.namespace), (0, ""))
            attached = attachments()
            t.assertEqual(attached.count(" true\n"), 3)

        with subtest("nothing is given up, however long it takes"):
            kubectl("delete pod leaving --wait=false")
            node1.wait_until_succeeds("ps -C cat -o state= | grep D", timeout=SOON)
            rows = database.confirmed_rows()
            time.sleep(LENGTH_OF_CUT - (time.monotonic() - cut_at))
            t.assertEqual(database.confirmed_rows(), rows)
            node1.succeed("ps -C cat -o state= | grep D")
            t.assertEqual(attachments(), attached)
            t.assertNotIn("ControllerUnpublishVolume", controller_log())
            t.assertRegex(controller_log(), "ListVolumes failed .*code=Unavailable")
            # Its last line has not reached the NAS yet.
            t.assertIn("deletionTimestamp", get("pod/leaving")["metadata"])
            t.assertRegex(node_plugin_log(), "NodeUnpublishVolume failed .*code=Unavailable")

        with subtest("the database goes on in the same container"):
            nas.unblock()
            node1.succeed("nft delete table inet test")
            connected_at = time.monotonic()
            database.wait_for_more_rows(1)
            print(f"RESULT the database writes {time.monotonic() - connected_at:.0f} s after the end of the cut")
            database.wait_for_more_rows()
            database.check_nothing_is_lost()
            t.assertEqual(database.state(), before)

        with subtest("the other pod starts by itself"):
            wait_until_ready("starting", timeout=timedelta(minutes=4))
            print(f"RESULT the other pod is ready {time.monotonic() - connected_at:.0f} s after the end of the cut")
            t.assertEqual(in_pod("starting", "cat /data/file"), (0, "first\n"))

        with subtest("what the deleted pod wrote last is there"):
            apply(pod("back", node1, "leaving", "sleep infinity"))
            wait_until_ready("back", timeout=timedelta(minutes=4))
            print(f"RESULT the deleted pod's volume is back {time.monotonic() - connected_at:.0f} s after the cut")
            t.assertEqual(in_pod("back", "cat /data/file"), (0, "first\nsecond\n"))
            # The kubelet has asked again while the check of the file system was still waiting for the NAS.
            t.assertIn("Aborted", check_answers_to_kubelet())
  '';
}
