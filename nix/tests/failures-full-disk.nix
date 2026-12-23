# Other data has taken every block of the NAS volume. The volumes that exist must stay usable, and the owner must be able
# to delete one of them to get out of this.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  driver = import ../vm/driver.nix { inherit self; };
in
{
  nodes = {
    nas =
      { lib, pkgs, ... }:
      let
        # A program with the unit tests. It has the tests that need a file system which they may fill up.
        unitTests = (pkgs.callPackage ../package.nix { }).overrideAttrs {
          pname = "ugreen-csi-unit-tests";
          src = lib.fileset.toSource {
            root = ../..;
            fileset = lib.fileset.unions [
              ../../Cargo.lock
              ../../Cargo.toml
              ../../build.rs
              ../../proto
              ../../src
              ../../tests
            ];
          };
          buildPhase = "cargo test --offline --locked --lib --no-run";
          installPhase = ''
            mkdir --parents $out/bin
            find target -path '*/deps/ugreen_csi-*' -type f -executable -exec cp {} $out/bin/ugreen-csi-unit-tests \;
          '';
        };
      in
      {
        imports = [
          machines.nas
          agent.nas
        ];
        environment.systemPackages = [ unitTests ];
        virtualisation.emptyDiskImages = [
          {
            size = 100;
            driveConfig.deviceExtraOpts.serial = "small";
          }
        ];
      };
    client.imports = [
      machines.client
      driver.node
    ];
  };

  testScript = ''
    ${driver.functions}

    # Takes every free block, also those that ext4 keeps for root. First most of them at once, then one by one. ext4
    # frees some blocks only a moment after the call that did not need them any more. And the last block is of no use to
    # a large file when that would also need one for the list of its blocks.
    FILL_DISK = """
    mkdir --parents /volume1/other-data
    cd /volume1/other-data
    free=$(($(stat --file-system --format='%f * %S' .) - (64 << 20)))
    if [ $free -gt 0 ]; then fallocate --length=$free first; fi
    number=0
    while echo x > small-$number && sync small-$number; do
      cat /dev/zero >> large || true
      sync large
      number=$(ls | wc --lines)
    done 2> /dev/null
    """


    def fill_disk() -> None:
        nas.succeed(f"({FILL_DISK})")


    def make_room() -> None:
        nas.succeed("rm --recursive /volume1/other-data")


    def spare_is_complete() -> bool:
        return int(nas.succeed(f"stat --format=%b {DIRECTORY}/spare")) * 512 >= MEBIBYTE


    set_up_driver()

    with subtest("a really full ext4 passes the unit test for it"):
        nas.succeed(
            "mkfs.ext4 -q /dev/disk/by-id/virtio-small && mkdir /small && mount /dev/disk/by-id/virtio-small /small"
        )
        output = nas.succeed("UGREEN_CSI_TEST_SMALL_FILE_SYSTEM=/small ugreen-csi-unit-tests --ignored full_file_system")
        t.assertIn("1 passed", output)

    with subtest("a volume is attached, used and detached on a full disk"):
        volume = ClaimedVolume("in-use", 200)
        directory = volume.pod_directory("pod")
        fill_disk()
        for number in range(10):
            attached = volume.attach()
            volume.stage(attached)
            volume.publish(attached, directory)
            # The space of the volume is reserved, so the pod does not notice that the disk is full.
            client.succeed(f"dd if=/dev/urandom of={directory}/{number} bs=1M count=10 conv=fsync")
            if number == 5:
                replace_agent("systemctl restart agent")
            volume.unpublish(directory)
            volume.unstage()
            volume.detach()
            t.assertTrue(spare_is_complete())
            # Other data takes whatever is left.
            fill_disk()
        expect_error("OutOfRange", volume.grow_on_nas, 300)
        expect_error("ResourceExhausted", ClaimedVolume, "one-more", 16)
        make_room()

    with subtest("on a full disk one of 90 to 100 volumes can be deleted"):
        volume.delete()
        volumes = [ClaimedVolume(f"first-{number}", 16) for number in range(89)]
        directory_sizes = set()
        for count in range(90, 101):
            while len(volumes) < count:
                volumes.append(ClaimedVolume(f"number-{count}-{len(volumes)}", 16))
            # As if the owner had moved the volumes here from another disk. Then the names in the directory leave no gaps,
            # and with 92 volumes the first block of the directory is full.
            nas.succeed(
                "systemctl stop agent",
                f"cd {DIRECTORY} && mkdir --mode=700 moved && mv volumes/* moved && rmdir volumes && mv moved volumes",
                "systemctl start agent",
            )
            wait_until_ready()
            directory_sizes.add(int(nas.succeed(f"stat --format=%s {DIRECTORY}/volumes")))
            fill_disk()
            volumes.pop(count // 2).delete()
            t.assertEqual(sorted(volume_ids()), sorted(volume.volume_id for volume in volumes))
            t.assertEqual(len(nas.succeed(f"ls --almost-all {DIRECTORY}/volumes").split()), count - 1)
            t.assertTrue(spare_is_complete())
            make_room()
        # One block, and more than one.
        t.assertEqual(directory_sizes, {4096, 12288})

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
