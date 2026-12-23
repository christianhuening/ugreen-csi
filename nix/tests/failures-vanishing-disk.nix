# The NAS takes a volume away while its node unstages it, as a restart of the NAS does. At whatever moment the disk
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

    with subtest("a disk that vanishes right before any step of unstage counts as gone"):
        for number, step in enumerate(["write-back", "unmount", "ask-for-use", "delete-connection"]):
            volume.mount("pod")
            if number > 0:
                t.assertEqual(volume.read("pod", "number"), str(number - 1))
            volume.write("pod", "number", str(number))
            volume.unpublish(volume.pod("pod"))
            start_waiting_plugin(client, step)
            unstaging = volume.unstage_in_background()
            wait_until_step(client, step)
            t.assertEqual(volume.connections(), [volume.context["subsystemNqn"]])
            client.succeed("echo 1 | tee /sys/class/nvme/nvme*/reconnect_delay")
            nas.succeed(f"ugreen-csi agent detach {volume.volume_id}")
            client.wait_until_fails("grep . /sys/class/nvme/nvme*/subsysnqn", timeout=SOON)
            t.assertTrue(unstaging.is_running())
            let_plugin_go_on(client)
            unstaging.answer()
            volume.expect_gone()
        start_plugin(client)

    with subtest("a disk that vanishes at any moment while much is written back counts as gone"):
        # In seconds, how much earlier the detach begins than the unstage. The kernel drops the disk about one second
        # after the detach.
        for head_start in [1.5, 1.2, 1.1, 1, 0.9, 0.5, 0, -0.02, -0.04, -0.06, -0.08, -0.1, -0.15, -0.2, -0.3]:
            volume.mount("pod")
            t.assertEqual(volume.read("pod", "number"), "3")
            client.succeed(f"dd if=/dev/urandom of={volume.pod('pod')}/large bs=1M count=20 status=none")
            volume.unpublish(volume.pod("pod"))
            client.succeed("echo 1 | tee /sys/class/nvme/nvme*/reconnect_delay")
            nas.succeed(
                "rm --force /tmp/detached",
                f"(sleep {max(0, -head_start)}; ugreen-csi agent detach {volume.volume_id} && touch /tmp/detached)"
                " > /dev/null 2>&1 &",
            )
            client.succeed(f"sleep {max(0, head_start)}")
            volume.unstage()
            volume.expect_gone()
            nas.wait_until_succeeds("test -e /tmp/detached", timeout=SOON)
        hits = plugin_log(client).count("the disk has disappeared while it was written back")
        log.info(f"{hits} times, the disk has vanished during the write-back")
        t.assertGreaterEqual(hits, 5)

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
