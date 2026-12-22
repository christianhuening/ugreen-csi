# Is the stand-in's dead disk a fair picture of the real one? The same file system operations on a real NVMe/TCP disk
# whose subsystem was removed on the target, and on a device-mapper disk after "standin nas restart".
{ standin }:
{ pkgs, ... }:
{
  name = "recovery-chain-dead-disk";

  nodes.machine = {
    boot.kernelModules = [
      "dm_mod"
      "loop"
      "nvmet"
      "nvmet_tcp"
      "nvme_tcp"
    ];
    environment.systemPackages = [
      standin
      pkgs.nvme-cli
      pkgs.lvm2.bin
    ];
  };

  skipTypeCheck = true;
  testScript = builtins.readFile ./dead-disk.py;
}
