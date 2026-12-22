# The shared machines are what the other tests take them for.
{ machines, ... }:

{
  nodes = {
    # Extra disks and Docker are what other tests add. They must not disturb /volume1.
    nas = {
      imports = [ machines.nas ];
      virtualisation.docker.enable = true;
      virtualisation.emptyDiskImages = [ 64 ];
    };
    inherit (machines) client secondClient;
  };

  testScript =
    { nodes, ... }:
    ''
      start_all()
      for machine in machines:
          machine.wait_for_unit("multi-user.target")

      with subtest("the NAS runs the kernel of a UGREEN NAS, the clients run the current one"):
          t.assertEqual(nas.succeed("uname -r").strip(), "6.18.15")
          for machine in [client, secondClient]:
              t.assertEqual(
                  machine.succeed("uname -r").strip(),
                  "${nodes.client.boot.kernelPackages.kernel.modDirVersion}",
              )

      with subtest("the NAS has an ext4 volume with room for the agent's reserve"):
          mount = nas.succeed("findmnt --noheadings --output SOURCE,FSTYPE --mountpoint /volume1")
          device = nas.succeed("realpath /dev/disk/by-id/virtio-volume1").strip()
          t.assertEqual(mount.split(), [device, "ext4"])
          free_bytes = int(nas.succeed("findmnt --noheadings --bytes --output AVAIL /volume1"))
          t.assertGreater(free_bytes, 60 * 1024**3)

      with subtest("Docker runs on the NAS"):
          nas.wait_for_unit("docker.service")
          nas.succeed("docker info")

      with subtest("the NAS can load the NVMe target"):
          nas.fail("test -e /sys/module/nvmet")
          nas.succeed("modprobe nvmet_tcp")
          nas.succeed("test -d /sys/kernel/config/nvmet/subsystems")

      with subtest("the clients are ready to connect"):
          for machine in [client, secondClient]:
              machine.succeed("test -d /sys/module/nvme_tcp")
              t.assertEqual(
                  machine.succeed("cat /sys/module/nvme_core/parameters/multipath").strip(), "Y"
              )
              machine.succeed("nvme version")

      with subtest("the machines reach each other at their fixed addresses"):
          for address in ["192.0.2.10", "192.0.2.11", "192.0.2.12"]:
              nas.succeed(f"ping -c 1 -W 5 {address}")
              client.succeed(f"ping -c 1 -W 5 {address}")
          for address in ["2001:db8:1::10", "2001:db8:1::11", "2001:db8:1::12"]:
              client.wait_until_succeeds(f"ping -c 1 -W 5 {address}")
          t.assertIn("192.0.2.10", client.succeed("getent ahostsv4 nas"))
    '';
}
