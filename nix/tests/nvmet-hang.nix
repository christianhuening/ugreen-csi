# A disk of the NAS hangs while a volume on it is fenced. The fence must not report success before the last
# write is through, and no other volume may notice anything. At the end, the disk fails instead.
{ machines, self, ... }:

let
  targetTool = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  nodes = {
    nas = {
      imports = [ machines.nas ];
      boot.kernelModules = [
        "dm_mod"
        "nvmet_tcp"
      ];
      environment.systemPackages = [ targetTool ];
      virtualisation.cores = 4;
      virtualisation.emptyDiskImages = [
        {
          size = 1024;
          driveConfig.deviceExtraOpts.serial = "hanging";
        }
      ];
    };
    inherit (machines) client secondClient;
  };

  testScript = ''
    ${builtins.readFile ../vm/exports.py}
    import re
    import time

    # The other test uses IPv4.
    set_up("2001:db8:1::10")


    def start_fence(unit: str, export: Export) -> None:
        """Does what an agent does: calls the fence again and again, and waits 2 seconds each time."""
        nas.succeed(
            f"systemd-run --unit={unit} --property=StandardOutput=file:/tmp/{unit}"
            f" ${targetTool}/bin/target-tool {storage_address}"
            f" fence {export.attachment} {export.file} 2 ${targetTool}/bin/ugreen-csi"
        )


    def outcomes(unit: str) -> list[str]:
        return nas.succeed(f"cat /tmp/{unit}").split()


    def wait_for_retries(unit: str) -> None:
        nas.wait_until_succeeds(f"[ $(wc --lines < /tmp/{unit}) -ge 3 ]", timeout=SOON)
        t.assertEqual(set(outcomes(unit)), {"StillRunning"})


    def workers() -> list[str]:
        """The process IDs of all workers."""
        return nas.succeed("pgrep --exact ugreen-csi || true").split()


    def check_waits_at_the_fence(worker: str) -> None:
        """Checks that a worker is inside rmdir. The step after it, fsync, would hang on this disk as well."""
        nas.succeed(f"grep rmdir /proc/{worker}/stack")


    def start_hanging(export: Export) -> None:
        """Stops the disk while a node writes to a volume on it."""
        start_writer(client, export.connect())
        # The options keep dmsetup itself from waiting for the file system.
        nas.succeed("dmsetup suspend --noflush --nolockfs hanging")
        client.succeed("sleep 1")


    def write_a_little(node: BaseMachine, disk: str) -> None:
        within_5_seconds(node, f"dd if=/dev/urandom of=/dev/{disk} bs=64k count=16 oflag=direct")


    def check_file_is_at_rest(export: Export) -> None:
        checksum = export.checksum()
        nas.succeed("sleep 5")
        t.assertEqual(export.checksum(), checksum)


    with subtest("a volume lies on a disk that can be stopped"):
        nas.succeed(
            "echo 0 $(blockdev --getsz /dev/disk/by-id/virtio-hanging)"
            " linear /dev/disk/by-id/virtio-hanging 0 | dmsetup create hanging",
            "mkfs.ext4 -q /dev/mapper/hanging",
            "mkdir /hanging",
            "mount /dev/mapper/hanging /hanging",
            "fallocate --length 32M /hanging/data.img",
            "mkdir /hanging/unread",
            "fallocate --length 32M /hanging/unread/data.img",
            # After this, nobody can open the second file without reading from the disk.
            "umount /hanging",
            "mount /dev/mapper/hanging /hanging",
            "fallocate --length 32M /volume1/healthy.img",
            "fallocate --length 32M /volume1/other.img",
        )
        target_tool("open-port")
        hanging = Export("hanging", 1, client, "/hanging/data.img")
        hanging.create()
        t.assertEqual(hanging.status(), "Complete")
        healthy = Export("healthy", 1, secondClient, "/volume1/healthy.img")
        healthy.create()
        healthy_disk = healthy.connect()

    with subtest("the fence does not end while a write hangs, and uses one worker"):
        # Notes every start of the worker program.
        tracing = "/sys/kernel/tracing"
        event = f"{tracing}/events/sched/sched_process_exec"
        nas.succeed(
            f"echo 'filename ~ \"*/ugreen-csi\"' > {event}/filter", f"echo 1 > {event}/enable"
        )
        start_hanging(hanging)
        start_fence("fence", hanging)
        wait_for_retries("fence")
        [worker] = workers()
        check_waits_at_the_fence(worker)

    with subtest("meanwhile the agent can look at everything"):
        t.assertEqual(hanging.status(), "Incomplete")
        t.assertEqual(healthy.status(), "Complete")
        t.assertEqual(
            sorted(target_tool("list").splitlines()),
            sorted([f"{hanging.nqn} Incomplete", f"{healthy.nqn} Complete"]),
        )
        t.assertEqual(target_tool("port-is-open"), "true")

    with subtest("meanwhile an export from the same disk hangs as well"):
        unread = Export("unread", 1, client, "/hanging/unread/data.img")
        nas.succeed(
            f"systemd-run --unit=export ${targetTool}/bin/target-tool {storage_address}"
            f" export {unread.attachment} client {unread.file}"
        )
        nas.wait_until_succeeds("ps -o state= -C target-tool | grep D", timeout=SOON)

    with subtest("meanwhile another volume can be attached and detached within 5 seconds"):
        start = time.monotonic()
        other = Export("other", 1, secondClient, "/volume1/other.img")
        other.create()
        disk = other.connect()
        write_a_little(secondClient, disk)
        other.withdraw()
        other.disconnect()
        t.assertLess(time.monotonic() - start, 5)

    with subtest("meanwhile a node can connect again"):
        controller = secondClient.succeed("ls /sys/class/nvme").strip()
        within_5_seconds(
            secondClient,
            f"tee /sys/class/nvme/{controller}/reset_controller <<< 1"
            f" && [ $(cat /sys/class/nvme/{controller}/state) = live ]",
        )
        write_a_little(secondClient, healthy_disk)

    with subtest("when the disk is back, the same worker finishes the fence"):
        t.assertEqual(workers(), [worker])
        t.assertEqual(set(outcomes("fence")), {"StillRunning"})
        nas.succeed("dmsetup resume hanging")
        nas.wait_until_succeeds("grep --line-regexp Fenced /tmp/fence", timeout=SOON)
        t.assertEqual(hanging.status(), "Missing")
        check_file_is_at_rest(hanging)
        t.assertEqual(workers(), [])
        starts = nas.succeed(f"grep sched_process_exec: {tracing}/trace").splitlines()
        t.assertEqual(len(starts), 1, starts)
        t.assertEqual(unread.status(), "Complete")
        unread.withdraw()

    with subtest("after a restart of the agent, the old worker does no harm"):
        client.wait_until_fails("ls -d /sys/class/nvme/nvme*", timeout=SOON)
        hanging = Export("hanging", 2, client, "/hanging/data.img")
        hanging.create()
        start_hanging(hanging)
        start_fence("old-agent", hanging)
        wait_for_retries("old-agent")
        # The worker gets the signal as well, as when a container is stopped, but it cannot end.
        nas.succeed("systemctl kill --signal=KILL old-agent")
        nas.wait_until_fails("pgrep --exact target-tool", timeout=SOON)
        [old_worker] = workers()

        # The new worker must not take the vanished directory for a complete fence.
        start_fence("new-agent", hanging)
        wait_for_retries("new-agent")
        [new_worker] = set(workers()) - {old_worker}
        check_waits_at_the_fence(old_worker)
        check_waits_at_the_fence(new_worker)
        t.assertEqual(hanging.status(), "Incomplete")

        nas.succeed("dmsetup resume hanging")
        nas.wait_until_succeeds("grep --line-regexp Fenced /tmp/new-agent", timeout=SOON)
        t.assertEqual(hanging.status(), "Missing")
        check_file_is_at_rest(hanging)
        t.assertEqual(workers(), [])

    with subtest("a file that cannot be written back is reported as such, only once, and leaves a note"):
        nas.succeed(
            "umount /hanging",
            # Without a journal, the file system can still be used after an error.
            "mkfs.ext4 -q -O ^has_journal /dev/mapper/hanging",
            "mount /dev/mapper/hanging /hanging",
            "fallocate --length 32M /hanging/data.img",
            "sync --file-system /hanging",
            "dmsetup table hanging > /tmp/healthy-table",
        )
        failing = Export("failing", 1, client, "/hanging/data.img")
        failing.create()
        # Only the first MiB of the volume fails, like a bad spot of a disk.
        extents = nas.succeed(f"filefrag -v -b512 {failing.file}")
        first_extent = re.search(r"^ *0: +0\.\. *(\d+): +(\d+)\.\.", extents, re.MULTILINE)
        assert first_extent, extents
        t.assertGreaterEqual(int(first_extent[1]), 2047)
        bad_start = int(first_extent[2])
        bad_end = bad_start + 2048
        disk_end = int(nas.succeed("blockdev --getsz /dev/disk/by-id/virtio-hanging"))
        failing_table = [
            f"0 {bad_start} linear /dev/disk/by-id/virtio-hanging 0",
            f"{bad_start} 2048 error",
            f"{bad_end} {disk_end - bad_end} linear /dev/disk/by-id/virtio-hanging {bad_end}",
        ]
        nas.succeed(
            # Stays in the NAS's memory until somebody calls fsync.
            f"dd if=/dev/urandom of={failing.file} bs=64k count=16 conv=notrunc",
            "printf '%s\\n' " + " ".join(f"'{line}'" for line in failing_table) + " > /tmp/failing-table",
            "dmsetup suspend --noflush --nolockfs hanging",
            "dmsetup load hanging /tmp/failing-table",
            "dmsetup resume hanging",
            "test ! -e /hanging/write-back-failed",
        )
        error = nas.fail(
            f"target-tool {storage_address} fence {failing.attachment} {failing.file} 20"
            " ${targetTool}/bin/ugreen-csi 2>&1"
        )
        t.assertIn("the node is cut off, but its last writes may be lost", error)
        t.assertRegex(error, f"cannot write back {failing.file}: .*os error 5")
        nas.fail(f"ls -d {NVMET}/subsystems/{failing.nqn}/namespaces/1")
        t.assertEqual(failing.status(), "Incomplete")

        # Linux has reported the error, so now it reports success, although the data is lost.
        nas.succeed(
            "dmsetup suspend --noflush --nolockfs hanging",
            "dmsetup load hanging /tmp/healthy-table",
            "dmsetup resume hanging",
        )
        failing.withdraw()
        t.assertEqual(failing.status(), "Missing")
        # Only the note still tells it, also after the file system was away.
        nas.succeed(
            "umount /hanging",
            "mount /dev/mapper/hanging /hanging",
            "test -e /hanging/write-back-failed",
        )

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(healthy.status(), "Complete")
        t.assertEqual(kernel_problems(), "")
  '';
}
