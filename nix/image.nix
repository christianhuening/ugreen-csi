# The container image. There is one definition for amd64 and arm64, and each is built on a machine of its own kind.
# In it are only the driver and the programs that it starts. There is no shell.
{
  lib,
  callPackage,
  dockerTools,
  e2fsprogs,
  kmod,
  linkFarm,
  nftables,
}:

let
  # Not the static binary, because the other programs bring the libraries anyway.
  driver = callPackage ./package.nix { };

  programs = linkFarm "ugreen-csi-programs" {
    "bin/e2fsck" = "${e2fsprogs}/bin/e2fsck";
    "bin/mkfs.ext4" = "${e2fsprogs}/bin/mkfs.ext4";
    "bin/modprobe" = "${kmod}/bin/modprobe";
    "bin/nft" = "${nftables}/bin/nft";
    "bin/resize2fs" = "${e2fsprogs}/bin/resize2fs";
    "bin/ugreen-csi" = lib.getExe driver;
  };
in
dockerTools.buildLayeredImage {
  name = "ghcr.io/christianhuening/ugreen-csi";
  tag = driver.version;
  contents = [ programs ];
  # For the agent's socket, over which `agent status` asks the running agent.
  extraCommands = "mkdir run";
  config = {
    Entrypoint = [ "/bin/ugreen-csi" ];
    Env = [ "PATH=/bin" ];
    Labels = {
      "org.opencontainers.image.title" = "ugreen-csi";
      "org.opencontainers.image.description" =
        "Block volumes from a UGREEN NAS for Kubernetes. Unofficial. Not affiliated with UGREEN.";
      "org.opencontainers.image.source" = driver.meta.homepage;
      "org.opencontainers.image.version" = driver.version;
      # The driver's own licence. The other programs come unchanged from nixpkgs and have their own.
      "org.opencontainers.image.licenses" = driver.meta.license.spdxId;
    };
  };
}
