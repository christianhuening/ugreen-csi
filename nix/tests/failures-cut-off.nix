# A node loses the volume while nobody can reach it: its network is cut, or it stands still. The volume goes to another
# node and comes back, and then the first node wakes up with its old connection and with writes that it had not sent yet.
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
    secondClient.imports = [
      machines.secondClient
      cluster.node
    ];
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}
    import os
    import signal


    def qemu_process(node: QemuMachine) -> int:
        """The process that is the machine. The test driver only knows the one that has started it."""
        assert node.pid
        waiting = [node.pid]
        while waiting:
            process = waiting.pop()
            with open(f"/proc/{process}/comm") as file:
                if file.read().startswith("qemu-system"):
                    return process
            with open(f"/proc/{process}/task/{process}/children") as file:
                waiting.extend(int(child) for child in file.read().split())
        raise AssertionError("QEMU is not running")


    def is_on_nas(text: str) -> bool:
        status, _ = nas.execute(f"grep --quiet --text --fixed-strings {shlex.quote(text)} {data_file(volume_id)}")
        return status == 0


    def write_unsent(text: str) -> None:
        """Writes twice on the node that is cut off: into its memory, and as a request that waits for the NAS."""
        directory = lost.pod("pod")
        for unit, command in [
            ("in-memory", f"echo {text} | dd of={directory}/file conv=notrunc"),
            ("request", f"printf %-4096s {shlex.quote(text)} | dd of={directory}/block bs=4096 oflag=direct conv=notrunc"),
        ]:
            secondClient.succeed(f"systemd-run --quiet --unit {unit} --setenv=PATH=\"$PATH\" sh -c {shlex.quote(command)}")
        secondClient.succeed("sleep 1; systemctl is-active request")


    def expect_refused(nqn: str) -> None:
        """The node has tried to come back and does not try it any more."""
        nas.wait_until_succeeds(f"dmesg | grep 'connect request for invalid subsystem {nqn}'", timeout=RECONNECT)
        lost.node.wait_until_fails(f"grep --line-regexp {nqn} /sys/class/nvme/*/subsysnqn", timeout=SOON)


    def checksum_on_nas(volume: PodVolume, file: str) -> str:
        forget_cached(volume.node)
        return volume.node.succeed(f"sha256sum {volume.pod('pod')}/{file}").split()[0]


    set_up_cluster([client, secondClient])
    volume_id = provision("data", 256)
    # The controller runs on `client`, so it is always the other node that is cut off.
    other, lost = PodVolume(client, volume_id), PodVolume(secondClient, volume_id)

    with subtest("a node is cut off while it writes, and the volume goes to another node and back"):
        lost.mount("pod")
        lost.write("pod", "file", "version 1")
        secondClient.succeed(f"dd if=/dev/zero of={lost.pod('pod')}/block bs=4096 count=1 conv=fsync")
        start_writing(lost, "pod", "cut-off")
        wait_for_flushed_files(lost, "cut-off", 30)
        first = lost.context
        secondClient.block()
        write_unsent("unsent text")
        lost.detach()
        expect_fenced(volume_id)

        other.mount("pod")
        t.assertEqual(other.read("pod", "file"), "version 1")
        check_flushed(other, "pod", "cut-off")
        other.write("pod", "file", "version 2")
        other.release("pod")

        # Kubernetes attaches it, but the calls to the node have to wait.
        lost.attach()
        t.assertEqual(lost.generation(), int(first["generation"]) + 2)

    with subtest("the old connection is refused, and the writes that the node still had never arrive"):
        before = nas.succeed(last_write(volume_id))
        secondClient.unblock()
        expect_refused(first["subsystemNqn"])
        secondClient.wait_until_fails("systemctl is-active writer", timeout=SOON)
        # Otherwise the application would take the write for a success.
        secondClient.wait_until_succeeds("systemctl is-failed request", timeout=SOON)
        t.assertEqual(nas.succeed(last_write(volume_id)), before)
        t.assertFalse(is_on_nas("unsent text"))
        t.assertTrue(is_on_nas("version 2"))

    with subtest("late calls with the old attachment do not bring it back"):
        for late_call in [lambda: lost.stage(first), lambda: lost.show("pod", first)]:
            t.assertIn("the disk is gone", expect_error("Unavailable", late_call))
        t.assertEqual(lost.connections(), [])

    with subtest("the pod on the node that was cut off goes on with the volume as the other node has left it"):
        lost.show("pod")
        t.assertEqual(lost.read("pod", "file"), "version 2")
        check_flushed(lost, "pod", "cut-off")
        lost.write("pod", "file", "version 3")
        for late_call in [lambda: lost.stage(first), lambda: lost.show("pod", first)]:
            t.assertIn("comes late", expect_error("Unavailable", late_call))
        t.assertEqual(lost.connections(), [lost.context["subsystemNqn"]])

    with subtest("a detach for a node that does not hold the volume changes nothing"):
        start_writing(lost, "pod", "undisturbed")
        wait_for_flushed_files(lost, "undisturbed", 20)
        other.detach()
        t.assertEqual(exports(), [lost.context["subsystemNqn"]])
        message = expect_error("FailedPrecondition", other.attach)
        t.assertIn("attached to node secondclient", message)
        wait_for_flushed_files(lost, "undisturbed", 40)
        secondClient.succeed("systemctl is-active writer")

    with subtest("a machine stands still while the volume moves"):
        machine_process = qemu_process(secondClient)
        second = lost.context
        os.kill(machine_process, signal.SIGSTOP)
        lost.detach()
        expect_fenced(volume_id)
        other.mount("pod")
        check_flushed(other, "pod", "undisturbed")
        pressure = checksum_on_nas(other, "undisturbed/pressure")
        other.write("pod", "file", "version 4")
        start_writing(other, "pod", "meanwhile")
        wait_for_flushed_files(other, "meanwhile", 30)

    with subtest("when it wakes up, its writes do not arrive and do not disturb the other node"):
        os.kill(machine_process, signal.SIGCONT)
        expect_refused(second["subsystemNqn"])
        secondClient.wait_until_fails("systemctl is-active writer", timeout=SOON)
        files = int(client.succeed("wc --lines < /tmp/shared/meanwhile.files"))
        wait_for_flushed_files(other, "meanwhile", files + 20)
        client.succeed("systemctl stop writer")
        check_flushed(other, "pod", "meanwhile")
        check_flushed(other, "pod", "undisturbed")
        t.assertEqual(checksum_on_nas(other, "undisturbed/pressure"), pressure)
        t.assertEqual(other.read("pod", "file"), "version 4")
        t.assertIn("the disk is gone", expect_error("Unavailable", lost.show, "pod"))
        lost.unpublish(lost.pod("pod"))
        lost.unstage()
        lost.expect_gone()

    with subtest("a call for an attachment that is gone does not leave anything on a node"):
        started = time.monotonic()
        expect_error("Unavailable", lost.stage, second)
        t.assertLess(time.monotonic() - started, 10)
        lost.expect_gone()

    with subtest("a node whose address is not allowed gets nothing, until the owner allows it"):
        other.release("pod")
        change = "sed --in-place 's|^allowed_clients = .*|allowed_clients = {}|' /volume1/ugreen-csi/agent.toml"
        nas.succeed(change.format('["192.0.2.11"]'))
        replace_agent("systemctl restart agent")
        lost.attach()
        started = time.monotonic()
        expect_error("Unavailable", lost.stage, lost.context)
        t.assertLess(time.monotonic() - started, 30)
        lost.expect_gone()
        nas.succeed(change.format('["192.0.2.11", "192.0.2.12"]'))
        replace_agent("systemctl restart agent")
        lost.show("pod")
        t.assertEqual(lost.read("pod", "file"), "version 4")
        lost.release("pod")
        lost.expect_gone()
        nas.succeed(f"e2fsck -fn {data_file(volume_id)}")

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
