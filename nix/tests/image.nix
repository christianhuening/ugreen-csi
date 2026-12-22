# The programs in the container image work in a container on a NAS, also without a shell beside them.
{ machines, self, ... }:

{
  nodes.nas =
    { config, pkgs, ... }:
    let
      # Real files in the usual place, as on Debian. A container cannot follow NixOS's links into the Nix store.
      modules = pkgs.makeModulesClosure {
        kernel = pkgs.aggregateModules [ config.boot.kernelPackages.kernel.modules ];
        firmware = pkgs.emptyDirectory;
        rootModules = [ "nvmet_tcp" ];
      };
      # NixOS compresses modules with xz. Ubuntu, for example, does it with zstd.
      modulesWithZstd =
        pkgs.runCommand "modules-with-zstd"
          {
            nativeBuildInputs = [
              pkgs.kmod
              pkgs.xz
              pkgs.zstd
            ];
          }
          ''
            cp --recursive --no-preserve=mode ${modules} $out
            find $out -name '*.ko.xz' | while read -r module; do
              xz --decompress "$module"
              zstd --quiet --rm "''${module%.xz}"
            done
            depmod --basedir $out ${config.boot.kernelPackages.kernel.modDirVersion}
          '';
    in
    {
      imports = [ machines.nas ];
      virtualisation = {
        docker.enable = true;
        diskSize = 4096;
        memorySize = 2048;
      };
      environment.etc = {
        "image.tar.gz".source = self.packages.x86_64-linux.image;
        "modules-xz".source = "${modules}/lib/modules";
        "modules-zstd".source = "${modulesWithZstd}/lib/modules";
      };
    };

  testScript = ''
    def in_container(program: str, arguments: str, options: str = "") -> str:
        """Runs a program of the image with the rights that deploy/compose/compose.yaml gives the agent."""
        return nas.succeed(
            f"docker run --rm --privileged --network host {options} --entrypoint {program} {image} {arguments} 2>&1"
        )


    nas.wait_for_unit("docker.service")
    image = nas.succeed("docker load --quiet --input /etc/image.tar.gz").split()[-1]

    with subtest("the driver starts, and there is no shell"):
        t.assertIn(image.split(":")[-1], nas.succeed(f"docker run --rm {image} --version"))
        nas.fail(f"docker run --rm --entrypoint sh {image} -c true")

    for compression, suffix in [("xz", ".ko.xz"), ("zstd", ".ko.zst")]:
        with subtest(f"modprobe loads modules that are compressed with {compression}"):
            directory = nas.succeed(f"realpath /etc/modules-{compression}").strip()
            t.assertIn(suffix, nas.succeed(f"cat {directory}/*/modules.dep"))
            nas.fail("test -e /sys/module/nvmet")
            in_container("modprobe", "nvmet_tcp", f"--volume {directory}:/lib/modules:ro")
            nas.succeed("test -d /sys/module/nvmet_tcp")
            nas.succeed("rmmod nvmet_tcp nvmet")

    with subtest("a file system is created, checked and grown"):
        nas.succeed("mkdir /volume1/test && truncate --size 100M /volume1/test/data.img")
        volume = "--volume /volume1/test:/volume1/test"
        in_container("mkfs.ext4", "-q -F -b 4096 /volume1/test/data.img", volume)
        nas.succeed("truncate --size 200M /volume1/test/data.img")
        in_container("e2fsck", "-f -p /volume1/test/data.img", volume)
        t.assertIn("51200 (4k) blocks", in_container("resize2fs", "/volume1/test/data.img", volume))

    with subtest("nft changes the firewall of the NAS, which outlives the container"):
        in_container("nft", "add table inet image_test")
        t.assertIn("table inet image_test", in_container("nft", "list tables"))
  '';
}
