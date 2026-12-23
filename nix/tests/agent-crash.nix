# The NAS crashes while a node writes. Afterwards the agent must not export anything by itself, and everything that the
# node has flushed must be there.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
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
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}

    # Notes the checksum of a new file only after fsync has returned for the file and its directory.
    FILE_WRITER = """
    set -e
    number=0
    while true; do
      number=$((number + 1))
      head --bytes=20000 /dev/urandom > /data/$number
      sync /data/$number /data
      sha256sum /data/$number >> /tmp/flushed
    done
    """


    set_up(NAS_ADDRESS)
    set_up_agent()

    with subtest("a second agent and init stay away from a directory in which an agent works"):
        process = agent_process()
        status, output = nas.execute(f"ugreen-csi agent run --directory {DIRECTORY} 2>&1")
        t.assertEqual(status, 4, output)
        t.assertIn(f"is working in {DIRECTORY}", output)
        nas.succeed(f"mv {DIRECTORY}/marker.json {DIRECTORY}/marker.away")
        t.assertIn(f"is working in {DIRECTORY}", nas.fail(f"{INIT} 2>&1"))
        nas.succeed(f"mv {DIRECTORY}/marker.away {DIRECTORY}/marker.json")
        t.assertEqual(agent_process(), process)
        call("GetInfo")

    with subtest("the NAS crashes while a node writes"):
        abandoned = create_volume("abandoned", 16)
        Attachment(abandoned, client)
        volume = create_volume("data", 1024)
        before_crash = Attachment(volume, client)
        disk = before_crash.connect()
        client.succeed(
            f"mkdir /data && mount /dev/{disk} /data",
            f"cat > /tmp/writer << 'END'\n{FILE_WRITER}\nEND",
            'systemd-run --unit=writer --setenv=PATH="$PATH" bash /tmp/writer',
        )
        client.wait_until_succeeds("[ $(wc --lines < /tmp/flushed) -ge 100 ]", timeout=SOON)
        # As if the NAS volume were not mounted after the restart.
        nas.succeed(f"mv {DIRECTORY}/marker.json {DIRECTORY}/marker.away", f"sync {DIRECTORY}")
        # Nobody can read afterwards what the kernel has reported.
        t.assertEqual(kernel_problems(), "")
        nas.crash()
        nas.start()
        nas.wait_for_unit("multi-user.target")
        nas.succeed("dmesg --clear")

    with subtest("without the marker nothing is exported and the ports are closed"):
        nas.wait_until_succeeds(
            "journalctl --boot --unit=agent | grep --fixed-strings 'status=3'", timeout=NEXT_CHECK
        )
        t.assertIn(f"{DIRECTORY}/marker.json", agent_log())
        t.assertEqual(exports(), [])
        nas.fail("nft list table inet ugreen_csi_agent")
        for port in [4420, 7420]:
            t.assertFalse(is_open(client, port))

    with subtest("after the crash the volume is detached, and the node cannot come back by itself"):
        nas.succeed(f"mv {DIRECTORY}/marker.away {DIRECTORY}/marker.json")
        wait_until_ready()
        for interrupted in [volume, abandoned]:
            listed = listed_volume(interrupted)
            t.assertEqual(listed["state"], "VOLUME_STATE_DETACHED")
            t.assertEqual(listed["attachedNode"], "")
            t.assertEqual(listed["interruptedNode"], "client")
        t.assertEqual(exports(), [])
        # The node tries it every 5 seconds.
        nas.wait_until_succeeds(
            f"dmesg | grep 'connect request for invalid subsystem {before_crash.nqn}'", timeout=SOON
        )
        t.assertEqual(exports(), [])

    with subtest("everything that the node has flushed is there"):
        client.execute(f"nvme disconnect --nqn={before_crash.nqn}")
        client.wait_until_fails("systemctl is-active writer", timeout=SOON)
        client.succeed("umount /data")
        after_crash = Attachment(volume, client)
        t.assertEqual(after_crash.answer["generation"], "2")
        client.succeed(f"mount /dev/{after_crash.connect()} /data")
        log.info(client.succeed("wc --lines /tmp/flushed"))
        client.succeed("sha256sum --check --quiet /tmp/flushed")
        t.assertEqual(listed_volume(volume)["state"], "VOLUME_STATE_ATTACHED")

    with subtest("an interrupted volume can only be deleted after the owner has detached it"):
        delete = f"ugreen-csi agent delete {abandoned} --confirm {abandoned}"
        t.assertIn("has to be detached first", nas.fail(f"{delete} 2>&1"))
        nas.succeed(f"ugreen-csi agent detach {abandoned}", delete)
        nas.fail(f"test -e {DIRECTORY}/volumes/{abandoned}")

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
