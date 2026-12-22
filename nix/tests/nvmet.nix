# The kernel target: what the agent exports, one node can use, and after the fence nobody can write to it.
{ machines, self, ... }:

let
  targetTool = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  nodes = {
    nas = {
      imports = [ machines.nas ];
      boot.kernelModules = [ "nvmet_tcp" ];
      environment.systemPackages = [ targetTool ];
      virtualisation.cores = 4;
    };
    client = {
      imports = [ machines.client ];
      # One queue per processor, so that several writes are under way when the fence comes.
      virtualisation.cores = 4;
    };
    inherit (machines) secondClient;
  };

  testScript = ''
    ${builtins.readFile ../vm/exports.py}
    set_up("192.0.2.10")


    def create_file(name: str, size: str = "32M") -> str:
        nas.succeed(f"fallocate --length {size} /volume1/{name}.img")
        return f"/volume1/{name}.img"


    def subsystems() -> list[str]:
        return nas.succeed(f"ls {NVMET}/subsystems").split()


    with subtest("nothing is exported while the port is closed"):
        early = Export("early", 1, client, create_file("early"))
        t.assertEqual(target_tool("port-is-open"), "false")
        error = nas.fail(
            f"target-tool 192.0.2.10 export {early.attachment} client {early.file} 2>&1"
        )
        t.assertIn("the storage port is closed", error)
        t.assertEqual(subsystems(), [])
        client.fail("timeout 5 bash -c '</dev/tcp/192.0.2.10/4420'")

    with subtest("opening the port can be repeated"):
        target_tool("open-port")
        target_tool("open-port")
        t.assertEqual(target_tool("port-is-open"), "true")
        client.succeed("timeout 5 bash -c '</dev/tcp/192.0.2.10/4420'")
        [placeholder] = subsystems()
        t.assertTrue(placeholder.endswith(":placeholder"))
        t.assertEqual(target_tool("list"), "")

    with subtest("an open port is never moved to another address"):
        error = nas.fail("target-tool 192.0.2.99 open-port 2>&1")
        t.assertIn("already open with other settings", error)
        t.assertEqual(target_tool("port-is-open"), "true")

    with subtest("a file that is missing, a link or a disk is refused and leaves nothing behind"):
        nas.succeed("ln -s /volume1/early.img /volume1/link.img")
        for file in ["/volume1/missing.img", "/volume1/link.img", "/dev/vdb", "/volume1"]:
            error = nas.fail(f"target-tool 192.0.2.10 export unusable 1 client {file} 2>&1")
            t.assertIn(f"cannot use the backing file {file}", error)
        t.assertEqual(subsystems(), [placeholder])
        t.assertEqual(nas.succeed(f"ls {NVMET}/hosts"), "")

    with subtest("the node finds the volume under its ID"):
        first = Export("first", 1, client, create_file("first"))
        first.create()
        t.assertEqual(first.status(), "Complete")
        t.assertEqual(target_tool("list"), f"{first.nqn} Complete")
        disk = first.connect()
        t.assertEqual(client.succeed(f"cat /sys/block/{disk}/uuid").strip(), first.volume_id)
        t.assertEqual(client.succeed(f"cat /sys/block/{disk}/size").strip(), str(32 * 2048))

    with subtest("a name is used only once"):
        nas.fail(f"target-tool 192.0.2.10 export {first.attachment} client {first.file}")
        t.assertEqual(first.status(), "Complete")

    with subtest("no other host can connect, and none at all to the placeholder"):
        stranger = Export("first", 1, secondClient, first.file)
        t.assertEqual(stranger.status(), "Incomplete")
        secondClient.fail(stranger.connect_command())
        secondClient.fail(stranger.connect_command().replace(first.nqn, placeholder))
        secondClient.fail("ls -d /sys/class/nvme/nvme*")
        nas.succeed(f"dmesg | grep --fixed-strings 'connect by host {stranger.host_nqn}'")

    with subtest("a write reaches the file, and a flush reaches fsync"):
        inode = nas.succeed(f"stat --format=%i {first.file}").strip()
        tracing = "/sys/kernel/tracing"
        event = f"{tracing}/events/ext4/ext4_sync_file_enter"
        nas.succeed(f"echo 'ino == {inode}' > {event}/filter", f"echo 1 > {event}/enable")
        client.succeed(
            "dd if=/dev/urandom of=/tmp/block bs=4096 count=1",
            f"dd if=/tmp/block of=/dev/{disk} bs=4096 seek=5 oflag=direct",
        )
        nas.fail(f"grep ext4_sync_file_enter: {tracing}/trace")
        client.succeed(f"sync /dev/{disk}")
        nas.succeed(f"grep ext4_sync_file_enter: {tracing}/trace")
        t.assertEqual(
            nas.succeed(f"dd if={first.file} bs=4096 skip=5 count=1 status=none | sha256sum"),
            client.succeed("sha256sum < /tmp/block"),
        )

    with subtest("after the fence, no write of the connected node reaches the file"):
        start_writer(client, disk)
        # This shows that the comparison below would notice a write.
        t.assertNotEqual(first.checksum(), first.checksum())
        checksums = nas.succeed(
            f"target-tool 192.0.2.10 withdraw {first.attachment} {first.file}"
            f" && sha256sum {first.file} && sleep 5 && sha256sum {first.file}"
        ).splitlines()
        t.assertEqual(checksums[0], checksums[1])
        nas.succeed(f"grep 'target-tool.*ext4_sync_file_enter:' {tracing}/trace")
        nas.succeed(f"echo 0 > {event}/enable")
        t.assertEqual(first.status(), "Missing")
        t.assertEqual(subsystems(), [placeholder])
        client.wait_until_fails("systemctl is-active writer", timeout=SOON)

    with subtest("a node that is cut off drops the disk and cannot come back"):
        client.wait_until_fails("ls -d /sys/class/nvme/nvme*", timeout=SOON)
        client.fail(first.connect_command())

    with subtest("the fence can be repeated"):
        first.withdraw()
        target_tool("withdraw never-exported 1 /volume1/missing.img")

    with subtest("the fence works from every half-finished state"):
        undo_commands = [
            "rm {port}/subsystems/{nqn}",
            "rm {subsystem}/allowed_hosts/*",
            "rmdir {subsystem}/namespaces/1",
            "rmdir {subsystem}",
        ]
        for undone in range(len(undo_commands) + 1):
            half = Export("half", 1 + undone, client, create_file("half"))
            half.create()
            for command in undo_commands[:undone]:
                nas.succeed(
                    command.format(
                        port=f"{NVMET}/ports/1",
                        subsystem=f"{NVMET}/subsystems/{half.nqn}",
                        nqn=half.nqn,
                    )
                )
            expected = "Complete" if undone == 0 else "Incomplete" if undone < 4 else "Missing"
            t.assertEqual(half.status(), expected)
            half.withdraw()
            t.assertEqual(half.status(), "Missing")
        # The namespace exists, but the kernel never opened the file.
        half = Export("half", 10, client, "/volume1/half.img")
        nas.succeed(f"mkdir -p {NVMET}/subsystems/{half.nqn}/namespaces/1")
        half.withdraw()
        t.assertEqual(subsystems(), [placeholder])

    with subtest("a file that has gone while it was exported is reported once"):
        moved = Export("moved", 1, client, create_file("moved"))
        moved.create()
        nas.succeed(f"mv {moved.file} /volume1/elsewhere.img")
        error = nas.fail(
            f"target-tool 192.0.2.10 withdraw {moved.attachment} {moved.file} 2>&1"
        )
        t.assertIn(f"cannot write back {moved.file}: No such file", error)
        nas.fail(f"ls -d {NVMET}/subsystems/{moved.nqn}/namespaces/1")
        t.assertEqual(moved.status(), "Incomplete")
        moved.withdraw()
        t.assertEqual(subsystems(), [placeholder])

    with subtest("a new size reaches the node without a new connection"):
        growing = Export("growing", 1, client, create_file("growing"))
        growing.create()
        disk = growing.connect()
        nas.succeed(f"fallocate --length 48M {growing.file}")
        target_tool(f"announce-new-size {growing.attachment}")
        client.wait_until_succeeds(
            f"[ $(cat /sys/block/{disk}/size) = {48 * 2048} ]", timeout=SOON
        )
        client.succeed(f"dd if=/dev/urandom of=/dev/{disk} bs=1M seek=47 count=1 oflag=direct")
        growing.withdraw()
        growing.disconnect()
        nas.fail(f"target-tool 192.0.2.10 announce-new-size {growing.attachment}")

    with subtest("100 attachments of one volume do not disturb another one"):
        steady = Export("steady", 1, secondClient, create_file("steady"))
        steady.create()
        steady_disk = steady.connect()
        start_writer(secondClient, steady_disk)
        secondClient.succeed("dmesg --clear")
        moving_file = create_file("moving")
        for generation in range(1, 101):
            moving = Export("moving", generation, client, moving_file)
            moving.create()
            disk = moving.connect()
            client.succeed(f"dd if=/dev/urandom of=/dev/{disk} bs=64k count=16 oflag=direct")
            moving.withdraw()
            moving.disconnect()
        wait_for_more_writes(secondClient)
        t.assertEqual(steady.status(), "Complete")
        secondClient.succeed("systemctl stop writer")
        # A lost connection, a repeated command or a failed one would show up here.
        t.assertEqual(secondClient.succeed("dmesg | grep nvme || true"), "")
        t.assertEqual(
            secondClient.succeed(f"sha256sum < /dev/{steady_disk}").split()[0], steady.checksum()
        )
        steady.withdraw()
        t.assertEqual(subsystems(), [placeholder])

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
