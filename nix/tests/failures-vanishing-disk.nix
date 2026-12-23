# The NAS takes a volume away while it leaves its node, as a restart of the NAS does. At whatever moment the disk
# vanishes, the node cleans up, and nobody has to give anything up.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  cluster = import ../vm/cluster.nix { inherit self; };
in
{
  nodes = {
    nas.imports = [
      machines.nas
      agent.nas
    ];
    client.imports = [
      machines.client
      agent.node
      cluster.node
    ];
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}

    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 64))

    # All steps that take a volume off a node, by the call that they belong to, as in src/node/step.rs.
    STEPS = [("unpublish", step) for step in ["write-back", "unpublish"]]
    STEPS += [("unstage", step) for step in ["write-back", "unmount", "ask-for-use", "delete-connection"]]

    with subtest("a disk that vanishes right before any of these steps counts as gone"):
        for number, (leave, step) in enumerate(STEPS):
            volume.mount("pod")
            if number > 0:
                t.assertEqual(volume.read("pod", "number"), str(number - 1))
            volume.write("pod", "number", str(number))
            if leave == "unstage":
                volume.unpublish(volume.pod("pod"))
            start_waiting_plugin(client, step)
            running = volume.unstage_in_background() if leave == "unstage" else volume.unpublish_in_background("pod")
            wait_until_step(client, step)
            t.assertEqual(volume.connections(), [volume.context["subsystemNqn"]])
            client.succeed("echo 1 | tee /sys/class/nvme/nvme*/reconnect_delay")
            nas.succeed(f"ugreen-csi agent detach {volume.volume_id}")
            client.wait_until_fails("grep . /sys/class/nvme/nvme*/subsysnqn", timeout=SOON)
            t.assertTrue(running.is_running())
            let_plugin_go_on(client)
            running.answer()
            if leave == "unpublish":
                volume.unstage()
            volume.expect_gone()
        start_plugin(client)

    with subtest("a disk that vanishes at any moment while much is written back counts as gone"):
        # With this limit, writing the 20 MiB back takes at least 1.7 seconds, however fast this computer is.
        client.succeed("tc qdisc add dev eth1 root netem rate 100mbit")
        # In seconds, how much earlier the detach begins than the call for the pod. If it comes first, the connection is
        # down, and the node does not begin to write back. The kernel drops the disk about one second after the detach.
        for head_start in [0.5, 0, -0.05, -0.1, -0.2, -0.3, -0.4, -0.5, -0.6, -0.8, -1, -1.2]:
            volume.mount("pod")
            t.assertEqual(volume.read("pod", "number"), str(len(STEPS) - 1))
            client.succeed(f"dd if=/dev/urandom of={volume.pod('pod')}/large bs=1M count=20 status=none")
            client.succeed("echo 1 | tee /sys/class/nvme/nvme*/reconnect_delay")
            nas.succeed(
                "rm --force /tmp/detached",
                f"(sleep {max(0, -head_start)}; ugreen-csi agent detach {volume.volume_id} && touch /tmp/detached)"
                " > /dev/null 2>&1 &",
            )
            client.succeed(f"sleep {max(0, head_start)}")
            repeat_while_down(lambda: volume.unpublish(volume.pod("pod")))
            repeat_while_down(volume.unstage)
            volume.expect_gone()
            nas.wait_until_succeeds("test -e /tmp/detached", timeout=SOON)
        client.succeed("tc qdisc delete dev eth1 root")
        hits = plugin_log(client).count("the disk has disappeared while it was written back")
        log.info(f"{hits} times, the disk has vanished during the write-back")
        t.assertGreaterEqual(hits, 5)

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
