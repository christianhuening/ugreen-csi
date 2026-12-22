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
  # The commit of the nixpkgs from which everything here comes.
  nixpkgsRevision,
  # Both are only for the labels and the tag, so changing them does not build the driver again. See scripts/build-image.
  revision ? null,
  versionSuffix ? "",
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

  licenses = callPackage ./licenses.nix { inherit driver nixpkgsRevision programs; };

  version = driver.version + versionSuffix;
in
dockerTools.buildLayeredImage {
  name = "ghcr.io/christianhuening/ugreen-csi";
  tag = version;
  contents = [ programs ];
  # run/ is for the agent's socket, over which `agent status` asks the running agent.
  # The licences are copied, because `docker cp` would copy only the links to them.
  extraCommands = ''
    mkdir --parents run share/licenses
    cp --recursive --no-preserve=mode ${licenses} share/licenses/ugreen-csi
  '';
  config = {
    Entrypoint = [ "/bin/ugreen-csi" ];
    Env = [ "PATH=/bin" ];
    Labels = {
      "org.opencontainers.image.title" = "ugreen-csi";
      "org.opencontainers.image.description" =
        "Block volumes from a UGREEN NAS for Kubernetes. Unofficial development version, not yet tested on a real NAS. Not affiliated with UGREEN.";
      "org.opencontainers.image.source" = driver.meta.homepage;
      "org.opencontainers.image.version" = version;
      # The driver's own licence. The other programs come unchanged from nixpkgs and have their own.
      "org.opencontainers.image.licenses" = driver.meta.license.spdxId;
    }
    // lib.optionalAttrs (revision != null) {
      "org.opencontainers.image.revision" = revision;
    };
  };
}
