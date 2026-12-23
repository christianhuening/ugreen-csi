# What goes wrong on a node, with Linux 6.12, the oldest kernel that the node plugin is tested with: a file system that
# has stopped after an error, and a plugin that is told to end during a check. Also what pods see of read-only volumes
# and mount options. nix/tests/node.nix shows more of this with the current kernel.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  driver = import ../vm/driver.nix { inherit self; };
in
{
  nodes = {
    nas.imports = [
      machines.nas
      agent.nas
    ];
    client =
      { pkgs, ... }:
      {
        imports = [
          machines.client
          driver.node
        ];
        boot.kernelPackages = pkgs.linuxPackages_6_12;
      };
  };

  testScript = ''
    ${driver.functions}


    def options_of(directory: str) -> set[str]:
        return set(client.succeed(f"findmnt --noheadings --output=OPTIONS {directory}").strip().split(","))


    def mounts_of(volume: ClaimedVolume) -> list[str]:
        """All places on the node where the volume is mounted."""
        places = client.succeed("cut --delimiter=' ' --fields=5 /proc/self/mountinfo").split()
        return [place for place in places if place == volume.staging or f"/{volume.name}/" in place]


    def restart_plugin() -> None:
        client.succeed("systemctl stop node-plugin")
        start_driver()


    set_up_driver()
    t.assertTrue(client.succeed("uname --kernel-release").startswith("6.12."))

    with subtest("a pod gets a volume read-only while another one writes"):
        volume = ClaimedVolume("shared", 64)
        attached = volume.attach()
        reader, writer = volume.pod_directory("reader"), volume.pod_directory("writer")
        volume.stage(attached)
        volume.publish(attached, writer)
        volume.publish(attached, reader, read_only=True)
        client.succeed(f"echo hello > {writer}/file")
        t.assertEqual(client.succeed(f"cat {reader}/file"), "hello\n")
        for command in [f"touch {reader}/new", f"rm {reader}/file", f"echo x >> {reader}/file"]:
            t.assertIn("Read-only file system", client.fail(f"({command}) 2>&1"))
        t.assertIn("ro", options_of(reader))
        client.succeed(f"echo again >> {writer}/file")
        for directory in [reader, writer]:
            volume.unpublish(directory)
        volume.unstage()

    with subtest("the mount options of a StorageClass hold in the pod's directory"):
        volume.capability["mount"]["mount_flags"] = ["noatime", "nodev", "noexec", "nosuid", "commit=30"]
        volume.stage(attached)
        volume.publish(attached, writer)
        wanted = {"rw", "noatime", "nodev", "noexec", "nosuid", "commit=30"}
        t.assertEqual(wanted - options_of(writer), set())
        client.succeed(f"printf '#!/bin/sh\n' > {writer}/program && chmod +x {writer}/program")
        t.assertIn("Permission denied", client.fail(f"{writer}/program 2>&1"))
        volume.unpublish(writer)
        volume.unstage()
        volume.capability["mount"]["mount_flags"] = ["ro"]
        volume.stage(attached)
        volume.publish(attached, writer)
        t.assertEqual(client.succeed(f"cat {writer}/file"), "hello\nagain\n")
        t.assertIn("Read-only file system", client.fail(f"touch {writer}/new 2>&1"))
        volume.unpublish(writer)
        volume.unstage()
        volume.detach()

    with subtest("a file system that has stopped after an error stays until the owner gives it up"):
        volume = ClaimedVolume("stopped", 64)
        attached = volume.attach()
        directory = volume.pod_directory("pod")
        volume.stage(attached)
        volume.publish(attached, directory)
        client.succeed(f"echo is safe > {directory}/file; sync --file-system {directory}")
        client.succeed(f"echo is not > {directory}/late; echo a test > /sys/fs/ext4/nvme*/trigger_fs_error")
        client.fail(f"touch {directory}/new")
        for _ in range(2):
            for _ in range(10):
                for leave in [lambda: volume.unpublish(directory), volume.unstage]:
                    message = expect_error("Unavailable", leave)
                    t.assertIn(f"`ugreen-csi node abandon {volume.volume_id}`", message)
            t.assertEqual(set(mounts_of(volume)), {volume.staging, directory})
            restart_plugin()
        output = client.succeed(
            "env UGREEN_CSI_STATE_DIRECTORY=/var/lib/ugreen-csi"
            f" ugreen-csi node abandon {volume.volume_id} --confirm {volume.volume_id}"
        )
        t.assertIn("IS LOST", output)
        # A restarting container must not find an empty directory. Now Kubernetes can take the pod away.
        t.assertEqual(mounts_of(volume), [directory])
        client.fail("ls /dev/nvme*n*")
        volume.unpublish(directory)
        t.assertEqual(mounts_of(volume), [])
        volume.unstage()
        volume.detach()

    with subtest("afterwards the volume is checked and works again"):
        attached = volume.attach()
        volume.stage(attached)
        volume.publish(attached, directory)
        t.assertEqual(client.succeed(f"cat {directory}/file"), "is safe\n")
        client.succeed(f"touch {directory}/new")
        volume.unpublish(directory)
        volume.unstage()

    with subtest("a plugin that is told to end during a check completes the call"):
        client.succeed(
            "mkdir --parents /run/broken/bin",
            # The check itself has the plugin told to end, and then goes on for a while.
            "printf '#!/bin/sh\n%s stop --no-block node-plugin\nsleep 5\nexec %s \"$@\"\n'"
            " $(which systemctl) $(which e2fsck) > /run/broken/bin/e2fsck",
            "chmod +x /run/broken/bin/e2fsck",
        )
        volume.stage(attached)
        t.assertEqual(mounts_of(volume), [volume.staging])
        # Not "failed", as after an end with an error.
        client.wait_until_succeeds(
            "systemctl show --property=ActiveState node-plugin | grep --line-regexp ActiveState=inactive", timeout=SOON
        )
        journal = client.succeed("journalctl --unit=node-plugin --output=cat")
        t.assertLess(journal.rindex("Stopping node-plugin"), journal.rindex("NodeStageVolume succeeded"), journal)
        client.succeed("rm -r /run/broken/bin")
        start_driver()
        volume.publish(attached, directory)
        t.assertEqual(client.succeed(f"cat {directory}/file"), "is safe\n")
        volume.unpublish(directory)
        volume.unstage()
        volume.detach()
  '';
}
