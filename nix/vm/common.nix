# The machines that the VM tests share, as NixOS modules. A test imports them and adds what it needs:
#
#   nodes.nas = {
#     imports = [ machines.nas ];
#     virtualisation.docker.enable = true;
#     virtualisation.emptyDiskImages = [ 1024 ]; # one more disk of 1024 MiB
#   };
#
# The addresses belong to the machine and not to the number of machines in the test:
#
#   nas           192.0.2.10   2001:db8:1::10
#   client        192.0.2.11   2001:db8:1::11
#   secondClient  192.0.2.12   2001:db8:1::12
{ nasKernelPackages }:

let
  network =
    lastPart:
    { lib, ... }:
    let
      ipv4Address = "192.0.2.${lastPart}";
      ipv6Address = "2001:db8:1::${lastPart}";
    in
    {
      networking = {
        primaryIPAddress = lib.mkForce ipv4Address;
        primaryIPv6Address = lib.mkForce ipv6Address;
        interfaces.eth1 = {
          ipv4.addresses = lib.mkForce [
            {
              address = ipv4Address;
              prefixLength = 24;
            }
          ];
          ipv6.addresses = lib.mkForce [
            {
              address = ipv6Address;
              prefixLength = 64;
            }
          ];
        };
        # A connection that fails in a test was stopped by the driver, never by NixOS.
        firewall.enable = false;
      };
    };

  # A node of the cluster.
  clientWith =
    lastPart:
    { pkgs, ... }:
    {
      imports = [ (network lastPart) ];
      boot.kernelModules = [ "nvme_tcp" ];
      environment.systemPackages = [ pkgs.nvme-cli ];
    };
in
{
  nas = {
    imports = [ (network "10") ];
    boot.kernelPackages = nasKernelPackages;
    # The defaults of these two ask the kernel package, and one from this older nixpkgs cannot answer.
    hardware.deviceTree.enable = false;
    system.boot.loader.kernelFile = "bzImage";

    # Large enough for the 50 GiB that the agent keeps free. The image takes only the space in use.
    # The serial number finds the disk, however many others a test adds.
    virtualisation.emptyDiskImages = [
      {
        size = 100 * 1024;
        driveConfig.deviceExtraOpts.serial = "volume1";
      }
    ];
    virtualisation.fileSystems."/volume1" = {
      device = "/dev/disk/by-id/virtio-volume1";
      fsType = "ext4";
      autoFormat = true;
    };
  };

  client = clientWith "11";
  secondClient = clientWith "12";
}
