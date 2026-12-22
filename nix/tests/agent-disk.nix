# The disk under one volume hangs and fails while the agent runs. The agent must not report the volume as detached
# before the last write is through, and must not attach it again after a write was lost, until the owner accepts that.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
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
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    import time

    DISK = "/dev/disk/by-id/virtio-volume1"
    # One MiB, in sectors.
    SPOT_LENGTH = 2048


    # The brackets keep pgrep from finding the shell that runs it.
    FIND_WORKERS = "pgrep --full '[a]gent fence-worker'"


    def workers() -> list[str]:
        """The process IDs of all fence workers."""
        return nas.succeed(f"{FIND_WORKERS} || true").split()


    def find_spot(file: str) -> tuple[int, int]:
        """Finds a MiB of a file that lies in one piece on the disk.

        Returns where it starts, in the file in MiB and on the disk in sectors.
        """
        extents = nas.succeed(f"filefrag -v -b512 {file}")
        for extent in re.finditer(r"^ *\d+: +(\d+)\.\. *(\d+): +(\d+)\.\.", extents, re.MULTILINE):
            first, last, on_disk = map(int, extent.groups())
            mebibyte = -(-first // SPOT_LENGTH)
            start = mebibyte * SPOT_LENGTH
            if start + SPOT_LENGTH <= last + 1:
                return mebibyte, on_disk + start - first
        raise AssertionError(extents)


    def change_disk(spot: int, target: str) -> None:
        """Puts a target of the device mapper under the spot of the disk that starts at this sector."""
        end = spot + SPOT_LENGTH
        table = "\n".join([
            f"0 {spot} linear {DISK} 0",
            f"{spot} {SPOT_LENGTH} {target}",
            f"{end} {disk_size - end} linear {DISK} {end}",
        ])
        nas.succeed(
            f"cat > /tmp/table << 'END'\n{table}\nEND",
            # The options keep dmsetup itself from waiting for the file system.
            "dmsetup suspend --noflush --nolockfs volume1",
            "dmsetup load volume1 /tmp/table",
            "dmsetup resume volume1",
        )


    def heal_disk(spot: int) -> None:
        change_disk(spot, f"linear {DISK} {spot}")


    set_up(NAS_ADDRESS)

    with subtest("the agent works on a disk that can be disturbed"):
        disk_size = int(nas.succeed(f"blockdev --getsz {DISK}"))
        nas.succeed(
            "umount /volume1",
            f"echo 0 {disk_size} linear {DISK} 0 | dmsetup create volume1",
            "mount /dev/mapper/volume1 /volume1",
        )
        set_up_agent()

    with subtest("a volume on a disk that hangs is not reported as detached"):
        volume = create_volume("hanging", 64)
        file = data_file(volume)
        mebibyte, spot = find_spot(file)
        # The writer fills only the first part.
        t.assertLess(mebibyte, 32)
        hanging = Attachment(volume, client)
        start_writer(client, hanging.connect())
        # Holds up writes for an hour, but no flush, which would hold up the agent's records as well.
        change_disk(spot, f"delay {DISK} {spot} 0 {DISK} {spot} 3600000 {DISK} {spot} 0")
        client.succeed("sleep 1")
        code, message = refused("Detach", volume_id=volume, node_name="client")
        t.assertEqual(code, "DeadlineExceeded")
        t.assertIn("the volume is not fenced", message)
        [old_worker] = workers()
        t.assertEqual(listed_volume(volume)["state"], "VOLUME_STATE_DETACHING")
        t.assertIn("NOT FENCED: detaching from client", within_5_seconds(nas, "ugreen-csi agent volumes"))

    with subtest("meanwhile another volume can be created, attached and detached within 5 seconds"):
        start_time = time.monotonic()
        other_volume = create_volume("healthy", 32)
        other = Attachment(other_volume, client)
        other_disk = other.connect()
        client.succeed(f"dd if=/dev/urandom of=/dev/{other_disk} bs=64k count=16 oflag=direct")
        other.disconnect()
        detach(other_volume, client)
        t.assertLess(time.monotonic() - start_time, 5)

    with subtest("a new agent starts although the old worker still hangs, and does not trust the volume"):
        # Both get the signal, as when a container is stopped, and the worker cannot end. This shows what the next agent
        # does when it finds the old worker. It does not show that a container gets that far: a container ends only after
        # all of its processes, and Docker starts no other agent before, see src/agent/fence.rs.
        replace_agent(f"kill -KILL {agent_process()} {old_worker}")
        t.assertEqual(listed_volume(volume)["state"], "VOLUME_STATE_DETACHING")
        nas.wait_until_succeeds(f"[ $({FIND_WORKERS} | wc --lines) = 2 ]", timeout=SOON)
        t.assertIn(old_worker, workers())
        for method in ["Attach", "Detach"]:
            code, _ = refused(method, volume_id=volume, node_name="client")
            t.assertIn(code, ["Aborted", "DeadlineExceeded"])
        t.assertEqual(Attachment(other_volume, client).answer["generation"], "2")
        detach(other_volume, client)

    with subtest("when the disk is back, the fence ends and nothing is written any more"):
        heal_disk(spot)
        nas.wait_until_fails(FIND_WORKERS, timeout=SOON)
        detach(volume, client)
        t.assertEqual(listed_volume(volume)["state"], "VOLUME_STATE_DETACHED")
        t.assertEqual(exports(), [])
        checksums = nas.succeed(f"sha256sum {file} && sleep 5 && sha256sum {file}").splitlines()
        t.assertEqual(checksums[0], checksums[1])
        hanging.disconnect()

    with subtest("a volume that could not be written back is locked, also for the next agent"):
        failing = Attachment(volume, client)
        disk = failing.connect()
        read_spot = f"dd bs=1M skip={mebibyte} count=1 iflag=direct status=none"
        on_disk = client.succeed(f"{read_spot} if=/dev/{disk} | sha256sum")
        # Stays in the NAS's memory until somebody calls fsync.
        nas.succeed(f"dd if=/dev/urandom of={file} bs=1M seek={mebibyte} count=1 conv=notrunc")
        change_disk(spot, "error")
        # The node is cut off, so this is a success.
        detach(volume, client)
        failing.disconnect()
        heal_disk(spot)
        command = f"ugreen-csi agent accept-write-loss {volume}"
        for _ in range(2):
            t.assertTrue(listed_volume(volume)["writeBackFailed"])
            code, message = refused("Attach", volume_id=volume, node_name="client")
            t.assertEqual(code, "FailedPrecondition")
            t.assertIn("the last writes may be lost", message)
            t.assertIn(command, message)
            t.assertIn(command, nas.succeed("ugreen-csi agent volumes"))
            replace_agent("systemctl restart agent")

    with subtest("after the owner has accepted the loss, the node sees what is on the disk"):
        nas.succeed(command)
        t.assertFalse(listed_volume(volume)["writeBackFailed"])
        disk = Attachment(volume, client).connect()
        t.assertEqual(client.succeed(f"{read_spot} if=/dev/{disk} | sha256sum"), on_disk)
        # What the NAS itself reads without its memory.
        nas.succeed("echo 3 > /proc/sys/vm/drop_caches")
        t.assertEqual(
            client.succeed(f"sha256sum < /dev/{disk}").split()[0], nas.succeed(f"sha256sum < {file}").split()[0]
        )

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
