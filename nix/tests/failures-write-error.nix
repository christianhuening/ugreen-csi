# The disk of the NAS refuses a write while everything else works. Linux tells the node only once that something is lost.
# Unstaging must not succeed the next time, as if nothing had happened: only a person may give the data up.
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
      {
        boot.kernelModules = [
          "dm_delay"
          "dm_mod"
        ];
      }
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
    ${builtins.readFile ../vm/disk.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}


    def break_disk_under(volume: PodVolume) -> int:
        """From now on, the disk of the NAS refuses to write a part of the file `large`. Returns where that part is."""
        file = f"{volume.pod('pod')}/large"
        client.succeed(f"dd if=/dev/zero of={file} bs=1M count=4 conv=fsync status=none")
        spot = find_spot_behind(client, file, data_file(volume.volume_id))
        change_disk(spot, "error")
        return spot


    def change_large_file(volume: PodVolume) -> None:
        """Only in the node's memory. No application asks whether it arrives."""
        within_5_seconds(
            client, f"dd if=/dev/urandom of={volume.pod('pod')}/large bs=1M count=4 conv=notrunc status=none"
        )


    def expect_kept(volume: PodVolume, *pods: str) -> None:
        """Neither these pods nor the volume can leave the node."""
        for name in pods:
            volume.expect_kept_by_pod(name, "could not be stored and is lost")
        volume.expect_kept("could not be stored and is lost")
        t.assertEqual(volume.layers(volume.staging), 1)


    def abandon(volume: PodVolume, *pods: str) -> None:
        command = f"ugreen-csi node abandon {volume.volume_id} --state-directory /var/lib/plugin"
        client.succeed(f"{command} --confirm {volume.volume_id}")
        for name in pods:
            volume.unpublish(volume.pod(name))
        volume.unstage()
        volume.expect_gone()
        volume.detach()


    set_up(NAS_ADDRESS)
    put_volume_on_mapper()
    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 64))

    with subtest("a lost write is never forgotten"):
        volume.mount("pod")
        spot = break_disk_under(volume)
        change_large_file(volume)
        for _ in range(3):
            expect_kept(volume, "pod")
        kill_plugin(client)
        expect_kept(volume, "pod")

    with subtest("also not when the disk works again and another pod uses the volume"):
        heal_disk(spot)
        volume.mount("next")
        volume.write("next", "file", "written later")
        expect_kept(volume, "next", "pod")
        # Mounting the same file system once more changes nothing about it.
        client.succeed(f"umount {volume.staging}")
        volume.show("next")
        expect_kept(volume, "next", "pod")

    with subtest("after a person has given the lost write up, the volume works again"):
        abandon(volume, "next", "pod")
        volume.mount("next")
        t.assertEqual(volume.read("next", "file"), "written later")
        volume.release("next")
        volume.expect_gone()

    with subtest("a write that is lost after the call has given up is not forgotten, although the plugin ends"):
        volume.mount("pod")
        spot = break_disk_under(volume)
        # Otherwise the node could notice before the call that the NAS is away, and not even begin to write back.
        start_waiting_plugin(client, "write-back")
        unpublishing = volume.unpublish_in_background("pod")
        wait_until_step(client, "write-back")
        nas.block()
        change_large_file(volume)
        let_plugin_go_on(client)
        volume.expect_refused(unpublishing.answer, "has not finished in time and is still running")
        # As when a new version is installed. In Kubernetes, the plugin has more time to end than in the other tests.
        client.succeed(
            "mkdir --parents /run/systemd/system/node-plugin.service.d",
            "printf '[Service]\nTimeoutStopSec=60\n' > /run/systemd/system/node-plugin.service.d/time.conf",
            "systemctl daemon-reload",
            "systemctl stop --no-block node-plugin; sleep 2",
        )
        t.assertIn("deactivating", client.succeed("systemctl is-active node-plugin || true"))
        nas.unblock()
        client.wait_until_fails("systemctl is-active node-plugin | grep deactivating", timeout=RECONNECT)
        client.succeed("systemctl start node-plugin")
        client.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)
        for _ in range(2):
            expect_kept(volume, "pod")

    with subtest("when the disk is gone, nobody has to give the lost write up, but the log still tells of it"):
        heal_disk(spot)
        client.succeed("echo 1 | tee /sys/class/nvme/nvme*/reconnect_delay")
        nas.succeed(f"ugreen-csi agent detach {volume.volume_id}")
        client.wait_until_fails("grep . /sys/class/nvme/nvme*/subsysnqn", timeout=SOON)
        volume.unpublish(volume.pod("pod"))
        volume.unstage()
        volume.expect_gone()
        [warning] = [line for line in plugin_log(client).splitlines() if "had been lost before" in line]
        for part in ["WARN", volume.volume_id, "I/O error"]:
            t.assertIn(part, warning)
  '';
}
