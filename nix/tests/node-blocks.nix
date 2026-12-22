# The node plugin's building blocks against a real NVMe target: connecting, mounting, checking, growing.
# The test sets the target up by hand, so that it tests the node alone.
{ machines, self, ... }:

{
  nodes = {
    nas = {
      imports = [ machines.nas ];
      boot.kernelModules = [ "nvmet_tcp" ];
    };
    client =
      { pkgs, ... }:
      {
        imports = [ machines.client ];
        environment.systemPackages = [
          (self.packages.x86_64-linux.default.override { testSupport = true; })
          pkgs.e2fsprogs
        ];
        # More than the number of queues that the driver asks for.
        virtualisation.cores = 6;
      };
  };

  testScript = ''
    from datetime import timedelta

    INSTANCE = "01234567-89ab-4def-8123-456789abcdef"
    TARGET = "/sys/kernel/config/nvmet"
    MIB = 1024 * 1024
    KUBELET = "/data/kube let"  # The kernel writes the blank as \040 in the mount table.
    STAGING = f"'{KUBELET}/staging'"
    PLUGIN = "/data/plugin"


    def volume_id(number: int) -> str:
        return f"aaaaaaaa-0000-5000-8000-{number:012d}"


    def export_name(volume: str, generation: int) -> str:
        return f"nqn.2026-12.de.huenix.ugreen-csi:{INSTANCE}:{volume}:{generation}:{generation:016x}"


    def add_export(name: str, volume: str, backing: str) -> None:
        nas.succeed(f"""
          set -e
          subsystem={TARGET}/subsystems/{name}
          mkdir $subsystem $subsystem/namespaces/1
          echo -n {backing} > $subsystem/namespaces/1/device_path
          echo {volume} > $subsystem/namespaces/1/device_uuid
          echo 1 > $subsystem/namespaces/1/enable
          ln -s {TARGET}/hosts/{host_name} $subsystem/allowed_hosts/{host_name}
          for port in 1 2; do ln -s $subsystem {TARGET}/ports/$port/subsystems/{name}; done
        """)


    def remove_export(name: str) -> None:
        nas.succeed(f"""
          set -e
          subsystem={TARGET}/subsystems/{name}
          rm {TARGET}/ports/*/subsystems/{name} $subsystem/allowed_hosts/*
          rmdir $subsystem/namespaces/1 $subsystem
        """)


    # Every call gets a mount namespace of its own that is linked with the host's, like the plugin's container.
    PREFIX = "unshare --mount --propagation unchanged node-tool"


    def plugin(command: str) -> str:
        return client.succeed(f"{PREFIX} {command}").strip()


    def plugin_error(command: str) -> str:
        return client.fail(f"{PREFIX} {command} 2>&1").strip()


    def connect(name: str, address: str = "192.0.2.10") -> str:
        return plugin(f"connect {name} node-1.example.org {address} 4420")


    def decide(volume: str, generation: int) -> str:
        return plugin(f"decide {volume} {generation} {STAGING} {PLUGIN}")


    def disk_use(name: str, disk: str, device: str) -> str:
        # The time limit of 5 seconds also holds while the NAS is away.
        return client.succeed(f"timeout 5 {PREFIX} disk-use {name} {disk} {device} 4").strip()


    def layers(*names: str) -> list[int]:
        """The number of mounts that the host sees at each of these places."""
        table = client.succeed("cat /proc/self/mountinfo")
        mount_points = [line.split()[4] for line in table.splitlines()]
        return [mount_points.count(f"{KUBELET}/{name}".replace(" ", "\\040")) for name in names]


    def read_setting(path: str) -> str:
        return client.succeed(f"cat {path}").strip()


    def assert_settings(disk: str) -> None:
        [path_device] = client.succeed(f"ls /sys/block | grep -E '^{disk.replace('n1', 'c[0-9]+n1')}$'").split()
        t.assertEqual(read_setting(f"/sys/block/{path_device}/queue/io_timeout"), "600000")
        t.assertEqual(read_setting(f"/sys/block/{disk}/queue/discard_max_bytes"), "0")


    start_all()
    for machine in machines:
        machine.wait_for_unit("multi-user.target")
    client.succeed(f"mkdir -p {STAGING} '{KUBELET}'/pod{{1,2,3}} {PLUGIN}")
    volume = volume_id(1)
    first_name, second_name = export_name(volume, 1), export_name(volume, 2)
    host_name = plugin(f"host-name {first_name} node-1.example.org")
    nas.succeed(f"""
      set -e
      cd {TARGET}
      mkdir hosts/{host_name} ports/1 ports/2 subsystems/placeholder
      for port in 1 2; do echo tcp > ports/$port/addr_trtype; echo 4420 > ports/$port/addr_trsvcid; done
      echo ipv4 > ports/1/addr_adrfam; echo 192.0.2.10 > ports/1/addr_traddr
      echo ipv6 > ports/2/addr_adrfam; echo 2001:db8:1::10 > ports/2/addr_traddr
      for port in 1 2; do ln -s {TARGET}/subsystems/placeholder ports/$port/subsystems/placeholder; done
      fallocate -l 300M /volume1/first.img
      mkfs.ext4 -q -b 4096 -E nodiscard /volume1/first.img
    """)

    with subtest("a disk is connected, found and tuned"):
        add_export(first_name, volume, "/volume1/first.img")
        controller = connect(first_name)
        attributes = f"/sys/class/nvme/{controller}"
        t.assertEqual(read_setting(f"{attributes}/ctrl_loss_tmo"), "off")
        t.assertEqual(read_setting(f"{attributes}/reconnect_delay"), "5")
        t.assertEqual(read_setting(f"{attributes}/queue_count"), "5")
        t.assertEqual(read_setting(f"{attributes}/sqsize"), "63")
        t.assertEqual(read_setting(f"{attributes}/hostnqn"), host_name)
        t.assertIn(first_name, client.succeed("nvme list-subsys"))

        disk = plugin(f"find {first_name} 10")
        t.assertIn("no disk with the ID", plugin_error(f"find {second_name} 1"))
        plugin(f"tune {first_name}")
        assert_settings(disk)
        first_device = read_setting(f"/sys/block/{disk}/dev")
        t.assertEqual(disk_use(first_name, disk, first_device), "Free")

    with subtest("the same connection is not made twice, and no other one beside it"):
        t.assertEqual(connect(first_name), controller)
        t.assertIn("in the way", plugin_error(f"connect {second_name} node-1.example.org 192.0.2.10 4420"))
        t.assertEqual(len(plugin(f"connections {volume}").splitlines()), 1)

    with subtest("a second volume is connected over IPv6"):
        nas.succeed("fallocate -l 100M /volume1/second.img")
        other_volume = volume_id(2)
        other_name = export_name(other_volume, 1)
        add_export(other_name, other_volume, "/volume1/second.img")
        other_controller = connect(other_name, "2001:db8:1::10")
        t.assertIn("traddr=2001:db8:1::10", read_setting(f"/sys/class/nvme/{other_controller}/address"))
        t.assertNotEqual(plugin(f"find {other_name} 10"), disk)

    with subtest("a refused connection is an error"):
        unknown_name = export_name(volume_id(3), 1)
        t.assertIn("cannot connect", plugin_error(f"connect {unknown_name} node-1.example.org 192.0.2.10 4420"))
        t.assertEqual(plugin(f"connections {volume_id(3)}"), "")

    with subtest("the settings survive a reconnect"):
        nas.block()
        client.wait_until_succeeds(f"grep connecting {attributes}/state", timeout=timedelta(seconds=60))
        nas.unblock()
        client.wait_until_succeeds(f"grep live {attributes}/state", timeout=timedelta(seconds=60))
        t.assertEqual(plugin(f"find {first_name} 10"), disk)
        assert_settings(disk)

    with subtest("deleting a connection leaves the other volume alone"):
        plugin(f"delete {other_volume} 30")
        t.assertEqual(plugin(f"connections {other_volume}"), "")
        t.assertIn("state Live", plugin(f"connections {volume}"))
        remove_export(other_name)

    with subtest("a volume is staged and shown in three pods"):
        t.assertEqual(decide(volume, 1), "ConnectAndMount")
        plugin(f"stage {first_name} {STAGING} {PLUGIN}")
        t.assertEqual(decide(volume, 1), "Keep")
        client.succeed(f"echo from the first disk > {STAGING}/file; sync")
        t.assertIn("errors=remount-ro", client.succeed(f"findmnt --noheadings --output OPTIONS {STAGING}"))
        for pod in ["pod1", "pod2"]:
            plugin(f"clone {STAGING} '{KUBELET}/{pod}' read-write")
            client.succeed(f"echo {pod} > '{KUBELET}/{pod}/{pod}'")
        plugin(f"clone {STAGING} '{KUBELET}/pod3' read-only")
        client.fail(f"touch '{KUBELET}/pod3/file'")
        client.succeed(f"cat '{KUBELET}/pod3/pod1' && touch {STAGING}/file")
        plugin(f"unmount '{KUBELET}/pod3' 10")
        t.assertEqual(layers("staging", "pod1", "pod2", "pod3"), [1, 1, 1, 0])
        t.assertEqual(disk_use(first_name, disk, first_device), "Busy")

    with subtest("the NAS drops the export: the mount is dead and waits for a new attachment"):
        remove_export(first_name)
        client.wait_until_fails(f"test -e /sys/block/{disk}", timeout=timedelta(seconds=60))
        t.assertEqual(plugin(f"connections {volume}"), "")
        t.assertEqual(disk_use(first_name, disk, first_device), "Gone")
        t.assertEqual(decide(volume, 1), "WaitForNewAttachment")
        t.assertEqual(decide(volume, 0), "RejectLateCall")
        t.assertEqual(decide(volume, 2), "ConnectAndMount")
        client.fail(f"cat '{KUBELET}/pod1/file'")

    with subtest("the new disk is placed over the dead one"):
        add_export(second_name, volume, "/volume1/first.img")
        connect(second_name)
        plugin(f"stage {second_name} {STAGING} {PLUGIN}")
        t.assertEqual(decide(volume, 2), "Keep")
        t.assertEqual(decide(volume, 1), "RejectLateCall")
        t.assertIn("in the way", plugin_error(f"connect {first_name} node-1.example.org 192.0.2.10 4420"))
        client.fail(f"cat '{KUBELET}/pod1/file'")
        for pod in ["pod1", "pod2"]:
            plugin(f"clone {STAGING} '{KUBELET}/{pod}' read-write")
            t.assertEqual(client.succeed(f"cat '{KUBELET}/{pod}/file'"), "from the first disk\n")
        t.assertEqual(layers("staging", "pod1", "pod2"), [2, 2, 2])

    with subtest("unmounting one pod removes all its layers and nothing else"):
        plugin(f"unmount '{KUBELET}/pod1' 10")
        t.assertEqual(layers("staging", "pod1", "pod2"), [2, 0, 2])
        for name in ["staging", "pod2"]:
            client.succeed(f"cat '{KUBELET}/{name}/file'")
        plugin(f"unmount '{KUBELET}/pod1' 10")

    with subtest("the file system grows with its disk"):
        t.assertIn(
            "instead of", plugin_error(f"grow {volume} {600 * MIB} 1")
        )
        plugin(f"grow {volume} 0 1")
        for megabytes in [600, 640, 645]:
            nas.succeed(f"""
              set -e
              fallocate --keep-size -l {megabytes}M /volume1/first.img
              truncate -s {megabytes}M /volume1/first.img
            """)
            if megabytes == 600:
                # The NAS has not told anybody. Only the rescan finds out.
                t.assertIn("instead of", plugin_error(f"grow {volume} {megabytes * MIB} 1"))
            else:
                nas.succeed(f"echo 1 > {TARGET}/subsystems/{second_name}/namespaces/1/revalidate_size")
            plugin(f"rescan {volume}")
            plugin(f"grow {volume} {megabytes * MIB} 30")
            # The last 5 MiB cannot hold a block group of their own.
            blocks = int(client.succeed(f"stat --file-system --format %b {STAGING}"))
            t.assertGreater(blocks * 4096, (min(megabytes, 640) - 60) * MIB)
        assert_settings(plugin(f"find {second_name} 1"))
        client.succeed(f"cat {STAGING}/file")

    with subtest("an interrupted change of the group is completed by the next one"):
        client.succeed(f"cd {STAGING} && mkdir -p many/{{1..20}} && touch many/{{1..20}}/{{1..1000}}")
        # With this little time on the processor, it needs several seconds.
        client.succeed(
            f"systemd-run --unit apply-group --property CPUQuota=5% $(which node-tool) apply-group {STAGING} 2000"
        )
        client.wait_until_succeeds(f"test -n \"$(find {STAGING} -group 2000 -print -quit)\"", timeout=timedelta(seconds=60))
        client.succeed("systemctl kill --signal KILL apply-group")
        client.wait_until_fails("systemctl is-active apply-group", timeout=timedelta(seconds=60))
        t.assertNotEqual(client.succeed(f"find {STAGING} -not -group 2000 -print -quit"), "")
        t.assertEqual(client.succeed(f"stat --format '%g %a' {STAGING}").strip(), "0 755")

        plugin(f"apply-group {STAGING} 2000")
        t.assertEqual(client.succeed(f"find {STAGING} -not -group 2000"), "")
        t.assertEqual(client.succeed(f"find {STAGING} -type d -not -perm -2770"), "")
        t.assertEqual(client.succeed(f"find {STAGING} -type f -not -perm -660"), "")
        t.assertEqual(client.succeed(f"stat --format '%g %a' {STAGING}").strip(), "2000 2775")

    second_disk = plugin(f"find {second_name} 1")
    second_device = read_setting(f"/sys/block/{second_disk}/dev")

    with subtest("while the NAS is away, looking answers at once, and writing back goes on after its time"):
        plugin(f"sync {STAGING} 30")
        client.succeed(f"echo not yet written > {STAGING}/late")
        nas.block()
        t.assertIn("still running", plugin_error(f"sync {STAGING} 3"))
        client.succeed("pgrep --full '[n]ode-helper sync'")
        client.succeed(f"timeout 5 {PREFIX} decide {volume} 2 {STAGING} {PLUGIN} | grep Keep")
        t.assertEqual(disk_use(second_name, second_disk, second_device), "Busy")
        nas.unblock()
        client.wait_until_fails("pgrep --full '[n]ode-helper sync'", timeout=timedelta(seconds=90))
        plugin(f"sync {STAGING} 30")

    with subtest("an unmount that has waited for the NAS leaves a newer mount alone"):
        plugin(f"unmount '{KUBELET}/pod2' 30")
        client.succeed(f"echo written while unmounting > {STAGING}/last")
        nas.block()
        client.succeed(f"({PREFIX} unmount {STAGING} 90 || echo it failed) > /tmp/unmount 2>&1 &")
        client.wait_until_succeeds(
            "test $(grep --count /staging /proc/self/mountinfo) = 1", timeout=timedelta(seconds=60)
        )
        # The dead layer is left, and a newer mount comes on top of it.
        client.succeed(f"mount -t tmpfs newer {STAGING}")
        t.assertEqual(client.succeed("cat /tmp/unmount"), "")
        nas.unblock()
        client.wait_until_succeeds("grep 'it failed' /tmp/unmount", timeout=timedelta(seconds=90))
        t.assertIn("something new has been mounted", client.succeed("cat /tmp/unmount"))
        t.assertEqual(layers("staging"), [2])
        t.assertEqual(client.succeed(f"stat --file-system --format %T {STAGING}"), "tmpfs\n")
        plugin(f"unmount {STAGING} 30")
        t.assertEqual(layers("staging"), [0])

    with subtest("a disk that is mounted out of sight is busy"):
        plugin(f"stage {second_name} {STAGING} {PLUGIN}")
        for file, content in [("late", "not yet written"), ("last", "written while unmounting")]:
            t.assertEqual(client.succeed(f"cat {STAGING}/{file}").strip(), content)
        client.succeed("systemd-run --unit monitoring unshare --mount --propagation private $(which sleep) infinity")
        client.wait_until_succeeds(
            "process=$(systemctl show --property MainPID --value monitoring);"
            " test $(readlink /proc/$process/ns/mnt) != $(readlink /proc/self/ns/mnt)",
            timeout=timedelta(seconds=60),
        )
        plugin(f"unmount {STAGING} 30")
        t.assertEqual(layers("staging", "pod1", "pod2"), [0, 0, 0])
        t.assertEqual(disk_use(second_name, second_disk, second_device), "Busy")
        client.succeed("systemctl stop monitoring")
        client.wait_until_succeeds(
            f"{PREFIX} disk-use {second_name} {second_disk} {second_device} 4 | grep Free",
            timeout=timedelta(seconds=60),
        )
        nas.block()
        client.wait_until_succeeds("grep connecting /sys/class/nvme/*/state", timeout=timedelta(seconds=60))
        t.assertEqual(disk_use(second_name, second_disk, second_device), "Free")
        nas.unblock()

    with subtest("deleting the connection removes the disk"):
        plugin(f"delete {volume} 60")
        t.assertEqual(plugin(f"connections {volume}"), "")
        t.assertEqual(disk_use(second_name, second_disk, second_device), "Gone")
        client.fail("ls /dev/nvme?n1")
        remove_export(second_name)
        nas.succeed("e2fsck -fn /volume1/first.img")


    IMAGE = "/volume1/checked.img"
    MAKE = f"rm -f {IMAGE}; fallocate -l 300M {IMAGE}; mkfs.ext4 -q -b 4096 -E nodiscard {IMAGE}"


    def check_without_change(number: int, backing: str = IMAGE) -> str:
        """Checks a disk and makes sure that not one byte of it has changed."""
        name = export_name(volume_id(number), 1)
        checksum = nas.succeed(f"sync; echo 3 > /proc/sys/vm/drop_caches; sha256sum {IMAGE}")
        add_export(name, volume_id(number), backing)
        connect(name)
        [status, output] = client.execute(f"{PREFIX} check {name} 2>&1")
        print(output)
        plugin(f"delete {volume_id(number)} 30")
        remove_export(name)
        t.assertEqual(nas.succeed(f"sync; echo 3 > /proc/sys/vm/drop_caches; sha256sum {IMAGE}"), checksum)
        return f"{status}: {output}"


    with subtest("a check leaves a disk without a file system alone"):
        nas.succeed(f"rm -f {IMAGE}; fallocate -l 100M {IMAGE}")
        t.assertEqual(check_without_change(10), "0: no file system\n")
        nas.succeed(f"dd if=/dev/urandom of={IMAGE} bs=1M count=100")
        t.assertEqual(check_without_change(11), "0: no file system\n")
        # Without its superblock, an ext4 can still be rescued by hand.
        nas.succeed(f"{MAKE}; dd if=/dev/zero of={IMAGE} bs=4096 count=1 conv=notrunc")
        t.assertEqual(check_without_change(12), "0: no file system\n")

    with subtest("a check leaves an unreadable disk alone"):
        nas.succeed("modprobe dm_mod")
        for number, first, length in [(13, 0, 8), (14, 8, 8)]:
            nas.succeed(f"{MAKE}; losetup /dev/loop0 {IMAGE}")
            sectors = 300 * 2048
            table = f"{first} {length} error\n{first + length} {sectors - first - length} linear /dev/loop0 {first + length}\n"
            if first > 0:
                table = f"0 {first} linear /dev/loop0 0\n" + table
            nas.succeed(f"printf '{table}' | dmsetup create broken")
            report = check_without_change(number, "/dev/mapper/broken")
            t.assertTrue(report.startswith("1: "), report)
            nas.succeed("dmsetup remove broken; losetup -d /dev/loop0")

    with subtest("a damaged disk is neither mounted nor formatted"):
        # As after a power failure: the check first writes the journal back, and then finds the damage.
        commands = "jo\\njw -b 40000 /tmp/block\\njc\\nclri <2>\\nssv state 2\\n"
        nas.succeed(f"head -c 4096 /dev/urandom > /tmp/block; printf '{commands}' > /tmp/commands")
        for number, damage, reasons in [
            (15, f"dd if=/dev/urandom of={IMAGE} bs=4096 seek=1 count=1 conv=notrunc", ["exit status: 4"]),
            (
                16,
                f"debugfs -w -R 'clri <2>' {IMAGE}; debugfs -w -R 'ssv state 2' {IMAGE}",
                ["RUN fsck MANUALLY"],
            ),
            (17, f"debugfs -w -f /tmp/commands {IMAGE}", ["recovering journal", "RUN fsck MANUALLY"]),
        ]:
            nas.succeed(f"{MAKE}; {damage}")
            # Formatting would draw a new one.
            read_uuid = f"sync; echo 3 > /proc/sys/vm/drop_caches; blkid --probe --match-tag UUID {IMAGE}"
            uuid = nas.succeed(read_uuid)
            name = export_name(volume_id(number), 1)
            add_export(name, volume_id(number), IMAGE)
            connect(name)
            report = plugin_error(f"stage {name} {STAGING} {PLUGIN}")
            print(report)
            for expected in ["damaged: ", *reasons]:
                t.assertIn(expected, report)
            t.assertEqual(layers("staging"), [0])
            damaged_disk = plugin(f"find {name} 1")
            t.assertEqual(disk_use(name, damaged_disk, read_setting(f"/sys/block/{damaged_disk}/dev")), "Free")
            plugin(f"delete {volume_id(number)} 30")
            remove_export(name)
            t.assertEqual(nas.succeed(read_uuid), uuid)

    with subtest("a check repairs what is safe to repair"):
        nas.succeed(f"{MAKE}; debugfs -w -R 'ssv state 2' {IMAGE}")
        name = export_name(volume_id(18), 1)
        add_export(name, volume_id(18), IMAGE)
        connect(name)
        t.assertEqual(plugin(f"check {name}"), "checked")
        plugin(f"delete {volume_id(18)} 30")
        remove_export(name)
        t.assertIn("clean", nas.succeed(f"dumpe2fs -h {IMAGE} | grep 'Filesystem state'"))

    with subtest("allowed mount options are used, others are refused"):
        nas.succeed(MAKE)
        name = export_name(volume_id(19), 1)
        add_export(name, volume_id(19), IMAGE)
        connect(name)
        t.assertIn(
            'the mount option "nobarrier" is not supported',
            plugin_error(f"stage {name} {STAGING} {PLUGIN} noatime nobarrier"),
        )
        t.assertEqual(layers("staging"), [0])
        plugin(f"stage {name} {STAGING} {PLUGIN} ro noatime commit=10")
        plugin(f"clone {STAGING} '{KUBELET}/pod1' read-write")
        for place in ["staging", "pod1"]:
            options = client.succeed(f"findmnt --noheadings --output OPTIONS '{KUBELET}/{place}'").strip().split(",")
            for expected in ["ro", "noatime", "commit=10", "errors=remount-ro"]:
                t.assertIn(expected, options)
            t.assertIn("Read-only file system", client.fail(f"touch '{KUBELET}/{place}/file' 2>&1"))
        for place in ["pod1", "staging"]:
            plugin(f"unmount '{KUBELET}/{place}' 30")
        plugin(f"delete {volume_id(19)} 30")
        remove_export(name)
  '';
}
