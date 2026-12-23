# The NAS crashes and restarts while pods use a volume. The volume comes back in the same pods with everything that was
# flushed, and no pod ever sees an empty directory.
#
# A crash here loses what is in the memory of the NAS. It does not lose what the NAS has given to its disk without a
# flush, because that stays in the memory of the computer that runs the machines. So the test first counts the flushes
# that arrive at the disk of the NAS.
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


    def restart_nas(stop: Callable[[], None]) -> None:
        # The new kernel knows nothing about what this one has reported.
        t.assertEqual(kernel_problems(), "")
        stop()
        nas.start()
        nas.wait_for_unit("multi-user.target")
        nas.succeed("dmesg --clear")
        wait_until_ready()


    def disk_flushes() -> int:
        """How often the kernel of the NAS has made its disk write its cache, since the start."""
        device = nas.succeed("basename $(readlink --canonicalize /dev/disk/by-id/virtio-volume1)").strip()
        return int(nas.succeed(f"cat /sys/block/{device}/stat").split()[15])


    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 1024))

    with subtest("every flush of the node makes the NAS flush its disk"):
        volume.mount("one", "two")
        before = disk_flushes()
        # Every block waits until the one before is safe, so no two can share a flush.
        client.succeed(f"dd if=/dev/zero of={volume.pod('one')}/flushed bs=4096 count=100 oflag=direct,sync")
        flushes = disk_flushes() - before
        log.info(f"{flushes} flushes on the NAS for 100 on the node")
        t.assertGreaterEqual(flushes, 100)

    with subtest("two pods use the volume, and one of them writes"):
        start_watching(volume, "one", "two")
        start_writing(volume, "one", "crash")
        wait_for_flushed_files(volume, "crash", 100)

    with subtest("after a crash of the NAS, the volume comes back in both pods with everything that was flushed"):
        old = volume.context
        restart_nas(nas.crash)
        t.assertEqual(published_nodes(volume.volume_id), [])
        t.assertGreater(volume.recover("one", "two"), 0)
        t.assertEqual(volume.generation(), int(old["generation"]) + 1)
        client.wait_until_fails("systemctl is-active writer", timeout=SOON)
        for name in ["one", "two"]:
            check_flushed(volume, name, "crash")

    with subtest("the volume is only reported as attached after three answers"):
        volume.attach()
        t.assertEqual(published_nodes(volume.volume_id), ["client"])
        t.assertEqual(volume.generation(), int(old["generation"]) + 1)

    with subtest("a late call with the old attachment changes nothing"):
        table = client.succeed("cat /proc/self/mountinfo")
        for late_call in [lambda: volume.stage(old), lambda: volume.show("one", old)]:
            t.assertIn("comes late", expect_error("Unavailable", late_call))
        t.assertEqual(client.succeed("cat /proc/self/mountinfo"), table)
        t.assertEqual(volume.connections(), [volume.context["subsystemNqn"]])

    with subtest("after a planned restart of the NAS as well"):
        start_writing(volume, "one", "reboot")
        wait_for_flushed_files(volume, "reboot", 100)
        restart_nas(nas.shutdown)
        t.assertGreater(volume.recover("one", "two"), 0)
        client.wait_until_fails("systemctl is-active writer", timeout=SOON)
        for run in ["crash", "reboot"]:
            check_flushed(volume, "one", run)
        stop_watching(volume, "one", "two")

    with subtest("one pod goes, the other one stays, and a new one comes"):
        volume.unpublish(volume.pod("one"))
        volume.write("two", "file", "from pod two")
        volume.show("three")
        t.assertEqual(volume.read("three", "file"), "from pod two")
        volume.write("three", "file", "from pod three")
        volume.unpublish(volume.pod("two"))
        t.assertEqual(volume.read("three", "file"), "from pod three")
        volume.release("three")
        volume.expect_gone()
        expect_nothing_on_own_disk(client)

    with subtest("a volume that is released before the repair does not hold up the node"):
        volume.mount("one")
        t.assertEqual(volume.read("one", "file"), "from pod three")
        restart_nas(nas.crash)
        # Until the NAS refuses the old connection, the node cannot know that its disk is gone.
        repeat_while_down(lambda: volume.unpublish(volume.pod("one")))
        repeat_while_down(volume.unstage)
        volume.detach()
        volume.expect_gone()
        volume.mount("one")
        t.assertEqual(volume.read("one", "file"), "from pod three")
        check_flushed(volume, "one", "reboot")
        volume.release("one")
        volume.expect_gone()

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
