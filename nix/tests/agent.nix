# The running agent: `agent init`, the controller's calls, the owner's commands, and nodes that notice nothing when
# the agent ends or is killed.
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
    inherit (machines) secondClient;
  };

  testScript = ''
    ${builtins.readFile ../vm/exports.py}
    ${builtins.readFile ../vm/agent.py}


    def owner(command: str) -> str:
        """Runs one of the owner's commands on the NAS."""
        return within_5_seconds(nas, f"ugreen-csi agent {command}")


    def change_setting(name: str, value: str) -> None:
        nas.succeed(f"sed --in-place 's|^{name} = .*|{name} = {value}|' {DIRECTORY}/agent.toml")


    def firewall_table() -> str:
        return nas.succeed("nft list table inet ugreen_csi_agent")


    def client_connections() -> list[str]:
        """The client's ends of its connections to the storage port."""
        connections = client.succeed(
            "ss --no-header --tcp --numeric state established dport = :4420"
        ).splitlines()
        return sorted(connection.split()[2] for connection in connections)


    set_up(NAS_ADDRESS)

    with subtest("init changes nothing in a directory of somebody else"):
        nas.succeed(f"mkdir --mode=700 {DIRECTORY}", f"chown 1000 {DIRECTORY}")
        t.assertIn(f"chown 0 {DIRECTORY}\n", nas.fail(f"{INIT} 2>&1"))
        nas.succeed(
            f"chown 0 {DIRECTORY}",
            f"mkdir --mode=700 {DIRECTORY}/tls",
            f"echo foreign > {DIRECTORY}/tls/ca.key",
        )
        t.assertIn("in use for something else", nas.fail(f"{INIT} 2>&1"))
        t.assertEqual(nas.succeed(f"cd {DIRECTORY} && find . -type f | xargs cat"), "foreign\n")
        nas.succeed(f"rm -r {DIRECTORY}")

    with subtest("init prepares the directory, and the agent that has waited for it starts"):
        nas.fail(f"test -e {DIRECTORY}")
        t.assertFalse(is_open(client, 7420))
        nas.succeed(INIT)
        nas.fail(f"find {DIRECTORY} -perm /077 | grep .")
        for name in ["ca", "agent", "controller"]:
            ten_years = 3652 * 24 * 60 * 60
            nas.succeed(f"openssl x509 -noout -checkend {ten_years} -in {DIRECTORY}/tls/{name}.crt")
        wait_until_ready()
        t.assertIn("belongs to an agent already", nas.fail(f"{INIT} 2>&1"))
        # Also what is in order is shown.
        t.assertIn("check volume: ", agent_log())

    with subtest("the agent listens on the storage address only, and only for the allowed node"):
        t.assertEqual(bring_secret_to_client(), f"{NAS_ADDRESS}:7420")
        [listener] = nas.succeed("ss --no-header --listening --tcp --numeric sport = :7420").splitlines()
        t.assertEqual(listener.split()[3], f"{NAS_ADDRESS}:7420")
        for port in [4420, 7420]:
            t.assertTrue(is_open(client, port))
            t.assertFalse(is_open(secondClient, port))

    with subtest("the agent does not start while somebody else could replace its certificates"):
        nas.succeed(f"chown 1000 {DIRECTORY}/tls", "systemctl restart agent")
        nas.wait_until_succeeds(f"journalctl --unit=agent | grep 'chown 0 {DIRECTORY}/tls$'", timeout=SOON)
        nas.succeed(f"chown 0 {DIRECTORY}/tls")
        wait_until_ready()

    with subtest("if the owner takes care of the firewall, the agent's old table does not keep new nodes away"):
        change_setting("firewall", '"external"')
        replace_agent("systemctl restart agent")
        nas.fail("nft list table inet ugreen_csi_agent")
        t.assertIn("removed the agent's own firewall table ugreen_csi_agent", agent_log())
        for port in [4420, 7420]:
            t.assertTrue(is_open(secondClient, port))
        change_setting("firewall", '"managed"')
        replace_agent("systemctl restart agent")
        for port in [4420, 7420]:
            t.assertFalse(is_open(secondClient, port))

    with subtest("after a change in agent.toml and a restart, another node gets through as well"):
        t.assertRegex(owner("status"), r"(?m)^ok +settings ")
        change_setting("allowed_clients", '["192.0.2.11", "192.0.2.12"]')
        t.assertRegex(owner("status"), r"(?m)^warning +settings .* Restart its container$")
        replace_agent("systemctl restart agent")
        for port in [4420, 7420]:
            t.assertTrue(is_open(secondClient, port))

    with subtest("only the certificate of the controller is accepted"):
        info = call("GetInfo")
        t.assertIn(f"instance {info['instanceId']}", agent_log())
        # The same authority and the same name.
        nas.succeed(
            "openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc"
            " -subj '/CN=ugreen-csi controller' -keyout /tmp/other.key -out /tmp/other.csr",
            "printf 'basicConstraints=CA:FALSE\\nextendedKeyUsage=clientAuth\\n' > /tmp/extensions",
            f"openssl x509 -req -in /tmp/other.csr -CA {DIRECTORY}/tls/ca.crt"
            f" -CAkey {DIRECTORY}/tls/ca.key -extfile /tmp/extensions -out /tmp/other.crt",
        )
        for file in ["other.key", "other.crt"]:
            content = nas.succeed(f"cat /tmp/{file}")
            client.succeed(f"printf %s {shlex.quote(content)} > /tmp/{file}")
        other_certificate = "-cacert /tmp/secret/ca.crt -cert /tmp/other.crt -key /tmp/other.key"
        t.assertEqual(refused("GetInfo", other_certificate)[0], "Unauthenticated")
        for options in ["-cacert /tmp/secret/ca.crt", "-plaintext"]:
            status, output = grpcurl("GetInfo", {}, options)
            t.assertNotEqual(status, 0, output)
            t.assertNotIn(info["instanceId"], output)

    with subtest("a crowd that connects and says nothing does not keep the agent from working"):
        soft_limit, hard_limit = nas.succeed(
            f"prlimit --pid={agent_process()} --nofile --noheadings --output=SOFT,HARD"
        ).split()
        t.assertEqual(soft_limit, hard_limit)
        client.succeed(
            "systemd-run --unit=crowd --property=LimitNOFILE=4096 --setenv=PATH=\"$PATH\" bash -c '"
            "for number in {1..2000}; do exec {connection}<> /dev/tcp/192.0.2.10/7420; done;"
            " touch /tmp/crowd; sleep infinity'"
        )
        client.wait_until_succeeds("test -e /tmp/crowd", timeout=SOON)
        # The last ones stay until the time for their handshake is over.
        connections = "ss --no-header --tcp --numeric state established sport = :7420 | wc --lines"
        nas.succeed(f"[ $({connections}) -gt 0 ]")
        nas.wait_until_succeeds(f"[ $({connections}) -le 64 ]", timeout=SOON)
        t.assertLess(int(nas.succeed(f"ls /proc/{agent_process()}/fd | wc --lines")), 200)
        crowded_volume = create_volume("crowded", 16)
        Attachment(crowded_volume, client)
        detach(crowded_volume, client)
        call("DeleteVolume", volume_id=crowded_volume)
        t.assertIn("more than 64 connections to the agent's API", agent_log())
        client.succeed("systemctl stop crowd")

    with subtest("a node writes without an interruption while the agent ends, is killed and starts again"):
        volume = create_volume("pvc-1", 64)
        first = Attachment(volume, client)
        t.assertEqual(first.answer["generation"], "1")
        disk = first.connect()
        client.succeed("dmesg --clear")
        start_writer(client, disk)
        connections = client_connections()
        t.assertGreater(len(connections), 1)
        table = firewall_table()

        nas.succeed("systemctl stop agent")
        t.assertEqual(nas.succeed("systemctl show --property=Result --value agent").strip(), "success")
        t.assertFalse(is_open(client, 7420))
        wait_for_more_writes(client)
        t.assertEqual(exports(), [first.nqn])
        t.assertEqual(firewall_table(), table)
        nas.succeed("systemctl start agent")
        wait_until_ready()
        wait_for_more_writes(client)

        replace_agent("systemctl kill --signal=KILL agent")
        wait_for_more_writes(client)

        client.succeed("systemctl is-active writer")
        t.assertEqual(client_connections(), connections)
        # A lost connection, a repeated command or a failed one would show up here.
        t.assertEqual(client.succeed("dmesg | grep nvme || true"), "")
        t.assertEqual(Attachment(volume, client).answer, first.answer)

    with subtest("a volume moves to another node only after the first one is cut off"):
        code, message = refused("Attach", volume_id=volume, node_name="secondclient")
        t.assertEqual((code, message), ("FailedPrecondition", "the volume is attached to node client"))
        client.succeed("systemctl stop writer")
        written = client.succeed(f"sha256sum < /dev/{disk}")
        first.disconnect()
        detach(volume, client)
        t.assertEqual(exports(), [])
        second = Attachment(volume, secondClient)
        t.assertEqual(second.answer["generation"], "2")
        t.assertEqual(exports(), [second.nqn])
        client.fail(first.connect_command())
        disk = second.connect()
        t.assertEqual(secondClient.succeed(f"sha256sum < /dev/{disk}"), written)

    with subtest("a volume grows while a node uses it, and never shrinks"):
        for requested, real in [(96, 96), (32, 96)]:
            expanded = call("ExpandVolume", volume_id=volume, size_bytes=requested * MEBIBYTE)
            t.assertEqual(expanded["sizeBytes"], str(real * MEBIBYTE))
            secondClient.wait_until_succeeds(
                f"[ $(blockdev --getsize64 /dev/{disk}) = {real * MEBIBYTE} ]", timeout=SOON
            )

    with subtest("the port is not changed while a node uses it"):
        change_setting("nvme_port", "4421")
        nas.succeed("systemctl restart agent")
        nas.wait_until_succeeds("journalctl --unit=agent | grep 'detach all volumes'", timeout=NEXT_CHECK)
        t.assertEqual(firewall_table(), table)
        secondClient.succeed(f"dd if=/dev/urandom of=/dev/{disk} bs=64k count=16 oflag=direct")
        change_setting("nvme_port", "4420")
        wait_until_ready()
        t.assertEqual(Attachment(volume, secondClient).answer, second.answer)

    with subtest("the owner sees the volume and can cut the node off"):
        t.assertRegex(
            owner("volumes"),
            rf"(?m)^{volume}  96 MiB  databases/pvc-1  \d+m   attached to secondclient$",
        )
        not_locked = nas.fail(f"ugreen-csi agent accept-write-loss {volume} 2>&1")
        t.assertIn("is not locked, so nothing was changed", not_locked)
        owner(f"detach {volume}")
        t.assertEqual(exports(), [])
        t.assertIn(" detached\n", owner("volumes"))
        second.disconnect()

    with subtest("the port can be changed while no volume is attached"):
        change_setting("nvme_port", "4421")
        replace_agent("systemctl restart agent")
        t.assertTrue(is_open(client, 4421))
        t.assertFalse(is_open(client, 4420))
        t.assertEqual(Attachment(volume, client).answer["nvmeTcp"]["port"], 4421)
        detach(volume, client)
        change_setting("nvme_port", "4420")
        replace_agent("systemctl restart agent")
        t.assertEqual(firewall_table(), table)

    with subtest("without firewall and port no volume is attached, until the agent has put them back"):
        nas.succeed(
            "mkdir --parents /run/broken/bin",
            "printf '#!/bin/sh\\necho broken >&2\\nexit 1\\n' > /run/broken/bin/nft",
            "chmod +x /run/broken/bin/nft",
            "nft delete table inet ugreen_csi_agent",
            f"rm {NVMET}/ports/1/subsystems/*",
        )
        problem = "no volume can be attached until this is solved"
        nas.wait_until_succeeds(f"journalctl --unit=agent | grep '{problem}'", timeout=NEXT_CHECK)
        code, message = refused("Attach", volume_id=volume, node_name="client")
        t.assertEqual(code, "Unavailable")
        t.assertIn("nft", message)
        t.assertEqual(exports(), [])
        t.assertFalse(is_open(client, 4420))
        # Detaching must always be possible.
        detach(volume, client)
        nas.succeed("rm -r /run/broken")
        nas.wait_until_succeeds(
            "journalctl --unit=agent | grep 'volumes can be attached again'", timeout=NEXT_CHECK
        )
        t.assertEqual(firewall_table(), table)
        t.assertTrue(is_open(client, 4420))
        t.assertFalse(is_open(nas, 4420))
        Attachment(volume, client)
        detach(volume, client)

    with subtest("status shows that everything is in order, and brings the spare file back"):
        nas.succeed(f"rm {DIRECTORY}/spare")
        status = owner("status")
        log.info(status)
        t.assertNotIn("FAILED", status)
        t.assertNotIn("warning", status)
        for name in ["kernel", "firewall", "storage port", "free space", "spare file"]:
            t.assertRegex(status, rf"(?m)^ok +{name} ")
        t.assertIn(volume, status)
        nas.succeed(f"test -s {DIRECTORY}/spare")

    with subtest("the owner deletes a volume only after repeating its ID"):
        delete = f"ugreen-csi agent delete {volume}"
        t.assertIn("nothing was deleted", nas.fail(f"echo yes | {delete} 2>&1"))
        nas.succeed(f"test -e {data_file(volume)}", f"echo {volume} | {delete}")
        nas.fail(f"test -e {DIRECTORY}/volumes/{volume}")
        t.assertEqual(owner("volumes"), "There are no volumes.\n")

    with subtest("without volumes the owner can start over and use another port at once"):
        instance = call("GetInfo")["instanceId"]
        nas.succeed(
            "systemctl stop agent",
            f"rm {DIRECTORY}/marker.json {DIRECTORY}/spare",
            INIT,
        )
        change_setting("nvme_port", "4421")
        nas.succeed("systemctl start agent")
        wait_until_ready()
        t.assertNotIn(instance, owner("status"))
        t.assertTrue(is_open(client, 4421))
        t.assertFalse(is_open(client, 4420))

    with subtest("the kernel of the NAS reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
