# Volumes of all sizes, how they grow while a pod uses them, and what becomes of them when the space runs out or the
# NAS crashes in the middle.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  driver = import ../vm/driver.nix { inherit self; };
in
{
  nodes = {
    nas =
      { lib, pkgs, ... }:
      {
        imports = [
          machines.nas
          agent.nas
        ];
        environment.systemPackages = [ pkgs.strace ];
        # Room for a volume of 200 GiB beside the space that has to stay free. The image takes only the space in use.
        virtualisation.emptyDiskImages = [
          {
            size = 300 * 1024;
            driveConfig.deviceExtraOpts.serial = "large";
          }
        ];
        virtualisation.fileSystems."/volume1".device = lib.mkForce "/dev/disk/by-id/virtio-large";
      };
    client.imports = [
      machines.client
      driver.node
    ];
  };

  testScript = ''
    ${driver.functions}
    from concurrent.futures import Future, ThreadPoolExecutor

    GIBIBYTE = 1024 * MEBIBYTE
    # Notes the checksum of a new file only after fsync has returned for the file and its directory.
    FILE_WRITER = """
    set -e
    while true; do
      number=$(($(wc --lines < /tmp/flushed) + 1))
      head --bytes=20000 /dev/urandom > $1/$number
      sync $1/$number $1
      (cd $1 && sha256sum $number) >> /tmp/flushed
    done
    """
    # For a call that has to wait while the test does something on the NAS. Until its end, the test must not use `client`.
    background = ThreadPoolExecutor()


    def mebibytes_of(volume: ClaimedVolume) -> float:
        """The size of the volume that the agent reports."""
        entries = call_controller("ListVolumes", {})["entries"]
        [size] = [
            entry["volume"]["capacityBytes"] for entry in entries if entry["volume"]["volumeId"] == volume.volume_id
        ]
        return int(size) / MEBIBYTE


    def allocated_mebibytes(volume: ClaimedVolume) -> int:
        blocks = nas.succeed(f"stat --format=%b {data_file(volume.volume_id)}")
        return int(blocks) * 512 // MEBIBYTE


    def file_system_mebibytes(directory: str) -> float:
        """All blocks of the mounted file system, also those that ext4 needs for itself."""
        blocks, block_size = client.succeed(
            f"dumpe2fs -h $(df --output=source {directory} | tail --lines=1)"
            " | sed --quiet --regexp-extended 's/^Block (count|size): +//p'"
        ).split()
        return int(blocks) * int(block_size) / MEBIBYTE


    def start_pod(volume: ClaimedVolume, pod: str) -> str:
        """Everything until the pod has its volume. Returns its directory."""
        attached = volume.attach()
        directory = volume.pod_directory(pod)
        volume.stage(attached)
        volume.publish(attached, directory)
        return directory


    def end_pod(volume: ClaimedVolume, directory: str) -> None:
        """Everything until the volume is detached, and a check of the whole volume."""
        volume.unpublish(directory)
        volume.unstage()
        volume.detach()
        nas.succeed(f"e2fsck -fn {data_file(volume.volume_id)}")
        # Only now does the node read the files from the NAS. Before, it had them in its own memory.
        volume.stage(volume.attach())
        check_files(volume.staging)
        volume.unstage()
        volume.detach()


    def check_files(directory: str) -> None:
        client.succeed(f"cd {directory} && sha256sum --check --quiet /tmp/flushed")


    def grow(volume: ClaimedVolume, directory: str, mebibytes: int) -> None:
        """Both calls of Kubernetes. A repeated one changes nothing."""
        size = mebibytes * MEBIBYTE
        for _ in range(2):
            answer = volume.grow_on_nas(mebibytes)
            t.assertEqual(answer, {"capacityBytes": str(size), "nodeExpansionRequired": True})
            t.assertEqual(volume.expand(directory, size), size)
        t.assertEqual(mebibytes_of(volume), mebibytes)
        t.assertGreaterEqual(allocated_mebibytes(volume), mebibytes)


    def start_file_writer(directory: str) -> None:
        client.succeed(
            f"cat > /tmp/file-writer << 'END'\n{FILE_WRITER}\nEND",
            ": > /tmp/flushed",
            f'systemd-run --unit=file-writer --collect --setenv=PATH="$PATH" bash /tmp/file-writer {directory}',
        )
        wait_for_more_files()


    def wait_for_more_files() -> None:
        flushed = int(client.succeed("wc --lines < /tmp/flushed"))
        client.wait_until_succeeds(f"[ $(wc --lines < /tmp/flushed) -gt {flushed + 20} ]", timeout=SOON)


    def hold_up_agent(volume: ClaimedVolume, when: str) -> None:
        """From now on the agent waits before or after a system call for the volume's file. `when` is written as for
        the option --inject of strace."""
        system_call = when.split(":")[0]
        nas.succeed(
            f"systemd-run --unit=strace --collect $(which strace) --follow-forks --attach={agent_process()}"
            f" --trace-path={data_file(volume.volume_id)} --output=/tmp/trace"
            f" --trace={system_call} --inject={when}"
        )
        nas.wait_until_fails(
            f"grep --no-filename TracerPid /proc/{agent_process()}/task/*/status | grep --word-regexp 0", timeout=SOON
        )


    def growing_to(volume: ClaimedVolume) -> int | None:
        """The size, in MiB, to which the volume grows according to the agent's record."""
        record = json.loads(nas.succeed(f"cat {DIRECTORY}/volumes/{volume.volume_id}/volume.json"))
        size = record["growing_to"]
        return size and size // MEBIBYTE


    def grow_in_background(volume: ClaimedVolume, mebibytes: int) -> Future[str]:
        """Starts a growth that is going to fail, and waits until the agent has stored its plan. The result is the code
        of the error."""

        def call() -> str:
            try:
                volume.grow_on_nas(mebibytes)
            except CsiError as error:
                print(f"the growth has failed: {error}")
                return error.code
            return "Ok"

        code = background.submit(call)
        retry(lambda _is_last_try: growing_to(volume) == mebibytes, timeout=SOON)
        return code


    set_up_driver()

    with subtest("a volume grows while a pod writes"):
        volume = ClaimedVolume("busy", 200)
        directory = start_pod(volume, "busy")
        start_file_writer(directory)
        for mebibytes in [300, 1024]:
            grow(volume, directory, mebibytes)
            t.assertEqual(file_system_mebibytes(directory), mebibytes)
            wait_for_more_files()

    with subtest("when the space runs out halfway, the volume stays usable at its old size"):
        hold_up_agent(volume, "fallocate:delay_enter=10s")
        code = grow_in_background(volume, 200 * 1024)
        # The agent has seen enough free space, and now somebody else takes most of it.
        nas.succeed(f"fallocate --length={250 * GIBIBYTE} /volume1/of-somebody-else")
        t.assertEqual(code.result(), "OutOfRange")
        trace = nas.succeed("cat /tmp/trace")
        print(trace)
        t.assertIn("ENOSPC", trace)
        nas.succeed("systemctl stop strace")
        t.assertEqual(mebibytes_of(volume), 1024)
        t.assertLess(allocated_mebibytes(volume), 1030)
        # Now the agent sees it before it begins.
        expect_error("OutOfRange", volume.grow_on_nas, 200 * 1024)
        wait_for_more_files()
        t.assertEqual(volume.expand(directory, 1024 * MEBIBYTE), 1024 * MEBIBYTE)
        nas.succeed("rm /volume1/of-somebody-else")
        grow(volume, directory, 2048)
        wait_for_more_files()

    with subtest("everything that the pod has flushed is on the NAS"):
        client.succeed("systemctl stop file-writer")
        end_pod(volume, directory)
        volume.delete()


    def crash_during_growth(name: str, held_up: str, reserved: int, size: int) -> None:
        """Lets the NAS crash while a volume grows from 200 to 400 MiB under a pod that writes. `reserved` and `size` say
        how far the volume's file has come by then, in MiB."""
        volume = ClaimedVolume(name, 200)
        directory = start_pod(volume, name)
        start_file_writer(directory)
        hold_up_agent(volume, held_up)
        code = grow_in_background(volume, 400)
        file = data_file(volume.volume_id)
        nas.wait_until_succeeds(f"[ $(stat --format=%s {file}) = {size * MEBIBYTE} ]", timeout=SOON)
        retry(lambda _is_last_try: allocated_mebibytes(volume) == reserved, timeout=SOON)
        nas.succeed(f"sync {file} {DIRECTORY}/volumes/{volume.volume_id}")
        crash_nas()
        t.assertEqual(code.result(), "Unavailable")
        start_nas_after_crash()
        t.assertEqual(growing_to(volume), 400)
        t.assertEqual(allocated_mebibytes(volume), reserved)
        # Kubernetes sees that the volume is detached, attaches it again, and repeats the call for the pod.
        volume.publish(volume.attach(), directory)
        t.assertEqual(mebibytes_of(volume), size)
        # Whatever was reserved behind the end of the file is free again.
        t.assertEqual(allocated_mebibytes(volume), size)
        client.wait_until_fails("systemctl is-active file-writer", timeout=SOON)
        check_files(directory)
        grow(volume, directory, 400)
        t.assertEqual(file_system_mebibytes(directory), 400)
        end_pod(volume, directory)
        volume.delete()


    with subtest("the NAS crashes before a growth has reserved its space"):
        crash_during_growth("crash-before", "fallocate:delay_enter=60s", reserved=200, size=200)

    with subtest("the NAS crashes when a growth has reserved its space, but the file has its old size"):
        crash_during_growth("crash-between", "fallocate:delay_exit=60s", reserved=400, size=200)

    with subtest("the NAS crashes before a growth is recorded"):
        crash_during_growth("crash-after", "ftruncate:delay_exit=60s", reserved=400, size=400)

    for mebibytes, larger in [
        (16, 17),  # The smallest volume, and the smallest step.
        (100, 129),  # ext4 leaves out the last MiB, because it is too small for another group of blocks.
        (200 * 1024, 201 * 1024),
        (16, 100 * 1024),  # More than ext4 has prepared for, so it has to change its layout.
    ]:
        with subtest(f"a volume of {mebibytes} MiB works and grows to {larger} MiB"):
            volume = ClaimedVolume(f"from-{mebibytes}-to-{larger}", mebibytes)
            directory = start_pod(volume, volume.name)
            t.assertEqual(file_system_mebibytes(directory), mebibytes)
            client.succeed(
                f"cd {directory} && head --bytes=5M /dev/urandom > file && sync file && sha256sum file > /tmp/flushed"
            )
            grow(volume, directory, larger)
            t.assertGreaterEqual(file_system_mebibytes(directory), larger - 1)
            end_pod(volume, directory)
            volume.delete()

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
