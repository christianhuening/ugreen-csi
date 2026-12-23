# The NAS stays away while a node still has something to write. Neither the pod nor the volume leaves the node by itself,
# and when the NAS comes back, everything arrives.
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


    def write_unsent(directory: str, text: str) -> None:
        """Changes the file in the node's memory, without waiting for the NAS. To be called right after the NAS has gone:
        once the file system has something to write by itself, a change can wait for that."""
        within_5_seconds(client, f"echo {text} > {directory}/file")


    def running_write_backs() -> int:
        # Written like this, the pattern does not match this command itself.
        return int(client.succeed("pgrep --count --full '[n]ode-helper sync' || true"))


    def wait_for_write_back() -> None:
        """The process that writes back has begun, and it cannot end while the NAS is away."""
        client.wait_until_succeeds("pgrep --full '[n]ode-helper sync'", timeout=SOON)


    def wait_for_state(state: str) -> None:
        client.wait_until_succeeds(f"grep --line-regexp {state} /sys/class/nvme/nvme*/state", timeout=RECONNECT)


    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 64))

    def expect_refused_at_once() -> None:
        """While the connection is down, nothing leaves the node, and no call begins to write back."""
        started = time.monotonic()
        before = running_write_backs()
        volume.expect_kept_by_pod("pod", "the connection to the NAS is down")
        volume.expect_kept("the connection to the NAS is down")
        t.assertLess(time.monotonic() - started, 20)
        t.assertEqual(running_write_backs(), before)
        t.assertEqual(volume.layers(volume.staging), 1)


    def begin_to_unpublish_without_nas(text: str, seconds: float = 120) -> CallInBackground:
        """The NAS goes away right before the volume is written back, with this text on its way. The plugin waits there."""
        start_waiting_plugin(client, "write-back")
        unpublishing = volume.unpublish_in_background("pod", seconds)
        wait_until_step(client, "write-back")
        nas.block()
        write_unsent(volume.pod("pod"), text)
        return unpublishing


    with subtest("the NAS goes away while a volume is written back, and Kubernetes gives the call up"):
        volume.mount("pod")
        volume.write("pod", "file", "flushed")
        unpublishing = begin_to_unpublish_without_nas("late", seconds=20)
        started = time.monotonic()
        let_plugin_go_on(client)
        wait_for_write_back()
        t.assertTrue(unpublishing.is_running())
        try:
            unpublishing.answer()
            raise Exception("the call has not been given up")
        except CsiError as error:
            # Either side can notice first that the time is up.
            t.assertIn(error.code, ["DeadlineExceeded", "Canceled"], error.message)
        # The work goes on, and Kubernetes makes the next call, again and again.
        for _ in range(5):
            for leave in [lambda: volume.unpublish(volume.pod("pod")), volume.unstage]:
                t.assertIn("still running", expect_error("Aborted", leave))
        # It gives the NAS the whole time that it has, and only the log tells the end.
        end = (
            "NodeUnpublishVolume failed .*code=Unavailable .*has not finished in time and is still running"
            f".*ugreen-csi node abandon {volume.volume_id}"
        )
        client.wait_until_succeeds(f"journalctl --unit node-plugin --output cat | grep '{end}'", timeout=RECONNECT)
        t.assertGreater(time.monotonic() - started, 40)
        t.assertEqual(running_write_backs(), 1)

    with subtest("while the connection is down, neither the pod nor the volume leaves, however often that is tried"):
        wait_for_state("connecting")
        for _ in range(3):
            expect_refused_at_once()

    with subtest("something else that is mounted over the pod's directory does not hide that"):
        within_5_seconds(client, f"mount -t tmpfs other {volume.pod('pod')}")
        t.assertEqual(volume.layers(volume.pod("pod")), 2)
        expect_refused_at_once()
        within_5_seconds(client, f"umount {volume.pod('pod')}")

    with subtest("when the NAS comes back, the data arrives, also if somebody has killed the process that waits"):
        # It ends only when the NAS answers.
        client.succeed("pkill --signal KILL --full '[n]ode-helper sync'")
        nas.unblock()
        wait_for_state("live")
        # Nobody knows whether that process has done its work. So nothing is taken for lost, and the next call does it.
        volume.expect_kept_by_pod("pod", "signal: 9")
        volume.release("pod")
        volume.expect_gone()
        t.assertEqual(on_nas("file"), "late")

    with subtest("the data arrives also if the plugin was killed while it wrote the volume back"):
        volume.mount("pod")
        unpublishing = begin_to_unpublish_without_nas("after a restart")
        let_plugin_go_on(client)
        wait_for_write_back()
        t.assertTrue(unpublishing.is_running())
        kill_plugin(client)
        expect_error("Unavailable", unpublishing.answer)
        wait_for_state("connecting")
        # Nothing can end the process of the old plugin before the NAS answers.
        t.assertEqual(running_write_backs(), 1)
        expect_refused_at_once()
        nas.unblock()
        repeat_while_down(lambda: volume.unpublish(volume.pod("pod")))
        # The pod has gone, so everything has arrived. If the kubelet restarts now, Kubernetes only detaches the volume.
        volume.detach()
        client.wait_until_fails("grep . /sys/class/nvme/nvme*/subsysnqn", timeout=RECONNECT)
        volume.unstage()
        volume.expect_gone()
        volume.mount("pod")
        t.assertEqual(volume.read("pod", "file"), "after a restart")
        volume.release("pod")

    with subtest("an unmount that waits for the NAS since before a restart of the plugin keeps the volume here"):
        volume.mount("pod")
        volume.unpublish(volume.pod("pod"))
        nas.block()
        # Something else than a pod, because those can only go when everything has arrived.
        write_unsent(volume.staging, "later")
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
        write_unsent(volume.pod("pod"), "never sent")
        wait_for_state("connecting")
        # Here, nothing had begun to write back before the connection was down.
        t.assertEqual(running_write_backs(), 0)
        expect_refused_at_once()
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
