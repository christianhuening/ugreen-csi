# A volume is taken away from a node that writes at full speed, again and again. Nothing of that node may arrive after
# the detach has succeeded, and the other node must find everything that the first one had flushed.
#
# The time of the last write to the volume's file tells when a write has begun, and not when it has reached the disk. So in
# some of the rounds, a part of the NAS's disk is so slow that writes are always under way, and the test looks at that
# part of the disk itself.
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
    secondClient.imports = [
      machines.secondClient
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

    ROUNDS = 20
    # In milliseconds. Long enough to read the slow part of the disk before a late write arrives there.
    DELAY = 1500


    def take_off_node(volume: PodVolume) -> None:
        """What Kubernetes does on a node that has lost the volume."""
        # The pod goes first. Its processes end when the disk is gone.
        volume.node.wait_until_fails("systemctl is-active writer", timeout=SOON)
        volume.unpublish(volume.pod("pod"))
        volume.unstage()
        volume.expect_gone()


    def slow_disk_down(volume: PodVolume, run: str) -> int:
        """Slows down a part of the file that `writer.py` overwrites without a pause, and returns where that part is."""
        pressure = f"{volume.pod('pod')}/{run}/pressure"
        spot = find_spot_behind(volume.node, pressure, data_file(volume.volume_id))
        slow_writes_down(spot, DELAY)
        return spot


    set_up(NAS_ADDRESS)
    put_volume_on_mapper()
    set_up_cluster([client, secondClient])
    volume_id = provision("data", 1024)
    volumes = [PodVolume(client, volume_id), PodVolume(secondClient, volume_id)]

    with subtest(f"{ROUNDS} times, a node loses the volume while it writes at full speed"):
        for number in range(ROUNDS):
            volume, other = volumes[number % 2], volumes[(number + 1) % 2]
            volume.mount("pod")
            if number > 0:
                # In every fourth round, the new disk comes over the dead one of the round before the last one.
                t.assertGreater(check_flushed(volume, "pod", f"round-{number - 1}"), 0)
                volume.node.succeed(f"rm -r {volume.pod('pod')}/round-{number - 1}")
            run = f"round-{number}"
            volume.node.succeed(
                f"mkdir {volume.pod('pod')}/{run} && fallocate --length 32M {volume.pod('pod')}/{run}/pressure"
            )
            start_writing(volume, "pod", run)
            wait_for_flushed_files(volume, run, 30)
            wait_for_write(volume_id)
            if number % 4 == 1:
                spot = slow_disk_down(volume, run)
                wait_for_slow_write()
                volume.detach()
                content = checksum_on_disk(spot)
                nas.succeed(f"sleep {DELAY / 1000 + 0.5}")
                t.assertEqual(checksum_on_disk(spot), content, "a write has arrived after the detach")
                speed_writes_up(spot)
            else:
                volume.detach()
            expect_fenced(volume_id)
            if number % 4 >= 2:
                # Usually the other node takes the dead volume off while this one works.
                take_off_node(other)

    with subtest("both nodes can release the volume, whatever has piled up there"):
        for volume in volumes:
            take_off_node(volume)
        t.assertEqual(exports(), [])
        [volume, _other] = volumes
        volume.mount("pod")
        check_flushed(volume, "pod", f"round-{ROUNDS - 1}")
        volume.release("pod")
        nas.succeed(f"e2fsck -fn {data_file(volume_id)}")

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
