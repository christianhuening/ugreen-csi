# The agent is killed, and calls are cancelled, at many different moments. Kubernetes repeats its calls, and that has to
# be enough: the volume is attached and mounted exactly once, and no flushed write is lost.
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
  };

  testScript = ''
    CSI_INTERFACE = "${../../proto}"
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}
    ${builtins.readFile ../vm/disk.py}
    ${builtins.readFile ../vm/csi_client.py}
    ${builtins.readFile ../vm/cluster.py}
    from collections import Counter

    KILL_AGENT = "systemctl kill --signal=KILL agent"
    # The steps of every call to the node, as in src/node/step.rs.
    STEPS = {
        "stage": ["connect", "find-disk", "tune", "check", "record", "mount", "grow", "answer"],
        "publish": ["show-in-pod", "answer"],
        "unpublish": ["write-back", "unpublish"],
        "unstage": ["write-back", "unmount", "ask-for-use", "delete-connection", "forget"],
    }


    # How often each call was really interrupted: the agent has not answered it any more, or it was still at work when it
    # was repeated.
    met_at_work: Counter[str] = Counter()


    def expect_met_at_work(at_least: int, *names: str) -> None:
        """Otherwise the test has shown nothing, because the calls were over too early."""
        log.info(f"met at work: {met_at_work}")
        for name in names:
            t.assertGreaterEqual(met_at_work[name], at_least, name)


    def duration(call: Callable[[], object]) -> float:
        """In seconds."""
        start = time.monotonic()
        call()
        return time.monotonic() - start


    def kill_agent_during(method: str, request: dict, seconds: float) -> None:
        """Kills the agent this long after the call has begun."""
        call_in_background = call_controller_in_background(method, request)
        replace_agent(f"sleep {seconds:.2f}; {KILL_AGENT}")
        try:
            call_in_background.answer()
        except CsiError as error:
            t.assertEqual(error.code, "Unavailable", error.message)
            met_at_work[method] += 1


    def repeat(call: Callable[[], object], expected_codes: set[str]) -> None:
        """Calls again and again until it succeeds, like Kubernetes."""
        deadline = time.monotonic() + 60
        while True:
            try:
                call()
                return
            except CsiError as error:
                t.assertIn(error.code, expected_codes, error.message)
                t.assertLess(time.monotonic(), deadline, error.message)


    def cancel_and_repeat(name: str, call: Callable[..., object], seconds: float) -> None:
        """Gives a call up after this time, and then repeats it until it succeeds."""
        try:
            call(seconds=seconds)
        except CsiError as error:
            # Either side can notice first that the time is up. Kubernetes repeats the call after both codes.
            t.assertIn(error.code, ["DeadlineExceeded", "Canceled"], error.message)
        try:
            call()
        except CsiError as error:
            t.assertEqual(error.code, "Aborted", error.message)
            met_at_work[name] += 1
            repeat(call, {"Aborted"})


    def cancel_before(step: str, call: Callable[..., object]) -> None:
        """Gives a call up that has come to exactly this step, and then repeats it until it succeeds."""
        start_waiting_plugin(client, step)
        try:
            call(seconds=0.5)
            raise Exception(f"the call has not waited before the step {step}")
        except CsiError as error:
            t.assertIn(error.code, ["DeadlineExceeded", "Canceled"], error.message)
        wait_until_step(client, step)
        t.assertIn("still running", expect_error("Aborted", call))
        let_plugin_go_on(client)
        repeat(call, {"Aborted"})


    def leave_node() -> None:
        # Also after a detach, when the node first tries to connect again.
        repeat_while_down(lambda: volume.unpublish(volume.pod("pod")))
        repeat_while_down(volume.unstage)
        volume.expect_gone()


    def expect_mounted_once() -> None:
        t.assertEqual(volume.connections(), [volume.context["subsystemNqn"]])
        t.assertEqual(exports(), [volume.context["subsystemNqn"]])
        t.assertEqual([volume.layers(path) for path in [volume.staging, volume.pod("pod")]], [1, 1])


    set_up(NAS_ADDRESS)
    put_volume_on_mapper()
    set_up_cluster([client])
    volume = PodVolume(client, provision("data", 256))
    written = ""
    calls: dict[str, Callable[..., object]] = {
        "stage": lambda seconds=120: volume.stage(volume.context, seconds),
        "publish": lambda seconds=120: volume.publish(volume.context, volume.pod("pod"), seconds),
        "unpublish": lambda seconds=120: volume.unpublish(volume.pod("pod"), seconds),
        "unstage": volume.unstage,
    }

    with subtest("a pod writes without an interruption while the agent is killed several times"):
        volume.mount("pod")
        old = volume.context
        client.succeed("dmesg --clear")
        start_writing(volume, "pod", "agent-killed")
        for number in range(1, 5):
            wait_for_flushed_files(volume, "agent-killed", 20 * number)
            replace_agent(KILL_AGENT)
        volume.show("pod")
        t.assertEqual(volume.attach(), old)
        expect_mounted_once()
        client.succeed("systemctl is-active writer", "systemctl stop writer")
        # A lost connection, a repeated command or a failed one would show up here.
        t.assertEqual(client.succeed("dmesg | grep nvme || true"), "")
        check_flushed(volume, "pod", "agent-killed")
        volume.release("pod")
        volume.expect_gone()

    # Otherwise most calls would be over before anybody can interrupt them.
    FLUSH = 100
    delay_flushes(FLUSH)
    attach_seconds, detach_seconds = duration(volume.attach), duration(volume.detach)
    log.info(f"an attach takes {attach_seconds:.2f} seconds and a detach {detach_seconds:.2f}")

    with subtest("the agent is killed during an attach or a detach"):
        for number in range(8):
            kill_agent_during("ControllerPublishVolume", volume.attach_request(), attach_seconds * number / 8)
            # The controller may need a moment to find the new agent.
            repeat(volume.attach, {"Unavailable", "Aborted"})
            volume.mount("pod")
            expect_mounted_once()
            written = f"killed {number}"
            volume.write("pod", "number", written)
            # In every other round, the node loses the volume while it still uses it.
            is_released_first = number % 2 == 0
            if is_released_first:
                leave_node()
            kill_agent_during("ControllerUnpublishVolume", volume.detach_request(), detach_seconds * number / 8)
            repeat(volume.detach, {"Unavailable", "Aborted"})
            t.assertEqual(exports(), [])
            if not is_released_first:
                leave_node()
        expect_met_at_work(3, "ControllerPublishVolume", "ControllerUnpublishVolume")

    with subtest("every call to the node is cancelled before each of its steps and then repeated"):
        delay_flushes(0)
        for cancelled, step in [(name, step) for name, steps in STEPS.items() for step in steps]:
            volume.attach()
            for name, call_node in calls.items():
                if name == cancelled:
                    cancel_before(step, call_node)
                else:
                    call_node()
                if name == "publish":
                    expect_mounted_once()
                    t.assertEqual(volume.read("pod", "number"), written)
                    written = f"cancelled before {step}"
                    volume.write("pod", "number", written)
            volume.expect_gone()
            volume.detach()
        start_plugin(client)

    with subtest("calls to the controller are cancelled at different moments and then repeated"):
        delay_flushes(FLUSH)
        for number in range(1, 17):
            cancel_and_repeat("attach", volume.attach, attach_seconds * number / 16)
            t.assertEqual(exports(), [volume.context["subsystemNqn"]])
            cancel_and_repeat("detach", volume.detach, detach_seconds * number / 16)
            t.assertEqual(exports(), [])
        expect_met_at_work(5, "attach", "detach")
        volume.mount("pod")
        t.assertEqual(volume.read("pod", "number"), written)
        volume.release("pod")
        nas.succeed(f"e2fsck -fn {data_file(volume.volume_id)}")

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
