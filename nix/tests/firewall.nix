# The firewall tables on the NAS and on a cluster node, and the start checks on the NAS.
{ machines, self, ... }:

let
  firewallTool = self.packages.x86_64-linux.default.override { testSupport = true; };

  # Sends back what it receives. 4420 and 7420 stand for the agent, 8080 for any other service of the NAS.
  echoService =
    port:
    { pkgs, ... }:
    {
      systemd.services."echo-${toString port}" = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.socat}/bin/socat TCP6-LISTEN:${toString port},ipv6only=0,reuseaddr,fork EXEC:${pkgs.coreutils}/bin/cat";
      };
    };

  withTools =
    { pkgs, ... }:
    {
      environment.systemPackages = [
        firewallTool
        pkgs.nftables
        pkgs.socat
      ];
    };
in
{
  nodes = {
    nas = {
      imports = [
        machines.nas
        withTools
        (echoService 4420)
        (echoService 7420)
        (echoService 8080)
      ];
      boot.supportedFilesystems.btrfs = true;
    };
    client.imports = [
      machines.client
      withTools
    ];
    secondClient.imports = [
      machines.secondClient
      withTools
    ];
  };

  testScript = ''
    import json

    NAS_ADDRESS = "192.0.2.10"
    NAS_IPV6_ADDRESS = "2001:db8:1::10"
    CLIENT_ADDRESS = "192.0.2.11"
    SECOND_CLIENT_ADDRESS = "192.0.2.12"
    CLIENT_IPV6_ADDRESS = "2001:db8:1::11"
    DIRECTORY = "/volume1/ugreen-csi"


    def write_settings(storage_address, allowed_clients, directory=DIRECTORY, firewall="managed"):
        settings = "\n".join([
            f'storage_address = "{storage_address}"',
            f"allowed_clients = {json.dumps(allowed_clients)}",
            f'firewall = "{firewall}"',
        ])
        nas.succeed(f"mkdir -p {directory}", f"cat > {directory}/agent.toml <<'EOF'\n{settings}\nEOF")


    def allow(storage_address, allowed_clients):
        write_settings(storage_address, allowed_clients)
        nas.succeed(f"firewall-tool apply agent {DIRECTORY}")
        assert_applied(True)


    def assert_applied(expected):
        answer = nas.succeed(f"firewall-tool is-applied agent {DIRECTORY}").strip()
        t.assertEqual(answer, "true" if expected else "false")


    def reaches(machine, address, port, run_in=""):
        """Whether something sent to a port of the NAS comes back."""
        host = f"[{address}]" if ":" in address else address
        _, answer = machine.execute(
            f"echo hello | {run_in} socat -t 3 - TCP:{host}:{port},connect-timeout=3 2>/dev/null"
        )
        return answer == "hello\n"


    def keep_talking(machine, name, address, port, run_in=""):
        """Opens one connection and sends a line through it five times a second."""
        machine.succeed(
            f"systemd-run --unit={name} --setenv=PATH=$PATH sh -c "
            f"'while echo line; do sleep 0.2; done | {run_in} socat - TCP:{address}:{port} > /tmp/{name}'"
        )
        machine.wait_until_succeeds(f"test -s /tmp/{name}")


    def still_answered(machine, name):
        """Whether anything more comes back through the connection of keep_talking."""
        machine.succeed("sleep 1")
        size_before = machine.succeed(f"stat --format=%s /tmp/{name}")
        machine.succeed("sleep 3")
        return machine.succeed(f"stat --format=%s /tmp/{name}") != size_before


    start_all()
    for machine in machines:
        machine.wait_for_unit("multi-user.target")
    for port in [4420, 7420, 8080]:
        nas.wait_for_open_port(port)
    for machine in [client, secondClient]:
        machine.wait_until_succeeds(f"ping -c 1 -W 5 {NAS_IPV6_ADDRESS}")

    with subtest("without the table everybody reaches the ports"):
        for machine in [client, secondClient]:
            for address in [NAS_ADDRESS, NAS_IPV6_ADDRESS]:
                for port in [4420, 7420, 8080]:
                    t.assertTrue(reaches(machine, address, port))

    # Accepts what our table drops, once before and once after it.
    nas.succeed("""nft -f - <<'EOF'
    table inet foreign {
      set numbers { type inet_service; elements = { 1, 2 }; }
      chain early { type filter hook input priority -300; policy accept; tcp dport { 4420, 7420 } accept; }
      chain late { type filter hook input priority 300; policy accept; ct state established accept; }
    }
    EOF""")
    foreign_table = nas.succeed("nft --handle list table inet foreign")

    with subtest("only the allowed client reaches the ports, over IPv4 and IPv6"):
        for storage_address, allowed_client in [
            (NAS_ADDRESS, CLIENT_ADDRESS),
            (NAS_IPV6_ADDRESS, CLIENT_IPV6_ADDRESS),
        ]:
            allow(storage_address, [allowed_client])
            for port in [4420, 7420]:
                t.assertTrue(reaches(client, storage_address, port))
                t.assertFalse(reaches(secondClient, storage_address, port))
                t.assertFalse(reaches(nas, storage_address, port))
            t.assertTrue(reaches(secondClient, storage_address, 8080))

    with subtest("a client that is taken off the list loses its open connection, the others keep theirs"):
        allow(NAS_ADDRESS, ["192.0.2.0/24"])
        keep_talking(client, "kept", NAS_ADDRESS, 4420)
        keep_talking(secondClient, "removed", NAS_ADDRESS, 4420)
        t.assertTrue(still_answered(client, "kept"))
        t.assertTrue(still_answered(secondClient, "removed"))
        allow(NAS_ADDRESS, [CLIENT_ADDRESS])
        t.assertFalse(still_answered(secondClient, "removed"))
        t.assertTrue(still_answered(client, "kept"))

    with subtest("the table of somebody else is untouched"):
        t.assertEqual(nas.succeed("nft --handle list table inet foreign"), foreign_table)

    with subtest("every way to write the clients is recognised after it was applied"):
        for storage_address, allowed_clients in [
            (NAS_ADDRESS, ["0.0.0.0/0"]),
            (NAS_ADDRESS, ["128.0.0.0/1"]),
            (NAS_ADDRESS, ["255.255.255.255", "0.0.0.0/8"]),
            (NAS_ADDRESS, ["192.0.2.13", "192.0.2.11", "192.0.2.12", "192.0.2.10"]),
            (NAS_ADDRESS, ["192.0.2.0/24", "192.0.2.11", "198.51.100.0/25", "198.51.100.128/25"]),
            (NAS_ADDRESS, [f"198.51.{third}.{fourth}" for third in range(4) for fourth in range(1, 250, 2)]),
            (NAS_IPV6_ADDRESS, ["::/0"]),
            (NAS_IPV6_ADDRESS, ["ffff::/16", "::1", "2001:db8:0:0:1::/80", CLIENT_ADDRESS]),
            (NAS_IPV6_ADDRESS, ["2001:db8:1::11", "2001:db8:1::12", "2001:db8:1::13"]),
            # Close to IPv4 written as IPv6, which the settings refuse because nft would list it differently.
            (NAS_IPV6_ADDRESS, ["::2", "::ffff", "::1:0:0", "::fffe:192.0.2.11", "::ffff:0:0:1", "64:ff9b::/96"]),
        ]:
            allow(storage_address, allowed_clients)

    with subtest("every change to the table is noticed and repaired"):
        table = "inet ugreen_csi_agent"
        rule = f"ip daddr {NAS_ADDRESS} tcp dport 4420 ip saddr != @allowed_clients"
        handle = f"$(nft --handle list chain {table} input | sed -n 's/.*dport 4420 .*handle //p')"
        for change in [
            "nft flush ruleset",
            f"nft delete table {table}",
            f"nft flush chain {table} input",
            f"nft delete rule {table} input handle {handle}",
            f"nft replace rule {table} input handle {handle} {rule} accept",
            f"nft replace rule {table} input handle {handle} {rule} counter drop",
            f"nft insert rule {table} input accept",
            f"nft add rule {table} input tcp dport 8080 drop",
            f"nft add element {table} allowed_clients '{{ {SECOND_CLIENT_ADDRESS} }}'",
            f"nft delete element {table} allowed_clients '{{ {CLIENT_ADDRESS} }}'",
            f"nft flush set {table} allowed_clients",
            f"nft add chain {table} other",
            f"nft add table {table} '{{ flags dormant; }}'",
            f"nft add chain {table} input '{{ policy drop; }}'",
        ]:
            allow(NAS_ADDRESS, [CLIENT_ADDRESS])
            nas.succeed(change)
            assert_applied(False)
            allow(NAS_ADDRESS, [CLIENT_ADDRESS])
        t.assertTrue(reaches(client, NAS_ADDRESS, 4420))
        t.assertFalse(reaches(secondClient, NAS_ADDRESS, 4420))

    with subtest("an outdated table is noticed"):
        write_settings(NAS_ADDRESS, [CLIENT_ADDRESS, SECOND_CLIENT_ADDRESS])
        assert_applied(False)

    with subtest("pods on a node do not reach the storage port, the node itself does"):
        # Pods sit behind a bridge and leave with the node's address, as with flannel. A Service leads to the NAS.
        client.succeed(
            "modprobe br_netfilter",
            "sysctl net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1",
            "sysctl net.bridge.bridge-nf-call-iptables=1 net.bridge.bridge-nf-call-ip6tables=1",
            "ip link add pods type bridge",
            "ip address add 10.42.0.1/24 dev pods",
            "ip address add fd00:42::1/64 dev pods nodad",
            "ip link set pods up",
            "ip netns add pod",
            "ip link add pod-port type veth peer name eth0 netns pod",
            "ip link set pod-port master pods up",
            "ip -n pod address add 10.42.0.2/24 dev eth0",
            "ip -n pod address add fd00:42::2/64 dev eth0 nodad",
            "ip -n pod link set eth0 up",
            "ip -n pod route add default via 10.42.0.1",
            "ip -n pod route add default via fd00:42::1",
        )
        client.succeed(f"""nft -f - <<'EOF'
    table inet cluster {{
      chain prerouting {{
        type nat hook prerouting priority dstnat; policy accept;
        ip daddr 10.43.0.1 tcp dport 80 dnat ip to {NAS_ADDRESS}:4420
        ip6 daddr fd00:43::1 tcp dport 80 dnat ip6 to [{NAS_IPV6_ADDRESS}]:4420
      }}
      chain postrouting {{
        type nat hook postrouting priority srcnat; policy accept;
        ip saddr 10.42.0.0/24 oifname "eth1" masquerade
        ip6 saddr fd00:42::/64 oifname "eth1" masquerade
      }}
      chain forward {{ type filter hook forward priority filter; policy accept; accept; }}
    }}
    EOF""")
        cluster_table = client.succeed("nft --handle list table inet cluster")
        in_pod = "ip netns exec pod"
        for nas_address, service_address, allowed_client in [
            (NAS_ADDRESS, "10.43.0.1", CLIENT_ADDRESS),
            (NAS_IPV6_ADDRESS, "fd00:43::1", CLIENT_IPV6_ADDRESS),
        ]:
            allow(nas_address, [allowed_client])
            client.wait_until_succeeds(f"{in_pod} ping -c 1 -W 5 {nas_address}")
            # Without the node's table the NAS lets the pod in, because it comes with the node's address.
            t.assertTrue(reaches(client, nas_address, 4420, in_pod))
            t.assertTrue(reaches(client, service_address, 80, in_pod))

            t.assertEqual(
                client.succeed(f"firewall-tool is-applied node {nas_address} 4420").strip(), "false"
            )
            client.succeed(f"firewall-tool apply node {nas_address} 4420")
            t.assertEqual(
                client.succeed(f"firewall-tool is-applied node {nas_address} 4420").strip(), "true"
            )

            t.assertFalse(reaches(client, nas_address, 4420, in_pod))
            t.assertFalse(reaches(client, service_address, 80, in_pod))
            t.assertTrue(reaches(client, nas_address, 8080, in_pod))
            t.assertTrue(reaches(client, nas_address, 7420, in_pod))
            t.assertTrue(reaches(client, nas_address, 4420))
        t.assertEqual(client.succeed("nft --handle list table inet cluster"), cluster_table)

    with subtest("a pod that is already connected is cut off"):
        client.succeed("nft delete table inet ugreen_csi_node")
        allow(NAS_ADDRESS, [CLIENT_ADDRESS])
        keep_talking(client, "pod", NAS_ADDRESS, 4420, in_pod)
        t.assertTrue(still_answered(client, "pod"))
        client.succeed(f"firewall-tool apply node {NAS_ADDRESS} 4420")
        t.assertFalse(still_answered(client, "pod"))


    def check_nas(directory=DIRECTORY, run_in=""):
        """The start checks as {name: (level, message)}."""
        output = nas.succeed(f"{run_in} firewall-tool check-nas {directory}")
        log.info(output)
        findings = {}
        for line in output.splitlines():
            head, message = line.split(": ", 1)
            level, name = head.split(" ", 1)
            findings[name] = (level, message)
        return findings


    def failures(findings):
        return [name for name, (level, _) in findings.items() if level == "Fail"]


    def assert_only_failure(findings, name, expected_text):
        t.assertEqual(failures(findings), [name])
        t.assertIn(expected_text, findings[name][1])


    # A directory of programs without modprobe and nft.
    nas.succeed("mkdir -p /tmp/programs", "ln -s $(command -v firewall-tool) /tmp/programs/")
    without_programs = "env PATH=/tmp/programs"
    nas.succeed("nft flush ruleset", "umount /sys/kernel/config")
    nas.fail("test -e /sys/module/nvmet")
    write_settings(NAS_ADDRESS, [CLIENT_ADDRESS])

    with subtest("the start checks fail if the modules cannot be loaded"):
        findings = check_nas(run_in=without_programs)
        t.assertEqual(failures(findings), ["nvmet", "nvmet_tcp", "firewall"])
        t.assertIn("/lib/modules", findings["nvmet_tcp"][1])
        nas.succeed("umount /sys/kernel/config")

    with subtest("the start checks pass on the NAS, load the modules and mount configfs"):
        findings = check_nas()
        t.assertEqual(
            {name: level for name, (level, _) in findings.items()},
            {
                "architecture": "Pass",
                "kernel": "Pass",
                "nvmet": "Pass",
                "nvmet_tcp": "Pass",
                "configfs": "Pass",
                "volume": "Pass",
                "storage address": "Pass",
                "firewall": "Warn",
            },
        )
        t.assertIn("others than the allowed clients may reach them", findings["firewall"][1])
        t.assertEqual(nas.succeed("nft list ruleset"), "")
        nas.succeed("test -d /sys/kernel/config/nvmet/subsystems", "test -d /sys/module/nvmet_tcp")
        nas.succeed(f"firewall-tool apply agent {DIRECTORY}")
        t.assertEqual({level for level, _ in check_nas().values()}, {"Pass"})

    with subtest("the start checks notice a table that does not fit agent.toml"):
        write_settings(NAS_ADDRESS, [SECOND_CLIENT_ADDRESS])
        level, message = check_nas()["firewall"]
        t.assertEqual(level, "Warn")
        t.assertIn("differs from agent.toml", message)

    with subtest("the start checks name clients that the firewall ignores"):
        allow(NAS_ADDRESS, [CLIENT_ADDRESS, CLIENT_IPV6_ADDRESS])
        level, message = check_nas()["firewall"]
        t.assertEqual(level, "Pass")
        t.assertTrue(message.endswith(f": {CLIENT_IPV6_ADDRESS}"), message)

    with subtest("the start checks name what is wrong"):
        write_settings("192.0.2.99", [CLIENT_ADDRESS])
        assert_only_failure(check_nas(), "storage address", "192.0.2.99")
        write_settings("2001:db8:1::99", [CLIENT_IPV6_ADDRESS])
        assert_only_failure(check_nas(), "storage address", "2001:db8:1::99")
        write_settings(NAS_ADDRESS, [], firewall="external")
        t.assertEqual(check_nas()["firewall"][0], "Warn")

        write_settings(NAS_ADDRESS, [CLIENT_ADDRESS])
        assert_only_failure(check_nas(run_in=without_programs), "firewall", "nft")

        nas.succeed("mount -o remount,nobarrier /volume1")
        assert_only_failure(check_nas(), "volume", "nobarrier")
        nas.succeed("mount -o remount,barrier /volume1")
        t.assertEqual(check_nas()["volume"][0], "Pass")

        # Here the mount options say nothing, because the file system itself carries the default.
        nas.succeed(
            "truncate --size=256M /tmp/ext4.img /tmp/btrfs.img",
            "mkfs.ext4 -q /tmp/ext4.img",
            "tune2fs -o nobarrier /tmp/ext4.img",
            "mkdir -p '/mnt/with space' /mnt/btrfs /mnt/overlay /tmp/upper /tmp/work",
            "mount /tmp/ext4.img '/mnt/with space'",
        )
        nas.fail("grep nobarrier /proc/mounts")
        write_settings(NAS_ADDRESS, [CLIENT_ADDRESS], directory="'/mnt/with space'")
        assert_only_failure(check_nas("'/mnt/with space'"), "volume", "nobarrier")
        nas.succeed("mount -o remount,barrier '/mnt/with space'")
        t.assertEqual(check_nas("'/mnt/with space'")["volume"][0], "Pass")

        nas.succeed("mkfs.btrfs -q /tmp/btrfs.img", "mount /tmp/btrfs.img /mnt/btrfs")
        write_settings(NAS_ADDRESS, [CLIENT_ADDRESS], directory="/mnt/btrfs/ugreen-csi")
        assert_only_failure(check_nas("/mnt/btrfs/ugreen-csi"), "volume", "btrfs")

        nas.succeed(
            "mount -t overlay overlay -o lowerdir=/etc,upperdir=/tmp/upper,workdir=/tmp/work /mnt/overlay"
        )
        write_settings(NAS_ADDRESS, [CLIENT_ADDRESS], directory="/mnt/overlay/ugreen-csi")
        assert_only_failure(check_nas("/mnt/overlay/ugreen-csi"), "volume", "into the container")
  '';
}
