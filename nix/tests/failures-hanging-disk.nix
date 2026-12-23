# A disk of the NAS hangs under one volume while a node loses it. The volume must not go to another node before the last
# write is through, and everything else goes on as if nothing had happened.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  cluster = import ../vm/cluster.nix { inherit self; };
in
{
  nodes = {
    nas.imports = [
      machines.nas
      agent.nas
      {
        boot.kernelModules = [
          "dm_delay"
          "dm_mod"
        ];
      }
    ];
    client.imports = [
      machines.client
      agent.node
      cluster.node
    ];
    secondClient.imports = [
      machines.secondClient
      cluster.node
    ];
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    ${builtins.readFile ../vm/disk.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}


    set_up(NAS_ADDRESS)
    put_volume_on_mapper()
    set_up_cluster([client, secondClient])

    hanging_id = provision("hanging", 256)
    old, new = PodVolume(secondClient, hanging_id), PodVolume(client, hanging_id)
    steady = PodVolume(secondClient, provision("steady", 256))
    moving_id = provision("moving", 64)
    moving = [PodVolume(client, moving_id), PodVolume(secondClient, moving_id)]

    with subtest("a disk hangs while a node writes, and the detach does not succeed"):
        old.mount("old")
        steady.mount("steady")
        steady.write("steady", "count", "0")
        pressure = f"{old.pod('old')}/hanging/pressure"
        secondClient.succeed(f"mkdir $(dirname {pressure}) && fallocate --length 32M {pressure}")
        start_writing(old, "old", "hanging")
        wait_for_flushed_files(old, "hanging", 30)
        spot = find_spot_behind(secondClient, pressure, data_file(hanging_id))
        let_writes_hang(spot)
        secondClient.succeed("sleep 1")
        detaching = call_controller_in_background("ControllerUnpublishVolume", old.detach_request())
        nas.wait_until_succeeds("ugreen-csi agent volumes | grep 'NOT FENCED: detaching from secondclient'", timeout=SOON)
        attaching = call_controller_in_background("ControllerPublishVolume", new.attach_request())

    with subtest("meanwhile, another volume moves between the nodes, and a third one connects again"):
        started = time.monotonic()
        for number in range(6):
            volume = moving[number % 2]
            volume.mount("moving")
            if number > 0:
                t.assertEqual(volume.read("moving", "count"), str(number - 1))
            volume.write("moving", "count", str(number))
            volume.release("moving")
            # The kernel gives the connection up and makes a new one.
            [controller] = secondClient.succeed(
                f"grep --files-with-matches {steady.volume_id} /sys/class/nvme/*/subsysnqn"
            ).split()
            within_5_seconds(secondClient, f"echo 1 > $(dirname {controller})/reset_controller")
            t.assertEqual(within_5_seconds(secondClient, f"cat $(dirname {controller})/state").strip(), "live")
            steady.show("steady")
            steady.write("steady", "count", str(number))
        log.info(f"{time.monotonic() - started:.1f} seconds for six moves")
        t.assertTrue(detaching.is_running() and attaching.is_running())

    with subtest("the node that has lost the volume can clean up, although the volume is not fenced"):
        secondClient.wait_until_fails("systemctl is-active writer", timeout=RECONNECT)
        old.unpublish(old.pod("old"))
        old.unstage()
        old.expect_gone()

    with subtest("neither the detach nor an attach to another node succeeds while the disk hangs"):
        for call_in_background in [detaching, attaching]:
            t.assertIn("not fenced", expect_error("DeadlineExceeded", call_in_background.answer))
        t.assertEqual(published_nodes(hanging_id), [])
        t.assertEqual(published_nodes(steady.volume_id), [])
        t.assertEqual(exports(), sorted([old.context["subsystemNqn"], steady.context["subsystemNqn"]]))

    with subtest("when the disk answers again, the volume goes to the other node with everything that was flushed"):
        heal_disk(spot)
        # Kubernetes repeats both calls, in any order.
        new.attach()
        old.detach()
        t.assertEqual(new.generation(), int(old.context["generation"]) + 1)
        new.mount("new")
        check_flushed(new, "new", "hanging")
        new.write("new", "file", "from the new node")
        new.release("new")
        new.expect_gone()
        expect_fenced(hanging_id)
        nas.succeed(f"e2fsck -fn {data_file(hanging_id)}")

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
