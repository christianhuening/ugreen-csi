# What happens to a volume when its file on the NAS is missing, too short or unreadable, and when its creation is
# interrupted. The driver must never put a new file in the place of a lost one, and never format anything.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  driver = import ../vm/driver.nix { inherit self; };
in
{
  nodes = {
    nas.imports = [
      machines.nas
      agent.nas
      { boot.kernelModules = [ "dm_mod" ]; }
    ];
    client.imports = [
      machines.client
      driver.node
    ];
  };

  testScript = ''
    ${driver.functions}
    ${builtins.readFile ../vm/disk.py}
    from collections.abc import Callable

    VOLUMES = f"{DIRECTORY}/volumes"
    # Longer than any test here takes. Whoever starts it, stops it.
    SLOW_FORMAT = "printf '#!/bin/sh\\nexec sleep 1000\\n' > /run/broken/bin/mkfs.ext4"


    def use(volume: ClaimedVolume, pod: str, command: str) -> str:
        """Runs a pod with the volume, from the first call of Kubernetes to the last. `$DATA` is its directory."""
        attached = volume.attach()
        directory = volume.pod_directory(pod)
        volume.stage(attached)
        volume.publish(attached, directory)
        output = client.succeed(f"export DATA={directory}; {command}")
        leave(volume, directory)
        return output


    def leave(volume: ClaimedVolume, directory: str) -> None:
        volume.unpublish(directory)
        volume.unstage()
        volume.detach()


    def files_of(volume: ClaimedVolume) -> list[str]:
        return nas.succeed(f"ls {VOLUMES}/{volume.volume_id}").split()


    def refuse_to_attach(volume: ClaimedVolume, problem: str) -> None:
        """Kubernetes repeats the call, also after a restart of the agent. The answer has to stay the same."""
        for _ in range(3):
            message = expect_error("Internal", volume.attach)
            t.assertIn(data_file(volume.volume_id), message)
            t.assertIn(problem, message)
        t.assertEqual(exports(), [])


    set_up(NAS_ADDRESS)
    put_volume_on_mapper()
    set_up_agent()
    start_driver()
    nas.succeed("mkdir --parents /run/broken/bin")

    with subtest("a missing file is reported, and no call creates a new one"):
        volume = ClaimedVolume("missing", 32)
        file = data_file(volume.volume_id)
        use(volume, "first", "echo precious > $DATA/file")
        nas.succeed(f"mv {file} /volume1/away.img")
        for _ in range(2):
            refuse_to_attach(volume, "is missing")
            t.assertIn(file, expect_error("Internal", volume.grow_on_nas, 64))
            # Kubernetes repeats this call only if it has lost the answer. The volume exists, so that is no error.
            t.assertEqual(volume.create(32), volume.volume_id)
            t.assertEqual(volume_ids(), [volume.volume_id])
            t.assertEqual(files_of(volume), ["volume.json"])
            replace_agent("systemctl restart agent")
        nas.succeed(f"mv /volume1/away.img {file}")
        t.assertEqual(use(volume, "second", "cat $DATA/file"), "precious\n")

    with subtest("a file that is too short is refused and not made longer"):
        # As if somebody had restored an incomplete copy.
        nas.succeed(f"cp {file} /volume1/whole.img", f"truncate --size=20M {file}")
        for _ in range(2):
            refuse_to_attach(volume, "has 20971520 bytes instead of the recorded 33554432")
            t.assertIn("instead of the recorded", expect_error("Internal", volume.grow_on_nas, 64))
            t.assertEqual(nas.succeed(f"stat --format=%s {file}").strip(), "20971520")
            replace_agent("systemctl restart agent")
        nas.succeed(f"cat /volume1/whole.img > {file}")
        t.assertEqual(use(volume, "third", "cat $DATA/file"), "precious\n")

    with subtest("a disk that the NAS cannot read is not mounted, and above all not formatted"):
        checksum = nas.succeed(f"sha256sum < {file}")
        mebibyte, spot = find_spot(file)
        t.assertEqual(mebibyte, 0)  # Where ext4 has its superblock.
        change_disk(spot, "error")
        attached = volume.attach()
        directory = volume.pod_directory("fourth")
        for _ in range(3):
            t.assertIn("cannot read", expect_error("Unavailable", volume.stage, attached))
        client.fail(f"grep {volume.name} /proc/self/mountinfo")
        volume.unstage()
        volume.detach()
        heal_disk(spot)
        nas.succeed("echo 3 > /proc/sys/vm/drop_caches")
        t.assertEqual(nas.succeed(f"sha256sum < {file}"), checksum)
        t.assertEqual(use(volume, "fifth", "cat $DATA/file"), "precious\n")

    with subtest("a file that somebody deletes while a node uses it"):
        attached = volume.attach()
        directory = volume.pod_directory("sixth")
        volume.stage(attached)
        volume.publish(attached, directory)
        nas.succeed(f"rm {file}")
        # The kernel of the NAS still has the file open, so the pod notices nothing.
        client.succeed(f"echo more > {directory}/more; sync {directory}/more")
        leave(volume, directory)
        t.assertEqual(exports(), [])
        message = expect_error("FailedPrecondition", volume.attach)
        t.assertIn("the last writes may be lost", message)
        command = f"ugreen-csi agent accept-write-loss {volume.volume_id}"
        t.assertIn(command, message)
        t.assertIn("is missing", nas.fail(f"{command} 2>&1"))
        t.assertEqual(files_of(volume), ["volume.json", "write-back-failed"])

    with subtest("a volume without its file can be deleted"):
        volume.delete()
        t.assertEqual(volume_ids(), [])
        t.assertEqual(nas.succeed(f"ls --almost-all {VOLUMES}"), "")

    def interrupt_creation(name: str, interrupt: Callable[[], None]) -> None:
        """Interrupts a creation while the file system is made, and repeats it."""
        nas.succeed(f"{SLOW_FORMAT} && chmod +x /run/broken/bin/mkfs.ext4")
        expect_error("DeadlineExceeded", ClaimedVolume, name, 32, None, 5)
        [unfinished] = nas.succeed(f"ls --almost-all {VOLUMES}").split()
        t.assertTrue(unfinished.startswith(".creating-"), unfinished)
        t.assertEqual(volume_ids(), [])
        interrupt()
        t.assertEqual(nas.succeed(f"ls --almost-all {VOLUMES}"), "")
        t.assertEqual(volume_ids(), [])
        volume = ClaimedVolume(name, 32)
        t.assertEqual(f".creating-{volume.volume_id}", unfinished)
        t.assertEqual(use(volume, name, "ls $DATA && touch $DATA/file"), "lost+found\n")
        volume.delete()


    def kill_agent() -> None:
        replace_agent(f"kill -KILL {agent_process()}; pkill -KILL --full '[s]leep 1000'; rm -r /run/broken/bin/*")


    def crash() -> None:
        nas.succeed("sync")
        crash_nas()
        start_nas_after_crash()


    with subtest("a creation is repeated after the agent was killed"):
        interrupt_creation("killed", kill_agent)

    with subtest("a creation is repeated after the NAS has crashed"):
        interrupt_creation("crashed", crash)

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
