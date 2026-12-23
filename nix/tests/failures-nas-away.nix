# The NAS stays away while a node still has something to write. The node never gives the volume up by itself, and when the
# NAS comes back, everything arrives.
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


    def on_nas(file: str) -> str:
        """The content of a file in the detached volume."""
        return nas.succeed(f"debugfs -R 'cat {file}' {data_file(volume.volume_id)} 2> /dev/null").strip()


    def write_unsent(text: str) -> None:
        """Changes the file in the node's memory, without waiting for the NAS. To be called right after the NAS has gone:
        once the file system has something to write by itself, a change can wait for that."""
        within_5_seconds(client, f"echo {text} > {volume.pod('pod')}/file")


    def wait_until_connecting() -> None:
        client.wait_until_succeeds("grep connecting /sys/class/nvme/nvme*/state", timeout=SOON)


    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 64))

    def expect_waiting() -> None:
        """The node gives the NAS the whole time that it has for one call, and then keeps the volume."""
        started = time.monotonic()
        volume.expect_kept("not everything has reached the NAS yet")
        t.assertGreater(time.monotonic() - started, 40)
        t.assertEqual(volume.layers(volume.staging), 1)


    with subtest("while the NAS is away, a volume with unwritten data is not unstaged, however often that is tried"):
        volume.mount("pod")
        volume.write("pod", "file", "flushed")
        nas.block()
        write_unsent("late")
        volume.unpublish(volume.pod("pod"))
        for _ in range(3):
            expect_waiting()
        # Kubernetes also gives calls up and makes the next one, again and again.
        for _ in range(5):
            try:
                volume.unstage(seconds=1)
                raise Exception("the volume was given up")
            except CsiError as error:
                t.assertIn(error.code, ["Aborted", "Canceled", "DeadlineExceeded"])
        kill_plugin(client)
        expect_waiting()

    with subtest("when the NAS comes back, the data arrives, also if somebody has killed the process that waits"):
        # It ends only when the NAS answers. Written like this, the pattern does not match this command itself.
        client.succeed("pkill --signal KILL --full '[n]ode-helper sync'")
        nas.unblock()
        # Nobody knows whether that process has done its work. So nothing is taken for lost, and the next call does it.
        volume.expect_kept("signal: 9")
        volume.unstage()
        volume.expect_gone()
        volume.detach()
        t.assertEqual(on_nas("file"), "late")

    with subtest("an unmount that waits for the NAS since before a restart of the plugin keeps the volume here"):
        volume.mount("pod")
        nas.block()
        write_unsent("later")
        volume.unpublish(volume.pod("pod"))
        # For the plugin, it makes no difference who has begun it.
        client.succeed(f"systemd-run --quiet --unit unmounting $(which umount) {volume.staging}")
        client.wait_until_fails(f"grep {volume.staging} /proc/self/mountinfo", timeout=SOON)
        volume.expect_kept("an earlier unmount is still waiting for the NAS")
        client.succeed("systemctl is-active unmounting")
        nas.unblock()
        client.wait_until_fails("systemctl is-active unmounting", timeout=RECONNECT)
        volume.unstage()
        volume.expect_gone()
        volume.detach()
        t.assertEqual(on_nas("file"), "later")

    with subtest("an older connection that still tries to come back does not hold up the new attachment"):
        volume.mount("pod")
        nas.block()
        write_unsent("never sent")
        wait_until_connecting()
        client.succeed("echo 600 | tee /sys/class/nvme/nvme*/reconnect_delay")
        within_5_seconds(nas, f"ugreen-csi agent detach {volume.volume_id}")
        nas.unblock()
        old = volume.context
        # The connection to the agent comes back after a moment as well.
        client.wait_until_succeeds(f"timeout 1 bash -c '</dev/tcp/{NAS_ADDRESS}/7420'", timeout=SOON)
        volume.attach()
        t.assertEqual(volume.connections(), [old["subsystemNqn"]])
        t.assertEqual(volume.layers(volume.pod("pod")), 1)
        volume.show("pod")
        t.assertEqual(volume.connections(), [volume.context["subsystemNqn"]])
        t.assertEqual(volume.read("pod", "file"), "later")
        volume.release("pod")
        volume.expect_gone()

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
