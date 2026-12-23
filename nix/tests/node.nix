# The node plugin as Kubernetes sees it: a volume from the first call to the last, the repair after the NAS has made
# a new attachment, and what happens when somebody has to give a volume up.
{ machines, self, ... }:

let
  program = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  nodes = {
    nas = {
      imports = [ machines.nas ];
      boot.kernelModules = [ "nvmet_tcp" ];
      environment.systemPackages = [ program ];
    };
    client =
      { pkgs, ... }:
      {
        imports = [ machines.client ];
        environment.systemPackages = [
          program
          pkgs.grpcurl
          pkgs.nftables
        ];
        systemd.services.node-plugin = {
          path = [
            "/run/slow-programs" # Empty, except in the test that needs time to stop the plugin.
            pkgs.e2fsprogs
            pkgs.nftables
            pkgs.util-linux
          ];
          # A mount namespace of its own that is linked with the host's, like that of the plugin's container.
          script = ''
            exec unshare --mount --propagation "''${PROPAGATION:-unchanged}" ${program}/bin/ugreen-csi node \
              --csi-address /run/ugreen-csi/csi.sock --node-name client --kubelet-directory "/data/kube let" \
              --storage-address 192.0.2.10 --state-directory /data/plugin
          '';
          serviceConfig = {
            RuntimeDirectory = "ugreen-csi";
            EnvironmentFile = "-/run/node-plugin.env";
            # As in a container: only the plugin is told to end, and everything else is killed when it has ended.
            KillMode = "mixed";
          };
        };
      };
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/csi_client.py}
    MIB = 1024 * 1024
    KUBELET = "/data/kube let"  # The kernel writes the blank as \040 in the mount table.


    def pod_directory(pod: str) -> str:
        return f"{KUBELET}/pods/{pod}/volumes/kubernetes.io~csi/pvc-1/mount"


    def create_volume(name: str, megabytes: int) -> str:
        file = f"/volume1/{name}.img"
        nas.succeed(f"fallocate -l {megabytes}M {file} && mkfs.ext4 -q -b 4096 -E nodiscard {file}")
        return file


    def make_directories(name: str, pods: list[str]) -> str:
        """What Kubernetes creates before it calls, and returns the staging path."""
        staging = f"{KUBELET}/plugins/kubernetes.io/csi/ugreen-csi.huenix.de/{name}/globalmount"
        client.succeed(f"mkdir -p '{staging}'")
        for pod in pods:
            client.succeed(f"mkdir -p \"$(dirname '{pod_directory(pod)}')\"")
        return staging


    def start_plugin(**environment: str) -> None:
        lines = "".join(f"{name}={value}\\n" for name, value in environment.items())
        client.succeed(f"printf '{lines}' > /run/node-plugin.env")
        client.succeed("systemctl restart node-plugin")
        client.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)


    def layers(path: str) -> int:
        """The number of mounts that the host sees there."""
        table = client.succeed("cat /proc/self/mountinfo")
        return [line.split()[4] for line in table.splitlines()].count(path.replace(" ", "\\040"))


    def connections() -> list[str]:
        return client.succeed("cat /sys/class/nvme/*/subsysnqn 2>/dev/null || true").split()


    def wait_until_disk_is_gone() -> None:
        # Not always nvme0n1: the number at the end goes up while a dead disk is still mounted.
        client.wait_until_fails("ls /dev/nvme*n*", timeout=timedelta(seconds=60))


    def read(path: str) -> str:
        return client.succeed(f"cat '{path}'").strip()


    def begin_to_abandon() -> None:
        """Runs `node abandon` until it asks for the volume's ID."""
        client.succeed(
            "rm --force /tmp/answer && mkfifo /tmp/answer",
            f"(sleep infinity > /tmp/answer & {abandon} < /tmp/answer || echo exit code $?) > /tmp/late 2>&1 &",
        )
        client.wait_until_succeeds("grep 'type the volume' /tmp/late", timeout=SOON)


    def confirm_too_late() -> None:
        """Types the ID, but the command changes nothing any more."""
        client.succeed(f"echo {volume.volume_id} > /tmp/answer")
        client.wait_until_succeeds("grep 'exit code 1' /tmp/late", timeout=SOON)
        t.assertIn("nothing was changed", client.succeed("cat /tmp/late"))


    # Where the only volume of the node has its time limit for requests, in milliseconds.
    REQUEST_TIMEOUT = "/sys/block/nvme*c*n*/queue/io_timeout"


    def shorten_request_timeout() -> None:
        """What an interrupted `node abandon` can leave behind in the worst case."""
        client.succeed(f"echo 5000 > {REQUEST_TIMEOUT}")


    def request_timeout() -> str:
        return client.succeed(f"cat {REQUEST_TIMEOUT}").strip()


    set_up("192.0.2.10")
    target_tool("open-port")
    client.succeed(f"mkdir -p '{KUBELET}' /data/plugin")
    ONE, TWO = pod_directory("one"), pod_directory("two")
    file = create_volume("first", 300)
    first = Export("first", 1, client, file)
    volume = Volume(client, first.volume_id, make_directories("first", ["one", "two"]), group=2000)

    with subtest("a node on which mounts do not reach the pods takes no volume"):
        first.create()
        start_plugin(PROPAGATION="private")
        problem = expect_error("FailedPrecondition", call_csi, client, "Identity/Probe", {})
        t.assertIn("Bidirectional", problem)
        t.assertIn("Bidirectional", expect_error("Unavailable", volume.stage, first))
        t.assertEqual(connections(), [])

    with subtest("the plugin is ready and has put its firewall in place"):
        client.succeed("nft delete table inet ugreen_csi_node")
        start_plugin()
        t.assertEqual(call_csi(client, "Identity/Probe", {}), {"ready": True})
        t.assertIn("ip daddr 192.0.2.10 tcp dport 4420 drop", client.succeed("nft list table inet ugreen_csi_node"))
        info = call_csi(client, "Node/NodeGetInfo", {})
        t.assertEqual(info, {"nodeId": "client", "maxVolumesPerNode": "64"})

    with subtest("a volume is staged and shown to a pod"):
        volume.stage(first)
        volume.stage(first)
        t.assertEqual((layers(volume.staging), connections()), (1, [first.nqn]))
        volume.publish(first, ONE)
        t.assertEqual(client.succeed(f"stat --format '%g %a' '{ONE}'").strip(), "2000 2775")
        # Only what an application has flushed outlives its disk.
        client.succeed(f"echo from the first disk > '{ONE}/file'; sync '{ONE}/file' '{ONE}'")

    with subtest("the repeated call changes nothing"):
        client.succeed(f"chgrp 0 '{ONE}'")
        volume.publish(first, ONE)
        t.assertEqual((layers(volume.staging), layers(ONE)), (1, 1))
        t.assertEqual(client.succeed(f"stat --format %g '{ONE}'").strip(), "0")

    with subtest("a second pod gets the volume only if the access mode allows it"):
        volume.capability["access_mode"] = {"mode": "SINGLE_NODE_SINGLE_WRITER"}
        t.assertIn(ONE, expect_error("FailedPrecondition", volume.publish, first, TWO))
        client.fail(f"test -e '{TWO}'")
        volume.publish(first, ONE)
        volume.capability["access_mode"] = {"mode": "SINGLE_NODE_MULTI_WRITER"}
        volume.publish(first, TWO)
        t.assertEqual(read(f"{TWO}/file"), "from the first disk")

    with subtest("the volume grows while it is in use"):
        expect_error("Unavailable", volume.expand, ONE, 600 * MIB)
        nas.succeed(f"fallocate --keep-size -l 600M {file} && truncate -s 600M {file}")
        target_tool(f"announce-new-size {first.attachment}")
        t.assertEqual(volume.expand(ONE, 600 * MIB), 600 * MIB)
        used, total = volume.bytes_used_and_total(ONE)
        t.assertGreater(total, 500 * MIB)
        t.assertLess(used, 100 * MIB)
        expect_error("NotFound", volume.bytes_used_and_total, f"{KUBELET}/pods")

    with subtest("after the NAS has made a new attachment, both pods get the new disk"):
        first.withdraw()
        wait_until_disk_is_gone()
        t.assertIn("Kubernetes attaches the volume again", expect_error("Unavailable", volume.publish, first, ONE))
        client.fail(f"cat '{ONE}/file'")
        second = Export("first", 2, client, file)
        second.create()
        volume.publish(second, ONE)
        t.assertEqual(read(f"{ONE}/file"), "from the first disk")
        client.fail(f"cat '{TWO}/file'")
        volume.publish(second, TWO)
        t.assertEqual(read(f"{TWO}/file"), "from the first disk")
        t.assertEqual((layers(volume.staging), layers(ONE), layers(TWO)), (2, 2, 2))
        t.assertIn("comes late", expect_error("Unavailable", volume.publish, first, ONE))
        t.assertEqual(connections(), [second.nqn])

    with subtest("a connection that still tries to come back makes way for the new attachment"):
        nas.block()
        client.wait_until_succeeds("grep connecting /sys/class/nvme/*/state", timeout=timedelta(seconds=60))
        second.withdraw()
        third = Export("first", 3, client, file)
        third.create()
        nas.unblock()
        volume.publish(third, ONE)
        volume.publish(third, TWO)
        t.assertEqual(connections(), [third.nqn])
        for path in [ONE, TWO]:
            t.assertEqual(read(f"{path}/file"), "from the first disk")

    with subtest("a call that was killed halfway is completed by the next one"):
        export = third
        for step in ["connect", "find-disk", "mount", "apply-group", "show-in-pod", "answer"]:
            export.withdraw()
            wait_until_disk_is_gone()
            export = Export("first", int(export.attachment.split()[1]) + 1, client, file)
            export.create()
            start_plugin(UGREEN_CSI_TEST_STOP_AT=step)
            expect_error("Unavailable", volume.publish, export, ONE)
            client.wait_until_succeeds("systemctl show --property ExecMainStatus node-plugin | grep =42", timeout=SOON)
            t.assertGreater(layers(ONE), 0)
            start_plugin()
            volume.publish(export, ONE)
            t.assertEqual(read(f"{ONE}/file"), "from the first disk")
            t.assertEqual(connections(), [export.nqn])

    with subtest("a volume that a monitoring pod keeps mounted goes to the next pod all the same"):
        client.succeed(f"echo written last > '{ONE}/last'")
        volume.unpublish(TWO)
        volume.unpublish(TWO)
        client.succeed("systemd-run --unit monitoring unshare --mount --propagation private $(which sleep) infinity")
        volume.unpublish(ONE)
        client.fail(f"test -e '{ONE}' -o -e '{TWO}'")
        for _round in range(2):
            t.assertIn("still has the volume mounted", expect_error("Unavailable", volume.unstage))
            t.assertEqual((layers(volume.staging), connections()), (0, [export.nqn]))
            volume.stage(export)
            volume.publish(export, ONE)
            t.assertEqual(read(f"{ONE}/last"), "written last")
            client.succeed(f"echo x >> '{ONE}/rounds'")
            volume.unpublish(ONE)
        t.assertIn("still has the volume mounted", expect_error("Unavailable", volume.unstage))

    with subtest("the volume leaves the node, and everything has reached the NAS"):
        client.succeed("systemctl stop monitoring")
        volume.unstage()
        volume.unstage()
        t.assertEqual((layers(volume.staging), connections()), (0, []))
        t.assertEqual(client.succeed("ls /data/plugin/volumes"), "")
        export.withdraw()
        nas.succeed(f"e2fsck -fn {file}")
        for name, content in [("last", "written last\n"), ("rounds", "x\nx\n")]:
            t.assertEqual(nas.succeed(f"debugfs -R 'cat {name}' {file} 2>/dev/null"), content)

    export = Export("second", 1, client, create_volume("second", 100))
    export.create()
    volume = Volume(client, export.volume_id, make_directories("second", ["three", "four"]))
    THREE, FOUR = pod_directory("three"), pod_directory("four")
    abandon = f"env UGREEN_CSI_STATE_DIRECTORY=/data/plugin $(which ugreen-csi) node abandon {volume.volume_id}"
    abandon_confirmed = f"{abandon} --confirm {volume.volume_id}"

    with subtest("a plugin that is told to end completes the work of a cancelled call"):
        client.succeed(
            "mkdir -p /run/slow-programs/bin",
            "printf '#!/bin/sh\nsleep 8\nexec %s \"$@\"\n' $(which e2fsck) > /run/slow-programs/bin/e2fsck",
            "chmod +x /run/slow-programs/bin/e2fsck",
        )
        expect_error("DeadlineExceeded", volume.stage, export, 3)
        t.assertEqual(layers(volume.staging), 0)
        client.succeed("systemctl stop node-plugin")
        t.assertEqual(layers(volume.staging), 1)
        client.succeed("journalctl --unit node-plugin | grep 'waiting for the work'", "rm -r /run/slow-programs")
        start_plugin()

    with subtest("a file system that has stopped after an error is not taken for a healthy one"):
        volume.publish(export, THREE)
        client.succeed(f"echo is safe > '{THREE}/file'; sync --file-system '{THREE}'")
        client.succeed("echo a test > /sys/fs/ext4/nvme*/trigger_fs_error")
        client.fail(f"touch '{THREE}/new'")
        volume.publish(export, THREE)
        t.assertIn("has stopped after an error", expect_error("Unavailable", volume.publish, export, FOUR))
        for leave in [lambda: volume.unpublish(THREE), volume.unstage]:
            t.assertIn("has stopped after an error", expect_error("Unavailable", leave))
        t.assertEqual((layers(volume.staging), layers(THREE)), (1, 1))
        client.succeed(abandon_confirmed)
        t.assertEqual((layers(volume.staging), layers(THREE), connections()), (0, 1, []))
        volume.unpublish(THREE)
        volume.unstage()
        volume.publish(export, THREE)
        client.succeed(f"grep 'is safe' '{THREE}/file' && touch '{THREE}/new'")

    with subtest("a volume can be given up while the NAS is away"):
        # The same kind of write as below. Afterwards the kernel has everything in memory that it needs for that without
        # the NAS, also the list of free blocks. Reading the file is not enough.
        client.succeed(f"echo is safe > '{THREE}/file'; sync --file-system '{THREE}'")
        nas.block()
        within_5_seconds(client, f"echo will be lost > '{THREE}/file'")
        for leave in [lambda: volume.unpublish(THREE), volume.unstage]:
            shorten_request_timeout()
            t.assertIn("node abandon", expect_error("Unavailable", leave))
            t.assertEqual(request_timeout(), "600000")
        client.fail(f"echo wrong | {abandon}")
        t.assertEqual((connections(), request_timeout()), ([export.nqn], "600000"))
        output = client.succeed(abandon_confirmed)
        print(output)
        t.assertIn("IS LOST", output)
        t.assertEqual((layers(volume.staging), layers(THREE), connections()), (0, 1, []))
        volume.unpublish(THREE)
        t.assertIn("not on this node", client.succeed(abandon_confirmed))
        volume.unstage()
        nas.unblock()
        # The NAS never noticed anything, so there is no new attachment.
        volume.publish(export, THREE)
        client.succeed(f"echo again >> '{THREE}/file'; sync --file-system '{THREE}'")
        # The first attempt to write everything back has ended with an error. That was about the disk that is gone.
        volume.unpublish(THREE)
        volume.unstage()
        volume.publish(export, THREE)


    def interrupt_abandon(unit: str) -> None:
        """Cuts the NAS off, starts `node abandon` and kills it in the middle."""
        # While the node has not noticed yet that the NAS is away, the reset of the connection takes about a minute.
        nas.block()
        client.succeed(f"systemd-run --unit {unit} {abandon_confirmed}")
        client.wait_until_succeeds("grep resetting /sys/class/nvme/*/state", timeout=timedelta(seconds=5))
        client.succeed(f"systemctl kill --signal KILL {unit}")
        t.assertEqual((layers(volume.staging), connections()), (1, [export.nqn]))


    with subtest("a volume that is in use again after an interrupted attempt has its normal settings"):
        interrupt_abandon("interrupted-attempt")
        nas.unblock()
        client.wait_until_succeeds("grep live /sys/class/nvme/*/state", timeout=timedelta(seconds=90))
        # Already before Kubernetes calls again: the kernel sends what was waiting at once.
        t.assertEqual(request_timeout(), "600000")
        for call in [lambda: volume.stage(export), lambda: volume.publish(export, THREE)]:
            shorten_request_timeout()
            call()
            t.assertEqual(request_timeout(), "600000")
        t.assertEqual((layers(volume.staging), layers(THREE), connections()), (1, 1, [export.nqn]))
        client.succeed(f"echo once more >> '{THREE}/file'; sync --file-system '{THREE}'")

    with subtest("an interrupted attempt to give a volume up is completed by the next one"):
        interrupt_abandon("first-attempt")
        client.succeed(abandon_confirmed)
        t.assertEqual((layers(volume.staging), layers(THREE), connections()), (0, 1, []))
        nas.unblock()
        volume.publish(export, THREE)
        t.assertIn("again", read(f"{THREE}/file"))

    with subtest("a dead volume can be given up although its connection is gone"):
        client.succeed(
            f"systemd-run --unit user --property 'WorkingDirectory={volume.staging}' $(which sleep) infinity"
        )
        export.withdraw()
        wait_until_disk_is_gone()
        t.assertEqual((layers(volume.staging), connections()), (1, []))
        t.assertIn("already gone", client.succeed(abandon_confirmed))
        # A restarting container must not find an empty directory.
        t.assertEqual((layers(volume.staging), layers(THREE)), (0, 2))
        client.succeed("systemctl stop user")
        export.create()
        volume.publish(export, THREE)
        t.assertIn("again", read(f"{THREE}/file"))

    with subtest("nothing is given up if the connection works again before the answer"):
        # As above: for the write below, the kernel must not need anything from the NAS.
        client.succeed(f"echo before the failure >> '{THREE}/file'; sync --file-system '{THREE}'")
        nas.block()
        within_5_seconds(client, f"echo waiting for the NAS >> '{THREE}/file'")
        client.wait_until_succeeds("grep connecting /sys/class/nvme/nvme*/state", timeout=timedelta(seconds=60))
        begin_to_abandon()
        t.assertIn("state Connecting", client.succeed("cat /tmp/late"))
        nas.unblock()
        client.wait_until_succeeds("grep live /sys/class/nvme/nvme*/state", timeout=timedelta(seconds=60))
        confirm_too_late()
        t.assertEqual((layers(volume.staging), connections()), (1, [export.nqn]))
        # The pod goes on, and nothing is lost.
        client.succeed(f"echo works again >> '{THREE}/file' && sync --file-system '{THREE}'")
        client.succeed("echo 3 > /proc/sys/vm/drop_caches")
        t.assertEqual(read(f"{THREE}/file").splitlines()[-2:], ["waiting for the NAS", "works again"])

    with subtest("nothing is given up if the volume has been repaired before the answer"):
        begin_to_abandon()
        export.withdraw()
        wait_until_disk_is_gone()
        export = Export("second", 2, client, export.file)
        export.create()
        volume.publish(export, THREE)
        confirm_too_late()
        t.assertEqual((layers(volume.staging), layers(THREE), connections()), (2, 4, [export.nqn]))
        t.assertIn("again", read(f"{THREE}/file"))
        volume.unpublish(THREE)
        volume.unstage()

    with subtest("the log tells what a check has repaired"):
        export.withdraw()
        # The file's name stays, but not what it stands for. And ext4 is marked as damaged, so that the check looks.
        nas.succeed(f"debugfs -w -R 'clri file' {export.file}", f"debugfs -w -R 'ssv state 2' {export.file}", "sync")
        export = Export("second", 3, client, export.file)
        export.create()
        volume.publish(export, THREE)
        client.fail(f"test -e '{THREE}/file'")
        lines = client.succeed("journalctl --sync; journalctl --unit node-plugin --output cat").splitlines()
        [warning] = [line for line in lines if "Entry 'file'" in line]
        for part in ["WARN", "the check has repaired errors in the file system", volume.volume_id]:
            t.assertIn(part, warning)
        volume.unpublish(THREE)
        volume.unstage()

    with subtest("the firewall table comes back when somebody removes it"):
        client.succeed("nft delete table inet ugreen_csi_node")
        client.wait_until_succeeds("nft list table inet ugreen_csi_node", timeout=timedelta(seconds=60))
  '';
}
