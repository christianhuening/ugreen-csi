# The node plugin is killed at each step of the repair, while programs in two pods use the volume. The next call has to
# complete the work, and the pods' directories must show the volume all the time.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  cluster = import ../vm/cluster.nix { inherit self; };
  normalProgram = "${self.packages.x86_64-linux.default}/bin/ugreen-csi";
in
{
  nodes = {
    nas.imports = [
      machines.nas
      agent.nas
    ];
    client.imports = [
      machines.client
      agent.node
      cluster.node
    ];
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}

    # All steps of the repair, in their order, as in src/node/step.rs.
    STEPS = [
        "delete-old-connection",
        "connect",
        "find-disk",
        "tune",
        "check",
        "record",
        "mount",
        "grow",
        "apply-group",
        "show-in-pod",
        "answer",
    ]
    GROUP = 2000
    LARGER = 96 * MEBIBYTE


    def make_new_attachment() -> None:
        """Gives the volume a new generation, while the node still has the old connection and tries to restore it."""
        # The repair has to set the group again. It looks only at the root directory to see whether that is needed.
        root = volume.pod("one")
        client.succeed(f"chgrp 0 {root}/number {root} && sync {root}/number {root}")
        # The next attempt would find out that the old export is gone, and the kernel would drop the connection.
        client.succeed("echo 600 | tee /sys/class/nvme/nvme*/reconnect_delay")
        within_5_seconds(nas, f"ugreen-csi agent detach {volume.volume_id}")
        client.wait_until_succeeds("grep connecting /sys/class/nvme/nvme*/state", timeout=SOON)
        volume.attach()


    def expect_repaired(number: int) -> None:
        nqn = volume.context["subsystemNqn"]
        t.assertEqual(volume.connections(), [nqn])
        for name in ["one", "two"]:
            t.assertTrue(volume.is_alive(name))
            t.assertEqual(volume.read(name, "number"), str(number))
            for path in [f"{volume.pod(name)}/number", volume.pod(name)]:
                t.assertEqual(client.succeed(f"stat --format %g {path}").strip(), str(GROUP))
        # The new disk starts with the kernel's defaults. The kernel keeps the time limit where the requests are sent,
        # which is not the disk that is mounted.
        [controller] = client.succeed(f"cd /sys/class/nvme && grep --files-with-matches {nqn} */subsysnqn").split("/")[:1]
        settings = client.succeed(
            f"cat /sys/class/nvme/{controller}/nvme*c*n*/queue/io_timeout",
            f"cat /sys/block/$(basename $(findmnt --noheadings --output SOURCE {volume.pod('one')} | tail --lines 1))"
            "/queue/discard_max_bytes",
        )
        t.assertEqual(settings.split(), ["600000", "0"])


    def layers_in_pods() -> dict[str, int]:
        return {name: volume.layers(volume.pod(name)) for name in ["one", "two"]}


    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 64))
    volume.capability["mount"]["volume_mount_group"] = str(GROUP)

    with subtest("two pods use the volume"):
        volume.mount("one", "two")
        start_watching(volume, "one", "two")
        volume.write("one", "number", "0")

    for number, step in enumerate(STEPS):
        with subtest(f"the plugin is killed right before the step {step}, and the next call completes the repair"):
            if step == "grow":
                request = {"volume_id": volume.volume_id, "capacity_range": {"required_bytes": LARGER}}
                t.assertTrue(call_controller("ControllerExpandVolume", request)["nodeExpansionRequired"])
            make_new_attachment()
            layers = layers_in_pods()
            start_plugin(client, UGREEN_CSI_TEST_STOP_AT=step)
            expect_error("Unavailable", volume.show, "one")
            client.wait_until_succeeds("systemctl show --property ExecMainStatus node-plugin | grep =42", timeout=SOON)
            if step == "answer":
                # Only then, the pod of this call has already got its new mount.
                layers["one"] += 1
            t.assertEqual(layers_in_pods(), layers)
            start_plugin(client)
            volume.show("one")
            volume.show("two")
            expect_repaired(number)
            if step == "grow":
                # Kubernetes makes this call until it has succeeded, because it has asked for the new size.
                t.assertEqual(volume.expand(volume.pod("one"), LARGER), LARGER)
                t.assertGreater(volume.bytes_used_and_total(volume.pod("one"))[1], 80 * MEBIBYTE)
            volume.write("two", "number", str(number + 1))

    with subtest("a normal build ignores the variable"):
        make_new_attachment()
        start_plugin(client, PROGRAM="${normalProgram}", UGREEN_CSI_TEST_STOP_AT="connect")
        process = client.succeed("systemctl show --property MainPID --value node-plugin").strip()
        client.succeed(f"tr '\\0' '\\n' < /proc/{process}/environ | grep UGREEN_CSI_TEST_STOP_AT=connect")
        volume.show("one")
        volume.show("two")
        expect_repaired(len(STEPS))
        # The other build would end at once if the step does not exist.
        make_new_attachment()
        start_plugin(client, PROGRAM="${normalProgram}", UGREEN_CSI_TEST_STOP_AT="nonsense")
        volume.show("one")
        volume.show("two")
        expect_repaired(len(STEPS))

    with subtest("the pods have seen the volume all the time"):
        stop_watching(volume, "one", "two")

    with subtest("nothing is left when the volume leaves the node"):
        volume.release("one", "two")
        volume.expect_gone()

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
