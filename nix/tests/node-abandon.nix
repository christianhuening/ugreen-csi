# Somebody gives a volume up while the node still takes the connection for healthy, and a write is under way that the
# NAS never answers: right after the NAS has gone, and while a disk of the NAS hangs. The kernel waits ten minutes for
# such a write, but the command must not. Another volume is in use on the node all the time, and nothing happens to it.
# nix/tests/node.nix has the other cases of `node abandon`.
{ machines, self, ... }:

let
  program = self.packages.x86_64-linux.default;
in
{
  nodes = {
    nas = {
      imports = [ machines.nas ];
      boot.kernelModules = [
        "dm_delay"
        "dm_mod"
        "nvmet_tcp"
      ];
      environment.systemPackages = [
        (program.override { testSupport = true; })
      ];
    };
    client =
      { pkgs, ... }:
      {
        imports = [ machines.client ];
        environment.systemPackages = [
          program
          pkgs.grpcurl
        ];
        systemd.services.node-plugin = {
          path = [
            pkgs.e2fsprogs
            pkgs.nftables
            pkgs.util-linux
          ];
          script = ''
            exec ${program}/bin/ugreen-csi node --csi-address /run/ugreen-csi/csi.sock --node-name client \
              --kubelet-directory /data/kubelet --storage-address 192.0.2.10 --state-directory /data/plugin
          '';
          serviceConfig.RuntimeDirectory = "ugreen-csi";
        };
      };
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/disk.py}
    import time

    # Half of the volume, so the large file below cannot miss it.
    SPOT_LENGTH = 32 * 2048
    PLUGINS = "/data/kubelet/plugins/kubernetes.io/csi/ugreen-csi.huenix.de"
    POD = "/data/kubelet/pods/one/volumes/kubernetes.io~csi/pvc-1/mount"
    OTHER_POD = "/data/kubelet/pods/two/volumes/kubernetes.io~csi/pvc-2/mount"


    def connection_of(connected: Export) -> str:
        """The directory of an export's connection in /sys."""
        file = client.succeed(f"grep --files-with-matches --line-regexp {connected.nqn} /sys/class/nvme/*/subsysnqn")
        return file.strip().removesuffix("/subsysnqn")


    def messages_about(connection: str) -> str:
        """What the kernel has reported about a connection. Every reset leaves something there."""
        return client.succeed(f"dmesg | grep 'nvme {connection.rpartition('/')[2]}:'")


    def wait_for_write_under_way() -> None:
        """Waits until the kernel has sent a write and got no answer. For the node, the connection is still healthy."""
        connection = connection_of(export)
        client.wait_until_succeeds(f"grep --invert-match ' 0$' {connection}/nvme*c*n*/inflight", timeout=SOON)
        client.succeed(f"grep live {connection}/state")


    def give_up() -> None:
        """Runs `node abandon`, and checks that it takes everything of the volume off the node in reasonable time."""
        started_at = time.monotonic()
        status, output = client.execute(
            f"ugreen-csi node abandon {volume.volume_id} --confirm {volume.volume_id} --state-directory /data/plugin 2>&1",
            timeout=timedelta(minutes=4),
        )
        print(f"RESULT the volume was given up after {time.monotonic() - started_at:.0f} s: {output}")
        t.assertEqual(status, 0, output)
        t.assertIn("Done. What had not reached the NAS is lost.", output)
        client.fail(f"grep {export.nqn} /sys/class/nvme/*/subsysnqn", f"mountpoint {volume.staging}")
        t.assertEqual(connection_of(other_export), other_connection)
        t.assertEqual(client.succeed(f"cat {other_connection}/nvme*c*n*/queue/io_timeout"), "600000\n")


    set_up("192.0.2.10")
    put_volume_on_mapper()
    target_tool("open-port")
    file, other_file = "/volume1/first.img", "/volume1/second.img"
    for new_file in [file, other_file]:
        nas.succeed(f"fallocate -l 64M {new_file} && mkfs.ext4 -q -b 4096 -E nodiscard {new_file} && sync")
    client.succeed(
        f"mkdir -p {PLUGINS}/first/globalmount {PLUGINS}/second/globalmount /data/plugin",
        f"mkdir -p $(dirname {POD}) $(dirname {OTHER_POD})",
        "systemctl start node-plugin",
    )
    client.wait_until_succeeds(f"test -S {CSI_SOCKET}", timeout=SOON)
    export, other_export = Export("first", 1, client, file), Export("second", 1, client, other_file)
    volume = Volume(client, export.volume_id, f"{PLUGINS}/first/globalmount")
    other_volume = Volume(client, other_export.volume_id, f"{PLUGINS}/second/globalmount")
    for new_export in [export, other_export]:
        new_export.create()

    with subtest("something else on the node writes to another volume all the time"):
        other_volume.publish(other_export, OTHER_POD)
        other_connection = connection_of(other_export)
        client.succeed(
            "cat > /tmp/writer << 'END'\n"
            f"while echo line >> {OTHER_POD}/lines && sync {OTHER_POD}/lines; do echo round >> /tmp/rounds; sleep 0.1; done"
            "\nEND",
            "systemd-run --unit writer --setenv=PATH=\"$PATH\" bash /tmp/writer",
        )
        client.wait_until_succeeds("test -s /tmp/rounds", timeout=SOON)

    with subtest("a volume is given up when the NAS has just gone"):
        volume.publish(export, POD)
        client.succeed(f"echo is safe > {POD}/file; sync --file-system {POD}")
        nas.block()
        client.succeed(f"echo will be lost > {POD}/file; systemd-run sync --file-system {POD}")
        wait_for_write_under_way()
        give_up()
        nas.unblock()
        wait_for_more_writes(client)
        volume.publish(export, POD)
        t.assertEqual(client.succeed(f"cat {POD}/file"), "is safe\n")

    with subtest("a volume is given up while the NAS answers, but its disk hangs"):
        _, spot = find_spot(file)
        # Holds up writes for an hour.
        change_disk(spot, f"delay {DISK} {spot} 0 {DISK} {spot} 3600000 {DISK} {spot} 0")
        client.succeed(f"systemd-run dd if=/dev/urandom of={POD}/large bs=1M count=40 conv=fsync")
        # The keep-alive of the connection goes on, so for the node it stays healthy.
        time.sleep(10)
        wait_for_write_under_way()
        wait_for_more_writes(client)
        other_messages = messages_about(other_connection)
        rounds = int(client.succeed("wc --lines < /tmp/rounds"))
        give_up()
        # The other connection was not even reset for a moment.
        t.assertEqual(messages_about(other_connection), other_messages)
        t.assertGreater(int(client.succeed("wc --lines < /tmp/rounds")), rounds + 10)
        heal_disk(spot)
        volume.publish(export, POD)
        t.assertEqual(client.succeed(f"cat {POD}/file"), "is safe\n")
  '';
}
